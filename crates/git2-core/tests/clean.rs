#![cfg(unix)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::clean::{self, CleanEntry, CleanOptions};
use git2_core::recovery::{RecoveryStore, View};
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
        fs::write(directory.join("loose.txt"), b"loose\n").unwrap();
        fs::create_dir_all(directory.join("tree/sub")).unwrap();
        fs::write(directory.join("tree/a.txt"), b"a\n").unwrap();
        fs::write(directory.join("tree/sub/b.txt"), b"b\n").unwrap();
        fs::create_dir_all(directory.join("mixed")).unwrap();
        fs::write(directory.join("mixed/visible.txt"), b"visible\n").unwrap();
        fs::write(directory.join("mixed/secret.log"), b"ignored\n").unwrap();
        fs::write(directory.join("ignored.log"), b"ignored root\n").unwrap();
    }
    (left, right)
}

fn options(dry_run: bool, force: bool, dirs: bool, paths: &[&str]) -> CleanOptions {
    CleanOptions {
        dry_run,
        force,
        dirs,
        paths: paths.iter().map(OsStr::new).map(OsString::from).collect(),
    }
}

fn preview_lines(directory: &Path, opts: &CleanOptions, cwd: &Path) -> Vec<String> {
    let repo = LocalRepository::discover(directory).unwrap();
    let plan = clean::plan(&repo, cwd, opts).unwrap();
    let cwd_rel = clean::cwd_relative(&repo, cwd).unwrap();
    plan.entries
        .iter()
        .map(|entry| clean::format_clean_line("Would remove ", entry, cwd_rel.as_slice()))
        .collect()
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

#[test]
fn dry_run_lines_match_git_clean() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let sidecar_before = snapshot_sidecar(repo.git_dir());

    for (flags, git_args) in [
        (options(true, false, false, &[]), vec!["clean", "-n"]),
        (options(false, true, false, &[]), vec!["clean", "-n"]),
        (options(true, false, true, &[]), vec!["clean", "-nd"]),
        (options(true, true, true, &[]), vec!["clean", "-nd"]),
    ] {
        assert_eq!(
            preview_lines(left.path(), &flags, left.path()),
            git(right.path(), &git_args).lines().collect::<Vec<_>>(),
            "flags {flags:?} disagree with git {git_args:?}"
        );
    }
    assert_eq!(
        snapshot_worktree(left.path()),
        snapshot_worktree(right.path()),
        "dry run must never mutate the worktree"
    );
    assert_eq!(operation_count(left.path()), 1);
    assert_eq!(
        snapshot_sidecar(repo.git_dir()),
        sidecar_before,
        "dry run must not write views, CAS entries, or operations"
    );
}

#[test]
fn force_removal_matches_git_clean_including_status() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let outcome = clean::apply(&repo, left.path(), &options(false, true, true, &[])).unwrap();
    let cwd_rel = clean::cwd_relative(&repo, left.path()).unwrap();
    let ours: Vec<String> = outcome
        .entries
        .iter()
        .map(|entry| clean::format_clean_line("Removing ", entry, cwd_rel.as_slice()))
        .collect();
    let theirs: Vec<String> = git(right.path(), &["clean", "-fd"])
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(ours, theirs);
    assert_eq!(
        git_status_bytes(left.path()),
        git_status_bytes(right.path())
    );
    assert_eq!(
        fs::read(left.path().join("mixed/secret.log")).unwrap(),
        b"ignored\n"
    );
    assert_eq!(
        fs::read(left.path().join("ignored.log")).unwrap(),
        b"ignored root\n"
    );
    assert_eq!(operation_count(left.path()), 2);
    assert!(outcome.changed);
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn without_dirs_untracked_directory_files_are_kept() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    clean::apply(&repo, left.path(), &options(false, true, false, &[])).unwrap();
    git(right.path(), &["clean", "-f"]);
    assert_eq!(
        git_status_bytes(left.path()),
        git_status_bytes(right.path())
    );
    assert_eq!(fs::read(left.path().join("tree/a.txt")).unwrap(), b"a\n");
    assert_eq!(
        fs::read(left.path().join("mixed/visible.txt")).unwrap(),
        b"visible\n"
    );
    assert!(!left.path().join("loose.txt").exists());
}

