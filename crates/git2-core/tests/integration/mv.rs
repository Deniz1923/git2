use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use bstr::ByteSlice;

use git2_core::mv::{self, MvOptions};
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::undo;

fn git_cmd(directory: &Path, args: &[&OsStr]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .unwrap()
}

fn git(directory: &Path, args: &[&str]) -> String {
    let output = git_cmd(directory, &args.iter().map(OsStr::new).collect::<Vec<_>>());
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn git_stdin(directory: &Path, args: &[&str], input: &[u8]) -> Output {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut child = Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.as_mut().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn git_status_bytes(directory: &Path) -> Vec<u8> {
    let output = git_cmd(
        directory,
        &[
            OsStr::new("status"),
            OsStr::new("--porcelain=v1"),
            OsStr::new("-z"),
            OsStr::new("--untracked-files=all"),
            OsStr::new("--ignored"),
        ],
    );
    assert!(output.status.success());
    output.stdout
}

fn git_ls_files_bytes(directory: &Path) -> Vec<u8> {
    let output = git_cmd(
        directory,
        &[
            OsStr::new("ls-files"),
            OsStr::new("--stage"),
            OsStr::new("-z"),
        ],
    );
    assert!(output.status.success());
    output.stdout
}

fn init_repo() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(
        directory.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    fs::write(directory.path().join("root.txt"), b"root\n").unwrap();
    fs::write(directory.path().join(".gitignore"), b"*.log\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "initial"]);
    directory
}

/// Build two byte-identical repositories: fixture A is driven by git2, fixture B by real Git.
fn twin_repos() -> (tempfile::TempDir, tempfile::TempDir) {
    let left = init_repo();
    let right = init_repo();
    for directory in [left.path(), right.path()] {
        fs::write(directory.join("a.txt"), b"alpha\n").unwrap();
        fs::create_dir_all(directory.join("move/sub")).unwrap();
        fs::write(directory.join("move/a.txt"), b"move a\n").unwrap();
        fs::write(directory.join("move/sub/b.txt"), b"move b\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "fixtures"]);
        fs::write(directory.join("move/untracked.txt"), b"untracked\n").unwrap();
    }
    (left, right)
}

fn options(force: bool, keep_going: bool, dry_run: bool, paths: &[&str]) -> MvOptions {
    MvOptions {
        force,
        keep_going,
        dry_run,
        paths: paths.iter().map(OsStr::new).map(OsString::from).collect(),
    }
}

fn snapshot_worktree(root: &Path) -> Vec<(PathBuf, u8, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.file_name().is_some_and(|name| name == ".git") {
                continue;
            }
            let metadata = fs::symlink_metadata(&path).unwrap();
            let relative = path.strip_prefix(root).unwrap().to_path_buf();
            if metadata.is_dir() {
                out.push((relative, 3, Vec::new()));
                stack.push(path);
            } else if metadata.file_type().is_symlink() {
                out.push((
                    relative,
                    2,
                    fs::read_link(&path)
                        .unwrap()
                        .as_os_str()
                        .as_bytes()
                        .to_vec(),
                ));
            } else {
                let mode = u8::from(metadata.permissions().mode() & 0o111 != 0);
                out.push((relative, mode, fs::read(&path).unwrap()));
            }
        }
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn snapshot_sidecar(git_dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let root = git_dir.join("git2");
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                stack.push(entry.path());
            } else {
                out.push((entry.path(), fs::read(entry.path()).unwrap()));
            }
        }
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn operation_count(directory: &Path) -> usize {
    let store = RecoveryStore::open(directory.join(".git")).unwrap();
    let mut cursor = Some(store.head().unwrap());
    let mut count = 0;
    while let Some(id) = cursor {
        let operation = store.read_operation(id).unwrap();
        cursor = operation.parent;
        count += 1;
    }
    count
}

fn assert_same_durable_state(left: &Path, right: &Path) {
    assert_eq!(
        git_status_bytes(left),
        git_status_bytes(right),
        "status differs"
    );
    assert_eq!(
        git_ls_files_bytes(left),
        git_ls_files_bytes(right),
        "index differs"
    );
    assert_eq!(
        snapshot_worktree(left),
        snapshot_worktree(right),
        "worktree differs"
    );
    git(left, &["fsck", "--full", "--strict"]);
}

fn formatted(lines: &[mv::MvMove], checking: bool) -> Vec<u8> {
    let mut out = Vec::new();
    for line in lines {
        if checking {
            out.extend_from_slice(b"Checking rename of '");
            out.extend_from_slice(&line.source);
            out.extend_from_slice(b"' to '");
            out.extend_from_slice(&line.destination);
            out.extend_from_slice(b"'\n");
        } else {
            out.extend_from_slice(b"Renaming ");
            out.extend_from_slice(&line.source);
            out.extend_from_slice(b" to ");
            out.extend_from_slice(&line.destination);
            out.push(b'\n');
        }
    }
    out
}

#[test]
fn file_rename_matches_git_and_undoes() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before = snapshot_worktree(left.path());

    mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["a.txt", "renamed.txt"]),
    )
    .unwrap();
    git(right.path(), &["mv", "a.txt", "renamed.txt"]);
    assert_same_durable_state(left.path(), right.path());
    assert_eq!(operation_count(left.path()), 2);

    undo::apply(&repo).unwrap();
    assert_eq!(snapshot_worktree(left.path()), before);
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn into_directory_moves_several_sources_like_git() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::create_dir(directory.join("into")).unwrap();
        fs::write(directory.join("into/keep.txt"), b"keep\n").unwrap();
        fs::write(directory.join("run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(directory.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("a.txt", directory.join("link")).unwrap();
        git(directory, &["add", "run.sh", "link", "into/keep.txt"]);
        git(directory, &["commit", "-q", "-m", "modes"]);
    }
    let before = snapshot_worktree(left.path());

    mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["a.txt", "run.sh", "link", "into"]),
    )
    .unwrap();
    git(right.path(), &["mv", "a.txt", "run.sh", "link", "into"]);
    assert_same_durable_state(left.path(), right.path());
    assert!(
        fs::metadata(left.path().join("into/run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111
            != 0
    );
    assert_eq!(
        fs::read_link(left.path().join("into/link")).unwrap(),
        Path::new("a.txt")
    );

    undo::apply(&repo).unwrap();
    assert_eq!(snapshot_worktree(left.path()), before);
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn directory_rename_moves_nested_and_untracked_files() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::create_dir(directory.join("move/empty")).unwrap();
    }
    let before = snapshot_worktree(left.path());

    mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["move", "moved"]),
    )
    .unwrap();
    git(right.path(), &["mv", "move", "moved"]);
    assert_same_durable_state(left.path(), right.path());
    assert_eq!(
        fs::read(left.path().join("moved/untracked.txt")).unwrap(),
        b"untracked\n"
    );
    assert!(left.path().join("moved/empty").is_dir());
    assert!(!left.path().join("move").exists());

    undo::apply(&repo).unwrap();
    let after = snapshot_worktree(left.path());
    // Empty directories are not part of a recovery view; the moved files and their parent
    // directories are restored byte-for-byte.
    let strip_empty = |entries: &[(PathBuf, u8, Vec<u8>)]| {
        entries
            .iter()
            .filter(|(path, _, _)| path != &PathBuf::from("move/empty"))
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(strip_empty(&after), strip_empty(&before));
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn force_overwrites_tracked_and_untracked_destinations() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::write(directory.join("tracked-dest"), b"old tracked\n").unwrap();
        git(directory, &["add", "tracked-dest"]);
        git(directory, &["commit", "-q", "-m", "dest"]);
        fs::write(directory.join("untracked-dest"), b"old untracked\n").unwrap();
    }
    mv::apply(
        &repo,
        left.path(),
        &options(true, false, false, &["a.txt", "tracked-dest"]),
    )
    .unwrap();
    git(right.path(), &["mv", "-f", "a.txt", "tracked-dest"]);
    assert_same_durable_state(left.path(), right.path());
    assert_eq!(
        fs::read(left.path().join("tracked-dest")).unwrap(),
        b"alpha\n"
    );
    let after_first = snapshot_worktree(left.path());

    mv::apply(
        &repo,
        left.path(),
        &options(true, false, false, &["tracked-dest", "untracked-dest"]),
    )
    .unwrap();
    git(
        right.path(),
        &["mv", "-f", "tracked-dest", "untracked-dest"],
    );
    assert_same_durable_state(left.path(), right.path());

    undo::apply(&repo).unwrap();
    assert_eq!(snapshot_worktree(left.path()), after_first);
    assert_eq!(
        fs::read(left.path().join("untracked-dest")).unwrap(),
        b"old untracked\n"
    );
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn keep_going_skips_failing_sources_and_moves_the_rest() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::create_dir(directory.join("into")).unwrap();
    }

    mv::apply(
        &repo,
        left.path(),
        &options(
            false,
            true,
            false,
            &["a.txt", "missing", "root.txt", "into"],
        ),
    )
    .unwrap();
    git(
        right.path(),
        &["mv", "-k", "a.txt", "missing", "root.txt", "into"],
    );
    assert_same_durable_state(left.path(), right.path());
}

#[test]
fn dry_run_lines_match_git_and_write_nothing() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::create_dir(directory.join("into")).unwrap();
    }
    let before = snapshot_worktree(left.path());
    let sidecar = snapshot_sidecar(repo.git_dir());

    let refused = mv::plan(
        &repo,
        left.path(),
        &options(false, false, true, &["a.txt", "move", "missing-into"]),
    )
    .unwrap();
    assert!(
        refused
            .issue
            .unwrap()
            .to_str_lossy()
            .contains("destination 'missing-into' is not a directory")
    );

    let plan = mv::plan(
        &repo,
        left.path(),
        &options(false, false, true, &["a.txt", "move", "into"]),
    )
    .unwrap();
    assert!(plan.issue.is_none());
    assert!(plan.changed);
    let mut combined = formatted(&plan.checked, true);
    combined.extend(formatted(&plan.renamed, false));
    assert_eq!(
        combined,
        git(right.path(), &["mv", "-n", "a.txt", "move", "into"]).as_bytes()
    );

    assert_eq!(snapshot_worktree(left.path()), before);
    assert_eq!(snapshot_sidecar(repo.git_dir()), sidecar);
    assert_eq!(operation_count(left.path()), 1);
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
}

#[test]
fn dry_run_formats_renaming_lines_without_quotes() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::create_dir(left.path().join("into")).unwrap();
    fs::create_dir(right.path().join("into")).unwrap();
    let plan = mv::plan(
        &repo,
        left.path(),
        &options(false, false, true, &["a.txt", "move", "into"]),
    )
    .unwrap();
    assert_eq!(
        formatted(&plan.checked, true),
        "Checking rename of 'a.txt' to 'into/a.txt'\nChecking rename of 'move' to 'into/move'\nChecking rename of 'move/a.txt' to 'into/move/a.txt'\nChecking rename of 'move/sub/b.txt' to 'into/move/sub/b.txt'\n"
            .as_bytes()
    );
    let renamed = String::from_utf8(formatted(&plan.renamed, false)).unwrap();
    assert_eq!(
        renamed,
        "Renaming a.txt to into/a.txt\nRenaming move to into/move\nRenaming move/a.txt to into/move/a.txt\nRenaming move/sub/b.txt to into/move/sub/b.txt\n"
    );
    let mut combined = formatted(&plan.checked, true);
    combined.extend(formatted(&plan.renamed, false));
    assert_eq!(
        combined,
        git(right.path(), &["mv", "-n", "a.txt", "move", "into"]).as_bytes()
    );
}