#[test]
fn literal_pathspecs_and_subdirectory_cwd_match_git() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // Explicit directory pathspec is recursive even without -d, like Git.
    assert_eq!(
        preview_lines(
            left.path(),
            &options(true, false, false, &["tree"]),
            left.path()
        ),
        git(right.path(), &["clean", "-n", "tree"])
            .lines()
            .collect::<Vec<_>>()
    );
    // Explicit file pathspec inside an untracked directory is removed on its own.
    assert_eq!(
        preview_lines(
            left.path(),
            &options(true, false, false, &["tree/sub/b.txt"]),
            left.path(),
        ),
        git(right.path(), &["clean", "-n", "tree/sub/b.txt"])
            .lines()
            .collect::<Vec<_>>()
    );

    let sub_left = left.path().join("mixed");
    let sub_right = right.path().join("mixed");
    assert_eq!(
        preview_lines(left.path(), &options(true, false, false, &[]), &sub_left),
        git(&sub_right, &["clean", "-n"])
            .lines()
            .collect::<Vec<_>>()
    );
    assert_eq!(
        preview_lines(left.path(), &options(true, false, true, &[]), &sub_left,),
        git(&sub_right, &["clean", "-nd"])
            .lines()
            .collect::<Vec<_>>()
    );
}

#[test]
fn non_utf8_executable_and_symlink_names_are_quoted_like_git() {
    let left = init_repo();
    let right = init_repo();
    let weird = OsStr::from_bytes(b"bad\nname_\xff");
    for directory in [left.path(), right.path()] {
        fs::write(directory.join(weird), b"weird\n").unwrap();
        fs::write(directory.join("-dash"), b"dash\n").unwrap();
        fs::write(directory.join("tab\tname"), b"tab\n").unwrap();
        fs::write(directory.join("run.sh"), b"#!/bin/sh\n").unwrap();
        fs::set_permissions(directory.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("root.txt", directory.join("link")).unwrap();
    }
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    assert_eq!(
        preview_lines(left.path(), &options(true, false, false, &[]), left.path()),
        git(right.path(), &["clean", "-n"])
            .lines()
            .collect::<Vec<_>>()
    );

    let before = snapshot_worktree(left.path());
    let outcome = clean::apply(&repo, left.path(), &options(false, true, false, &[])).unwrap();
    assert_eq!(outcome.entries.len(), 5);
    undo::apply(&repo).unwrap();
    assert_eq!(snapshot_worktree(left.path()), before);
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn undo_restores_every_removed_file_and_empty_dirs_remain_unrecreated() {
    let directory = init_repo();
    fs::write(directory.path().join("plain.txt"), b"plain\n").unwrap();
    fs::write(directory.path().join("exec.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(
        directory.path().join("exec.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let weird = OsStr::from_bytes(b"odd_\xff name");
    fs::write(directory.path().join(weird), b"\x00\x01binary\n").unwrap();
    symlink("root.txt", directory.path().join("link")).unwrap();
    fs::create_dir_all(directory.path().join("whole/sub")).unwrap();
    fs::write(directory.path().join("whole/sub/deep.txt"), b"deep\n").unwrap();
    fs::create_dir(directory.path().join("empty-dir")).unwrap();
    let before = snapshot_worktree(directory.path());

    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    clean::apply(&repo, directory.path(), &options(false, true, true, &[])).unwrap();
    assert!(!directory.path().join("plain.txt").exists());
    assert!(!directory.path().join("whole").exists());
    assert!(!directory.path().join("empty-dir").exists());

    undo::apply(&repo).unwrap();
    let after = snapshot_worktree(directory.path());
    let restored: Vec<_> = after
        .iter()
        .filter(|(path, _, _)| path.as_os_str() != OsStr::new("empty-dir"))
        .cloned()
        .collect();
    let expected: Vec<_> = before
        .iter()
        .filter(|(path, _, _)| path.as_os_str() != OsStr::new("empty-dir"))
        .cloned()
        .collect();
    assert_eq!(restored, expected);
    assert!(
        !directory.path().join("empty-dir").exists(),
        "empty untracked directories are not captured by views and are not recreated by undo"
    );
    assert_eq!(
        fs::read(directory.path().join(weird)).unwrap(),
        b"\x00\x01binary\n"
    );
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn failpoint_matrix_reconciles_without_losing_captured_files() {
    let failpoints = [
        Failpoint::BeforePendingWrite,
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for failpoint in failpoints {
        let directory = init_repo();
        fs::write(directory.path().join("file.txt"), b"precious\n").unwrap();
        fs::create_dir_all(directory.path().join("dir")).unwrap();
        fs::write(directory.path().join("dir/child.txt"), b"child\n").unwrap();
        let repo = LocalRepository::discover(directory.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();

        let err = clean::apply_with_hook(
            &repo,
            directory.path(),
            &options(false, true, true, &[]),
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

        // Either the operation finalized (files gone) or it aborted (files intact); in both
        // cases the durable recovery head must still reference a readable view.
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        let operation = store.read_operation(store.head().unwrap()).unwrap();
        store.read_view(operation.after).unwrap();
    }
}

#[test]
fn rollback_after_partial_removal_restores_pre_operation_view() {
    let directory = init_repo();
    fs::write(directory.path().join("file.txt"), b"precious\n").unwrap();
    fs::create_dir_all(directory.path().join("dir")).unwrap();
    fs::write(directory.path().join("dir/child.txt"), b"child\n").unwrap();
    let before = snapshot_worktree(directory.path());
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();

    let err = clean::apply_with_hook(
        &repo,
        directory.path(),
        &options(false, true, true, &[]),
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
fn oversized_file_refuses_before_any_removal() {
    let directory = init_repo();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions {
        max_file_bytes: 1024,
    })
    .unwrap();
    fs::write(directory.path().join("small.txt"), b"small\n").unwrap();
    fs::write(directory.path().join("big.bin"), vec![7_u8; 4096]).unwrap();
    let before = fs::read(directory.path().join("small.txt")).unwrap();
    let operations = operation_count(directory.path());

    for force in [false, true] {
        let err =
            clean::apply(&repo, directory.path(), &options(!force, force, true, &[])).unwrap_err();
        assert!(
            err.to_string().contains("big.bin") && err.to_string().contains("safety limit"),
            "unexpected error: {err}"
        );
    }
    assert_eq!(
        fs::read(directory.path().join("small.txt")).unwrap(),
        before
    );
    assert_eq!(operation_count(directory.path()), operations);
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
}

#[test]
fn nested_repository_refuses_before_any_removal() {
    let directory = init_repo();
    fs::write(directory.path().join("loose.txt"), b"loose\n").unwrap();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    // The nested repository is created after adoption: adoption itself refuses nested repos.
    let nested = directory.path().join("nested");
    fs::create_dir(&nested).unwrap();
    git(&nested, &["init", "--quiet", "-b", "main"]);
    fs::write(nested.join("inner.txt"), b"inner\n").unwrap();

    let err = clean::apply(&repo, directory.path(), &options(false, true, true, &[])).unwrap_err();
    assert!(
        err.to_string().contains("cannot be captured faithfully"),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(nested.join("inner.txt")).unwrap(), b"inner\n");
    assert_eq!(
        fs::read(directory.path().join("loose.txt")).unwrap(),
        b"loose\n"
    );
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
    assert!(!store.has_pending().unwrap());
}

#[test]
fn unadopted_repository_is_refused_before_any_mutation() {
    let directory = init_repo();
    fs::write(directory.path().join("loose.txt"), b"loose\n").unwrap();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let err = clean::apply(&repo, directory.path(), &options(false, true, true, &[])).unwrap_err();
    assert!(
        err.to_string().contains("run `git2 adopt`"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fs::read(directory.path().join("loose.txt")).unwrap(),
        b"loose\n"
    );
}

#[test]
fn empty_plan_does_not_append_history() {
    let directory = init_repo();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    let outcome = clean::apply(&repo, directory.path(), &options(false, true, true, &[])).unwrap();
    assert!(!outcome.changed);
    assert!(outcome.entries.is_empty());
    assert_eq!(operation_count(directory.path()), 1);
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
    let current: View = store.read_view(store.current_view().unwrap()).unwrap();
    assert!(current.files.iter().all(|file| file.path != b"missing"));
}

#[test]
fn path_escaping_and_git_metadata_are_refused() {
    let directory = init_repo();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let escaping = options(true, false, false, &["../outside"]);
    assert!(
        clean::plan(&repo, directory.path(), &escaping)
            .unwrap_err()
            .to_string()
            .contains("escapes repository worktree")
    );
    let metadata = options(true, false, false, &[".git/config"]);
    assert!(
        clean::plan(&repo, directory.path(), &metadata)
            .unwrap_err()
            .to_string()
            .contains("Git metadata")
    );
}

#[test]
fn cwd_inside_wholly_untracked_directory_is_refused() {
    let directory = init_repo();
    let untracked = directory.path().join("untracked");
    fs::create_dir(&untracked).unwrap();
    fs::write(untracked.join("child.txt"), b"child\n").unwrap();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    // Without -d Git reports nothing here; with -d it refuses to remove the cwd itself.
    assert!(
        preview_lines(
            directory.path(),
            &options(true, false, false, &[]),
            &untracked
        )
        .is_empty()
    );
    let err = clean::apply(&repo, &untracked, &options(false, true, true, &[])).unwrap_err();
    assert!(
        err.to_string().contains("current working directory"),
        "unexpected error: {err}"
    );
    assert_eq!(fs::read(untracked.join("child.txt")).unwrap(), b"child\n");
}

#[test]
fn clean_entry_format_appends_slash_for_directories() {
    let entry = CleanEntry {
        path: b"dir/sub".as_slice().into(),
        is_dir: true,
    };
    assert_eq!(
        clean::format_clean_line("Would remove ", &entry, b""),
        "Would remove dir/sub/"
    );
}

/// Two byte-identical repos with a populated and an empty ignored directory (neither is part
/// of a recovery view). The right-hand copy is driven by real Git as the compatibility oracle.
fn ignored_dir_repos() -> (tempfile::TempDir, tempfile::TempDir) {
    let left = tempfile::tempdir().unwrap();
    let right = tempfile::tempdir().unwrap();
    for directory in [left.path(), right.path()] {
        git(
            directory,
            &["init", "--quiet", "-b", "main", "--object-format=sha1"],
        );
        fs::write(directory.join("tracked"), b"tracked\n").unwrap();
        fs::write(directory.join(".gitignore"), b"ignored/\nempty-ignored/\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "init"]);
        fs::create_dir_all(directory.join("ignored/inner")).unwrap();
        fs::write(directory.join("ignored/secret"), b"precious\n").unwrap();
        fs::create_dir(directory.join("empty-ignored")).unwrap();
        fs::write(directory.join("loose.txt"), b"loose\n").unwrap();
    }
    (left, right)
}

#[test]
fn clean_fd_keeps_ignored_directories_like_git() {
    let (left, right) = ignored_dir_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    assert_eq!(
        preview_lines(left.path(), &options(true, false, true, &[]), left.path()),
        git(right.path(), &["clean", "-nd"])
            .lines()
            .collect::<Vec<_>>()
    );
    let outcome = clean::apply(&repo, left.path(), &options(false, true, true, &[])).unwrap();
    assert_eq!(
        outcome.entries,
        vec![CleanEntry {
            path: b"loose.txt".as_slice().into(),
            is_dir: false
        }],
        "clean must report only the untracked file, never ignored dirs: {:?}",
        outcome.entries
    );
    git(right.path(), &["clean", "-fd"]);
    assert_eq!(
        git_status_bytes(left.path()),
        git_status_bytes(right.path())
    );
    assert_eq!(
        fs::read(left.path().join("ignored/secret")).unwrap(),
        b"precious\n"
    );
    assert!(left.path().join("ignored/inner").is_dir());
    assert!(left.path().join("empty-ignored").is_dir());
    assert!(right.path().join("empty-ignored").is_dir());

    undo::apply(&repo).unwrap();
    assert_eq!(fs::read(left.path().join("loose.txt")).unwrap(), b"loose\n");
    assert_eq!(
        fs::read(left.path().join("ignored/secret")).unwrap(),
        b"precious\n"
    );
    assert!(left.path().join("ignored/inner").is_dir());
    assert!(left.path().join("empty-ignored").is_dir());
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn clean_fd_explicit_ignored_dir_pathspec_matches_git() {
    let (left, right) = ignored_dir_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    assert_eq!(
        preview_lines(
            left.path(),
            &options(true, false, true, &["ignored", "empty-ignored"]),
            left.path()
        ),
        git(
            right.path(),
            &["clean", "-nd", "--", "ignored", "empty-ignored"]
        )
        .lines()
        .collect::<Vec<_>>()
    );
    let outcome = clean::apply(
        &repo,
        left.path(),
        &options(false, true, true, &["ignored", "empty-ignored"]),
    )
    .unwrap();
    assert!(outcome.entries.is_empty());
    assert_eq!(
        fs::read(left.path().join("ignored/secret")).unwrap(),
        b"precious\n"
    );
    assert!(left.path().join("empty-ignored").is_dir());
}

#[test]
fn clean_fd_keeps_non_utf8_ignored_directory_like_git() {
    let left = tempfile::tempdir().unwrap();
    let right = tempfile::tempdir().unwrap();
    let weird = OsStr::from_bytes(b"weird_\xffdir");
    for directory in [left.path(), right.path()] {
        git(
            directory,
            &["init", "--quiet", "-b", "main", "--object-format=sha1"],
        );
        fs::write(directory.join("tracked"), b"tracked\n").unwrap();
        fs::write(directory.join(".gitignore"), b"weird_\xffdir/\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "init"]);
        fs::create_dir(directory.join(weird)).unwrap();
        fs::write(directory.join(weird).join("secret"), b"precious\n").unwrap();
        fs::write(directory.join("loose.txt"), b"loose\n").unwrap();
    }
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    assert_eq!(
        preview_lines(left.path(), &options(true, false, true, &[]), left.path()),
        git(right.path(), &["clean", "-nd"])
            .lines()
            .collect::<Vec<_>>()
    );
    clean::apply(&repo, left.path(), &options(false, true, true, &[])).unwrap();
    git(right.path(), &["clean", "-fd"]);
    assert_eq!(
        fs::read(left.path().join(weird).join("secret")).unwrap(),
        b"precious\n"
    );
    assert_eq!(
        git_status_bytes(left.path()),
        git_status_bytes(right.path())
    );
}

#[test]
fn clean_fd_keeps_ancestor_of_nested_ignored_dir_like_git() {
    let left = tempfile::tempdir().unwrap();
    let right = tempfile::tempdir().unwrap();
    for directory in [left.path(), right.path()] {
        git(
            directory,
            &["init", "--quiet", "-b", "main", "--object-format=sha1"],
        );
        fs::write(directory.join("tracked"), b"tracked\n").unwrap();
        fs::write(directory.join(".gitignore"), b"sub/ignored/\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "init"]);
        fs::create_dir_all(directory.join("sub/ignored")).unwrap();
        fs::write(directory.join("sub/loose.txt"), b"loose\n").unwrap();
    }
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    assert_eq!(
        preview_lines(left.path(), &options(true, false, true, &[]), left.path()),
        git(right.path(), &["clean", "-nd"])
            .lines()
            .collect::<Vec<_>>()
    );
    let outcome = clean::apply(&repo, left.path(), &options(false, true, true, &[])).unwrap();
    assert_eq!(
        git(right.path(), &["clean", "-fd"]),
        "Removing sub/loose.txt\n"
    );
    let cwd_rel = clean::cwd_relative(&repo, left.path()).unwrap();
    let ours: Vec<String> = outcome
        .entries
        .iter()
        .map(|entry| clean::format_clean_line("Removing ", entry, cwd_rel.as_slice()))
        .collect();
    assert_eq!(ours, vec!["Removing sub/loose.txt"]);
    assert!(left.path().join("sub/ignored").is_dir());
    assert_eq!(
        git_status_bytes(left.path()),
        git_status_bytes(right.path())
    );

    undo::apply(&repo).unwrap();
    assert_eq!(
        fs::read(left.path().join("sub/loose.txt")).unwrap(),
        b"loose\n"
    );
    assert!(left.path().join("sub/ignored").is_dir());
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn clean_race_refuses_before_removal_and_leaves_uncaptured_file_alone() {
    let directory = init_repo();
    fs::create_dir_all(directory.path().join("junk")).unwrap();
    fs::write(directory.path().join("junk/old.txt"), b"captured\n").unwrap();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();

    let err = clean::apply_with_hook(
        &repo,
        directory.path(),
        &options(false, true, true, &[]),
        |failpoint| {
            if failpoint == Failpoint::AfterPrepare {
                fs::write(
                    directory.path().join("junk/new.txt"),
                    b"uncaptured precious\n",
                )
                .unwrap();
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert!(
        err.to_string()
            .contains("repository changed during capture"),
        "unexpected error: {err}"
    );
    assert_eq!(
        fs::read(directory.path().join("junk/new.txt")).unwrap(),
        b"uncaptured precious\n"
    );
    assert_eq!(
        fs::read(directory.path().join("junk/old.txt")).unwrap(),
        b"captured\n",
        "a refused clean must not remove captured files"
    );
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
    assert!(!store.has_pending().unwrap());
}