#[test]
fn git_error_messages_are_reproduced_and_refuse_before_writing() {
    let cases: &[(&[&str], &str)] = &[
        (
            &["missing", "x"],
            "bad source, source=missing, destination=x",
        ),
        (
            &["root.txt", "root.txt"],
            "can not move directory into itself, source=root.txt, destination=root.txt",
        ),
        (
            &["a.txt", "root.txt"],
            "destination exists, source=a.txt, destination=root.txt",
        ),
        (
            &["move", "move/sub"],
            "can not move directory into itself, source=move, destination=move/sub/move",
        ),
        (
            &["a.txt", "missing/child"],
            "destination directory does not exist, source=a.txt, destination=missing/child",
        ),
        (
            &["a.txt", "root.txt/child"],
            "destination is not a directory, source=a.txt, destination=root.txt/child",
        ),
        (
            &["a.txt", "root.txt", "move"],
            "destination exists, source=a.txt, destination=move/a.txt",
        ),
        (
            &["move/a.txt", "move", "root.txt"],
            "destination 'root.txt' is not a directory",
        ),
    ];
    for (paths, expected) in cases {
        let (left, right) = twin_repos();
        let repo = LocalRepository::discover(left.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        let before = snapshot_worktree(left.path());
        let operations = operation_count(left.path());
        let err = mv::apply(&repo, left.path(), &options(false, false, false, paths)).unwrap_err();
        assert!(
            err.to_string().contains(expected),
            "paths {paths:?}: {err}, expected {expected}"
        );
        let mut git_args = vec!["mv"];
        git_args.extend_from_slice(paths);
        let oracle = git_cmd(
            right.path(),
            &git_args.iter().map(OsStr::new).collect::<Vec<_>>(),
        );
        assert!(!oracle.status.success());
        let oracle = String::from_utf8_lossy(&oracle.stderr);
        let ours = err.to_string();
        let ours = ours
            .strip_prefix("unsupported repository: ")
            .unwrap_or(&ours)
            .trim_end_matches('\n');
        assert_eq!(
            ours,
            oracle.trim_end_matches('\n').trim_start_matches("fatal: "),
            "paths {paths:?}"
        );
        assert_eq!(snapshot_worktree(left.path()), before);
        assert_eq!(operation_count(left.path()), operations);
        assert!(
            !RecoveryStore::open(repo.git_dir())
                .unwrap()
                .has_pending()
                .unwrap()
        );
    }
}

#[test]
fn unresolved_conflicts_are_refused_before_mutation() {
    let directory = init_repo();
    fs::write(directory.path().join("conflict.txt"), b"base\n").unwrap();
    git(directory.path(), &["add", "conflict.txt"]);
    git(directory.path(), &["commit", "-q", "-m", "base"]);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    let base = git(directory.path(), &["rev-parse", "HEAD:conflict.txt"])
        .trim()
        .to_owned();
    let other = git(directory.path(), &["rev-parse", "HEAD:root.txt"])
        .trim()
        .to_owned();
    let info = format!(
        "100644 {base} 1\tconflict.txt\n100644 {other} 2\tconflict.txt\n100644 {base} 3\tconflict.txt\n"
    );
    let index = git_stdin(
        directory.path(),
        &["update-index", "--index-info"],
        info.as_bytes(),
    );
    assert!(
        index.status.success(),
        "update-index: {}",
        String::from_utf8_lossy(&index.stderr)
    );
    let raw_index = fs::read(directory.path().join(".git/index")).unwrap();
    let before = snapshot_worktree(directory.path());

    // Git reports `conflicted, source=...`; git2's repository policy refuses any unmerged
    // index before a recovery view can even be captured, which still writes nothing.
    let err = mv::apply(
        &repo,
        directory.path(),
        &options(false, false, false, &["conflict.txt", "moved.txt"]),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("unresolved conflicts"),
        "unexpected error: {err}"
    );
    assert_eq!(snapshot_worktree(directory.path()), before);
    assert_eq!(
        fs::read(directory.path().join(".git/index")).unwrap(),
        raw_index
    );
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
    assert!(!store.has_pending().unwrap());
}

#[test]
fn source_directory_empty_and_multiple_targets_are_refused() {
    let (left, _right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::create_dir(left.path().join("untracked-dir")).unwrap();
    fs::write(left.path().join("untracked-dir/loose"), b"loose\n").unwrap();
    let err = mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["untracked-dir", "elsewhere"]),
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("source directory is empty, source=untracked-dir, destination=elsewhere"),
        "{err}"
    );

    fs::create_dir(left.path().join("one")).unwrap();
    fs::create_dir(left.path().join("two")).unwrap();
    fs::write(left.path().join("one/same"), b"1\n").unwrap();
    fs::write(left.path().join("two/same"), b"2\n").unwrap();
    git(left.path(), &["add", "one", "two"]);
    git(left.path(), &["commit", "-q", "-m", "dups"]);
    fs::create_dir(left.path().join("into")).unwrap();
    let err = mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["one/same", "two/same", "into"]),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains(
            "multiple sources for the same target, source=two/same, destination=into/same"
        ),
        "{err}"
    );
}

#[test]
fn ignored_files_inside_a_moved_directory_are_refused() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(left.path().join("move/secret.log"), b"ignored\n").unwrap();
    fs::write(right.path().join("move/secret.log"), b"ignored\n").unwrap();
    let before = snapshot_worktree(left.path());

    let plan = mv::plan(
        &repo,
        left.path(),
        &options(false, false, false, &["move", "moved"]),
    )
    .unwrap();
    let issue = plan.issue.unwrap();
    assert!(
        issue
            .to_str_lossy()
            .contains("ignored file move/secret.log"),
        "{issue}"
    );
    assert!(
        issue
            .to_str_lossy()
            .contains("does not capture ignored files")
    );
    let _ = plan;
    let us = mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["move", "moved"]),
    )
    .unwrap_err();
    assert!(us.to_string().contains("ignored file move/secret.log"));
    assert_eq!(snapshot_worktree(left.path()), before);

    // Git moves the ignored file with the directory; git2 deliberately refuses instead.
    git(right.path(), &["mv", "move", "moved"]);
    assert!(right.path().join("moved/secret.log").is_file());
}

#[test]
fn executable_and_symlink_sources_keep_modes_and_undo_restores_them() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::write(directory.join("exec.sh"), b"#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(directory.join("exec.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("root.txt", directory.join("link")).unwrap();
        git(directory, &["add", "exec.sh", "link"]);
        git(directory, &["commit", "-q", "-m", "modes"]);
    }
    for directory in [left.path(), right.path()] {
        fs::create_dir(directory.join("into")).unwrap();
        fs::write(directory.join("into/keep.txt"), b"keep\n").unwrap();
        git(directory, &["add", "into/keep.txt"]);
        git(directory, &["commit", "-q", "-m", "into"]);
    }
    let before = snapshot_worktree(left.path());

    mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["exec.sh", "link", "into"]),
    )
    .unwrap();
    git(right.path(), &["mv", "exec.sh", "link", "into"]);
    assert_same_durable_state(left.path(), right.path());
    assert_ne!(
        fs::metadata(left.path().join("into/exec.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    assert_eq!(
        fs::read_link(left.path().join("into/link")).unwrap(),
        Path::new("root.txt")
    );

    undo::apply(&repo).unwrap();
    assert_eq!(snapshot_worktree(left.path()), before);
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn non_utf8_paths_move_byte_exactly() {
    let (left, right) = twin_repos();
    let weird = OsStr::from_bytes(b"odd_\xff name");
    for directory in [left.path(), right.path()] {
        fs::write(directory.join(weird), b"odd\n").unwrap();
        let output = git_cmd(directory, &[OsStr::new("add"), OsStr::new("--"), weird]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    git(left.path(), &["commit", "-q", "-m", "weird"]);
    git(right.path(), &["commit", "-q", "-m", "weird"]);
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before = snapshot_worktree(left.path());

    let destination = OsStr::from_bytes(b"renamed_\xff");
    mv::apply(
        &repo,
        left.path(),
        &MvOptions {
            force: false,
            keep_going: false,
            dry_run: false,
            paths: vec![weird.into(), destination.into()],
        },
    )
    .unwrap();
    let renamed = git_cmd(
        right.path(),
        &[OsStr::new("mv"), OsStr::new("--"), weird, destination],
    );
    assert!(
        renamed.status.success(),
        "{}",
        String::from_utf8_lossy(&renamed.stderr)
    );
    assert_same_durable_state(left.path(), right.path());

    undo::apply(&repo).unwrap();
    assert_eq!(snapshot_worktree(left.path()), before);
    assert_eq!(fs::read(left.path().join(weird)).unwrap(), b"odd\n");
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn failpoint_matrix_reconciles_without_losing_data() {
    let failpoints = [
        Failpoint::BeforePendingWrite,
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeAction(1),
        Failpoint::AfterAction(1),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for failpoint in failpoints {
        let directory = init_repo();
        let repo = LocalRepository::discover(directory.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();

        let err = mv::apply_with_hook(
            &repo,
            directory.path(),
            &options(false, false, false, &["root.txt", "target.txt"]),
            |seen| {
                if seen == failpoint {
                    Err(git2_core::Error::Io(std::io::Error::other(
                        "injected failure",
                    )))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("injected failure"),
            "failpoint {failpoint:?}: {err}"
        );

        let recovery = RecoveryRepository::open(directory.path()).unwrap();
        if transaction::pending(&recovery).unwrap().is_some() {
            transaction::recover(&recovery).unwrap();
        }
        assert!(transaction::pending(&recovery).unwrap().is_none());
        git(directory.path(), &["fsck", "--full", "--strict"]);

        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        let operation = store.read_operation(store.head().unwrap()).unwrap();
        store.read_view(operation.after).unwrap();
        let source_present = directory.path().join("root.txt").exists();
        let target_present = directory.path().join("target.txt").exists();
        assert!(
            source_present || target_present,
            "failpoint {failpoint:?} lost the moved bytes"
        );
    }
}

#[test]
fn rollback_after_partial_apply_restores_the_before_view() {
    let directory = init_repo();
    let before = snapshot_worktree(directory.path());
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();

    let err = mv::apply_with_hook(
        &repo,
        directory.path(),
        &options(false, false, false, &["root.txt", "target.txt"]),
        |seen| {
            if seen == Failpoint::AfterAction(0) {
                Err(git2_core::Error::Io(std::io::Error::other(
                    "injected failure",
                )))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("injected failure"));

    let recovery = RecoveryRepository::open(directory.path()).unwrap();
    transaction::rollback(&recovery).unwrap();
    assert!(transaction::pending(&recovery).unwrap().is_none());
    assert_eq!(snapshot_worktree(directory.path()), before);
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn unadopted_repository_and_foreign_index_lock_are_refused() {
    let directory = init_repo();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let err = mv::apply(
        &repo,
        directory.path(),
        &options(false, false, false, &["root.txt", "renamed.txt"]),
    )
    .unwrap_err();
    assert!(err.to_string().contains("run `git2 adopt`"), "{err}");
    assert!(directory.path().join("root.txt").exists());

    let locked = init_repo();
    let repo = LocalRepository::discover(locked.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(locked.path().join(".git/index.lock"), b"").unwrap();
    let before = snapshot_worktree(locked.path());
    let err = mv::apply(
        &repo,
        locked.path(),
        &options(false, false, false, &["root.txt", "renamed.txt"]),
    )
    .unwrap_err();
    assert!(err.to_string().contains("index.lock"), "{err}");
    assert_eq!(snapshot_worktree(locked.path()), before);
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
    assert!(!store.has_pending().unwrap());
}

#[test]
fn skip_worktree_entries_are_refused_with_a_clear_message() {
    let directory = init_repo();
    fs::write(directory.path().join("sparse.txt"), b"sparse\n").unwrap();
    git(directory.path(), &["add", "sparse.txt"]);
    git(directory.path(), &["commit", "-q", "-m", "sparse"]);
    git(
        directory.path(),
        &["update-index", "--skip-worktree", "sparse.txt"],
    );
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before = snapshot_worktree(directory.path());

    let err = mv::apply(
        &repo,
        directory.path(),
        &options(false, false, false, &["sparse.txt", "moved.txt"]),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("skip-worktree/sparse"),
        "unexpected error: {err}"
    );
    assert_eq!(snapshot_worktree(directory.path()), before);
}

fn symlinked_source_fixture() -> tempfile::TempDir {
    let directory = init_repo();
    fs::create_dir(directory.path().join("linkdir")).unwrap();
    fs::write(directory.path().join("linkdir/a.txt"), b"tracked\n").unwrap();
    git(directory.path(), &["add", "linkdir/a.txt"]);
    git(
        directory.path(),
        &["commit", "-q", "-m", "symlinked source"],
    );
    fs::remove_dir_all(directory.path().join("linkdir")).unwrap();
    directory
}

#[test]
fn moving_a_file_through_a_symlinked_parent_is_refused_before_mutation() {
    let directory = symlinked_source_fixture();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::create_dir(directory.path().join("realdir")).unwrap();
    fs::write(directory.path().join("realdir/a.txt"), b"real bytes\n").unwrap();
    symlink("realdir", directory.path().join("linkdir")).unwrap();
    let before = snapshot_worktree(directory.path());
    let before_index = git_ls_files_bytes(directory.path());

    let err = mv::apply(
        &repo,
        directory.path(),
        &options(false, false, false, &["linkdir/a.txt", "moved.txt"]),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("source is beyond a symbolic link"),
        "unexpected error: {err}"
    );
    assert_eq!(snapshot_worktree(directory.path()), before);
    assert_eq!(git_ls_files_bytes(directory.path()), before_index);
    assert!(
        transaction::pending(&RecoveryRepository::open(directory.path()).unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn source_below_a_missing_symlink_target_matches_git_bad_source() {
    let left = symlinked_source_fixture();
    let right = symlinked_source_fixture();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        symlink("missing", directory.join("linkdir")).unwrap();
    }
    let before = snapshot_worktree(left.path());
    let before_index = git_ls_files_bytes(left.path());

    let err = mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["linkdir/a.txt", "moved.txt"]),
    )
    .unwrap_err();
    let oracle = git_cmd(
        right.path(),
        &[
            OsStr::new("mv"),
            OsStr::new("linkdir/a.txt"),
            OsStr::new("moved.txt"),
        ],
    );
    assert!(!oracle.status.success());
    let oracle_message = String::from_utf8_lossy(&oracle.stderr);
    assert!(
        oracle_message.contains("bad source, source=linkdir/a.txt, destination=moved.txt"),
        "{oracle_message}"
    );
    assert!(
        err.to_string()
            .contains("bad source, source=linkdir/a.txt, destination=moved.txt"),
        "unexpected error: {err}"
    );
    assert_eq!(snapshot_worktree(left.path()), before);
    assert_eq!(git_ls_files_bytes(left.path()), before_index);
    assert!(
        transaction::pending(&RecoveryRepository::open(left.path()).unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn destination_below_a_symlinked_directory_matches_git_refusal() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::create_dir(directory.join("realdir")).unwrap();
        symlink("realdir", directory.join("linkdir")).unwrap();
    }
    let before = snapshot_worktree(left.path());
    let before_index = git_ls_files_bytes(left.path());

    let err = mv::apply(
        &repo,
        left.path(),
        &options(false, false, false, &["a.txt", "linkdir/a.txt"]),
    )
    .unwrap_err();
    let oracle = git_cmd(
        right.path(),
        &[
            OsStr::new("mv"),
            OsStr::new("a.txt"),
            OsStr::new("linkdir/a.txt"),
        ],
    );
    assert!(!oracle.status.success());
    let oracle_message = String::from_utf8_lossy(&oracle.stderr);
    assert!(
        oracle_message.contains("destination is beyond a symbolic link"),
        "{oracle_message}"
    );
    assert!(
        err.to_string()
            .contains("destination is beyond a symbolic link"),
        "unexpected error: {err}"
    );
    assert_eq!(snapshot_worktree(left.path()), before);
    assert_eq!(git_ls_files_bytes(left.path()), before_index);
    assert!(
        transaction::pending(&RecoveryRepository::open(left.path()).unwrap())
            .unwrap()
            .is_none()
    );
}
