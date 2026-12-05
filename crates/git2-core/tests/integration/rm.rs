use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::recovery::{RecoveryStore, View};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::rm::{self, RmOptions};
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

fn git_stdout_bytes(directory: &Path, args: &[&str]) -> Vec<u8> {
    let output = git_cmd(directory, &args.iter().map(OsStr::new).collect::<Vec<_>>());
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_failure(directory: &Path, args: &[&str]) -> String {
    let output = git_cmd(directory, &args.iter().map(OsStr::new).collect::<Vec<_>>());
    assert!(
        !output.status.success(),
        "git {args:?} unexpectedly succeeded"
    );
    String::from_utf8_lossy(&output.stderr)
        .trim_end()
        .to_owned()
}

fn init_repo() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(
        directory.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    directory
}

fn twin_repos() -> (tempfile::TempDir, tempfile::TempDir) {
    let left = init_repo();
    let right = init_repo();
    for directory in [left.path(), right.path()] {
        fs::write(directory.join("root.txt"), b"root\n").unwrap();
        fs::create_dir_all(directory.join("tree/sub")).unwrap();
        fs::write(directory.join("tree/a.txt"), b"a\n").unwrap();
        fs::write(directory.join("tree/sub/b.txt"), b"b\n").unwrap();
        fs::write(directory.join("other.txt"), b"other\n").unwrap();
        git(directory, &["add", "."]);
        git(directory, &["commit", "-q", "-m", "initial"]);
    }
    (left, right)
}

fn options(paths: &[&str], recursive: bool, force: bool, cached: bool) -> RmOptions {
    RmOptions {
        recursive,
        force,
        cached,
        dry_run: false,
        quiet: false,
        ignore_unmatch: false,
        paths: paths.iter().map(OsStr::new).map(OsString::from).collect(),
    }
}

fn rm_message(error: &git2_core::Error) -> String {
    let text = error.to_string();
    text.strip_prefix("unsupported repository: ")
        .unwrap_or(&text)
        .to_owned()
}

fn lines(entries: &[rm::RmEntry]) -> Vec<u8> {
    entries
        .iter()
        .flat_map(|entry| rm::format_rm_line(entry.path.as_slice()))
        .collect()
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

fn status_z(directory: &Path) -> Vec<u8> {
    git_stdout_bytes(
        directory,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored",
        ],
    )
}

#[test]
fn removal_matches_git_for_files_directories_and_globs() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let outcome = rm::apply(
        &repo,
        left.path(),
        &options(&["root.txt", "tree"], true, false, false),
    )
    .unwrap();
    let theirs = git_stdout_bytes(right.path(), &["rm", "-r", "--", "root.txt", "tree"]);
    assert_eq!(lines(&outcome.entries), theirs);
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );
    assert_eq!(status_z(left.path()), status_z(right.path()));
    assert_eq!(
        snapshot_worktree(left.path()),
        snapshot_worktree(right.path())
    );
    assert!(!left.path().join("tree").exists());
    assert_eq!(operation_count(left.path()), 2);
    git(left.path(), &["fsck", "--full", "--strict"]);

    // A glob matches files directly and needs no -r, exactly like Git.
    let outcome = rm::apply(
        &repo,
        left.path(),
        &options(&["*er.txt"], false, false, false),
    )
    .unwrap();
    let theirs = git_stdout_bytes(right.path(), &["rm", "--", "*er.txt"]);
    assert_eq!(lines(&outcome.entries), theirs);
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cached_dry_run_quiet_and_ignore_unmatch_match_git() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before_index = git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]);
    let before_worktree = snapshot_worktree(left.path());
    let operations = operation_count(left.path());

    let plan = rm::plan(
        &repo,
        left.path(),
        &options(&["root.txt"], false, false, false),
    )
    .unwrap();
    assert_eq!(
        lines(&plan.entries),
        git_stdout_bytes(right.path(), &["rm", "-n", "--", "root.txt"])
    );
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        before_index
    );
    assert_eq!(snapshot_worktree(left.path()), before_worktree);
    assert_eq!(operation_count(left.path()), operations);
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );

    let mut quiet = options(&["root.txt"], false, false, false);
    quiet.quiet = true;
    let outcome = rm::apply(&repo, left.path(), &quiet).unwrap();
    assert_eq!(outcome.entries.len(), 1);
    assert_eq!(outcome.entries[0].path.as_slice(), b"root.txt");
    git(right.path(), &["rm", "-q", "--", "root.txt"]);
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );

    let mut ignored = options(&["not-there"], false, false, false);
    ignored.ignore_unmatch = true;
    let outcome = rm::apply(&repo, left.path(), &ignored).unwrap();
    assert!(!outcome.changed);
    assert!(outcome.entries.is_empty());
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cached_removal_keeps_the_worktree_and_undo_restores_the_index() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before_index = git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]);
    let before_worktree = snapshot_worktree(left.path());

    let outcome = rm::apply(
        &repo,
        left.path(),
        &options(&["tree/a.txt"], false, false, true),
    )
    .unwrap();
    let theirs = git_stdout_bytes(right.path(), &["rm", "--cached", "--", "tree/a.txt"]);
    assert_eq!(lines(&outcome.entries), theirs);
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );
    assert_eq!(status_z(left.path()), status_z(right.path()));
    assert_eq!(
        fs::read(left.path().join("tree/a.txt")).unwrap(),
        b"a\n",
        "--cached must leave the file alone"
    );

    undo::apply(&repo).unwrap();
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        before_index
    );
    assert_eq!(snapshot_worktree(left.path()), before_worktree);
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn refusal_messages_match_git_and_write_nothing() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for (name, setup, args, cached) in [
        (
            "local",
            &[("root.txt", b"A\n".as_slice())][..],
            vec!["root.txt"],
            false,
        ),
        (
            "staged",
            &[("root.txt", b"A2\n".as_slice())][..],
            vec!["root.txt"],
            false,
        ),
        (
            "both",
            &[("root.txt", b"A3\n".as_slice())][..],
            vec!["root.txt"],
            false,
        ),
        (
            "both cached",
            &[("root.txt", b"A4\n".as_slice())][..],
            vec!["root.txt"],
            true,
        ),
        (
            "many local",
            &[
                ("root.txt", b"A5\n".as_slice()),
                ("other.txt", b"O5\n".as_slice()),
            ][..],
            vec!["root.txt", "other.txt"],
            false,
        ),
    ] {
        git_cmd(
            left.path(),
            &[OsStr::new("reset"), OsStr::new("-q"), OsStr::new("--hard")],
        );
        git_cmd(
            right.path(),
            &[OsStr::new("reset"), OsStr::new("-q"), OsStr::new("--hard")],
        );
        for (path, bytes) in setup {
            fs::write(left.path().join(path), bytes).unwrap();
            fs::write(right.path().join(path), bytes).unwrap();
            if name != "local" && name != "many local" {
                git(left.path(), &["add", path]);
                git(right.path(), &["add", path]);
            }
        }
        if name == "both" || name == "both cached" {
            fs::write(left.path().join("root.txt"), b"A6\n").unwrap();
            fs::write(right.path().join("root.txt"), b"A6\n").unwrap();
        }
        let index_before = git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]);
        let worktree_before = snapshot_worktree(left.path());
        let mut git_args = vec!["rm"];
        if cached {
            git_args.push("--cached");
        }
        git_args.push("--");
        git_args.extend(args.iter().copied());
        let expected = git_failure(right.path(), &git_args);

        let mut opts = options(&args, false, false, cached);
        opts.dry_run = false;
        let error = rm::apply(&repo, left.path(), &opts).unwrap_err();
        assert_eq!(rm_message(&error), expected, "{name}");
        assert_eq!(
            git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
            index_before,
            "{name}: index changed on refusal"
        );
        assert_eq!(snapshot_worktree(left.path()), worktree_before, "{name}");
        assert!(
            !RecoveryStore::open(repo.git_dir())
                .unwrap()
                .has_pending()
                .unwrap(),
            "{name}"
        );
        // The read-only planner gives the same refusal and never writes.
        let plan_error = rm::plan(&repo, left.path(), &opts).unwrap_err();
        assert_eq!(rm_message(&plan_error), expected, "{name}: plan");
    }
}

#[test]
fn mixed_safety_categories_match_git_message_order_and_plural_forms() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // root.txt: local modification only.
    fs::write(left.path().join("root.txt"), b"local\n").unwrap();
    fs::write(right.path().join("root.txt"), b"local\n").unwrap();
    // other.txt: staged change only.
    fs::write(left.path().join("other.txt"), b"staged\n").unwrap();
    fs::write(right.path().join("other.txt"), b"staged\n").unwrap();
    git(left.path(), &["add", "other.txt"]);
    git(right.path(), &["add", "other.txt"]);
    // tree/a.txt: staged and local content different from both file and HEAD.
    fs::write(left.path().join("tree/a.txt"), b"both staged\n").unwrap();
    fs::write(right.path().join("tree/a.txt"), b"both staged\n").unwrap();
    git(left.path(), &["add", "tree/a.txt"]);
    git(right.path(), &["add", "tree/a.txt"]);
    fs::write(left.path().join("tree/a.txt"), b"both local\n").unwrap();
    fs::write(right.path().join("tree/a.txt"), b"both local\n").unwrap();

    let expected = git_failure(
        right.path(),
        &["rm", "--", "root.txt", "other.txt", "tree/a.txt"],
    );
    let error = rm::apply(
        &repo,
        left.path(),
        &options(
            &["root.txt", "other.txt", "tree/a.txt"],
            false,
            false,
            false,
        ),
    )
    .unwrap_err();
    assert_eq!(rm_message(&error), expected);
}

#[test]
fn missing_worktree_file_is_removed_even_with_staged_content() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for directory in [left.path(), right.path()] {
        fs::write(directory.join("root.txt"), b"staged only\n").unwrap();
        git(directory, &["add", "root.txt"]);
        fs::remove_file(directory.join("root.txt")).unwrap();
    }
    let outcome = rm::apply(
        &repo,
        left.path(),
        &options(&["root.txt"], false, false, false),
    )
    .unwrap();
    let theirs = git_stdout_bytes(right.path(), &["rm", "--", "root.txt"]);
    assert_eq!(lines(&outcome.entries), theirs);
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );
    assert_eq!(status_z(left.path()), status_z(right.path()));
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn unmatched_and_directory_messages_match_git() {
    let (left, right) = twin_repos();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let expected = git_failure(right.path(), &["rm", "--", "tree"]);
    let error =
        rm::apply(&repo, left.path(), &options(&["tree"], false, false, false)).unwrap_err();
    assert_eq!(rm_message(&error), expected);

    let expected = git_failure(right.path(), &["rm", "--", "not-there"]);
    let error = rm::apply(
        &repo,
        left.path(),
        &options(&["not-there"], false, false, false),
    )
    .unwrap_err();
    assert_eq!(rm_message(&error), expected);
    assert_eq!(operation_count(left.path()), 1);

    let mut ignored = options(&["not-there"], false, false, false);
    ignored.ignore_unmatch = true;
    let outcome = rm::apply(&repo, left.path(), &ignored).unwrap();
    assert!(!outcome.changed);
    assert!(outcome.entries.is_empty());
}

#[test]
fn cached_removal_of_a_tracked_ignored_file_matches_git() {
    let left = init_repo();
    let right = init_repo();
    for directory in [left.path(), right.path()] {
        fs::write(directory.join(".gitignore"), b"*.log\n").unwrap();
        fs::write(directory.join("a.log"), b"log\n").unwrap();
        git(directory, &["add", ".gitignore"]);
        git(directory, &["add", "-f", "a.log"]);
        git(directory, &["commit", "-q", "-m", "ignored tracked"]);
    }
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before_index = git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]);

    let outcome = rm::apply(&repo, left.path(), &options(&["a.log"], false, false, true)).unwrap();
    let theirs = git_stdout_bytes(right.path(), &["rm", "--cached", "--", "a.log"]);
    assert_eq!(lines(&outcome.entries), theirs);
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );
    assert_eq!(status_z(left.path()), status_z(right.path()));
    assert_eq!(fs::read(left.path().join("a.log")).unwrap(), b"log\n");

    undo::apply(&repo).unwrap();
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        before_index
    );
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn byte_unsafe_and_leading_dash_paths_are_removed_and_quoted_like_git() {
    let left = init_repo();
    let right = init_repo();
    let weird = OsStr::from_bytes(b"bad\nname_\xff");
    let tabbed = OsStr::from_bytes(b"tab\tname");
    let dash = OsStr::new("-dash");
    for directory in [left.path(), right.path()] {
        fs::write(directory.join(weird), b"weird\n").unwrap();
        fs::write(directory.join(tabbed), b"tab\n").unwrap();
        fs::write(directory.join(dash), b"dash\n").unwrap();
        fs::write(directory.join("plain.txt"), b"plain\n").unwrap();
        git_cmd(
            directory,
            &[
                OsStr::new("add"),
                OsStr::new("--"),
                weird,
                tabbed,
                dash,
                OsStr::new("plain.txt"),
            ],
        );
        git_cmd(
            directory,
            &[OsStr::new("commit"), OsStr::new("-qm"), OsStr::new("weird")],
        );
    }
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let paths: Vec<OsString> = [weird, tabbed, dash]
        .into_iter()
        .map(OsString::from)
        .collect();
    let opts = RmOptions {
        recursive: false,
        force: false,
        cached: false,
        dry_run: false,
        quiet: false,
        ignore_unmatch: false,
        paths,
    };
    let outcome = rm::apply(&repo, left.path(), &opts).unwrap();
    let expected = git_cmd(
        right.path(),
        &[OsStr::new("rm"), OsStr::new("--"), weird, tabbed, dash],
    );
    assert!(expected.status.success());
    assert_eq!(lines(&outcome.entries), expected.stdout);
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );
    assert_eq!(status_z(left.path()), status_z(right.path()));
    assert!(!left.path().join(weird).exists());
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn undo_restores_removed_bytes_modes_and_index() {
    let directory = init_repo();
    fs::create_dir_all(directory.path().join("dir")).unwrap();
    fs::write(directory.path().join("dir/plain.txt"), b"plain\n").unwrap();
    fs::write(directory.path().join("dir/exec.sh"), b"#!/bin/sh\n").unwrap();
    fs::set_permissions(
        directory.path().join("dir/exec.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    let weird = OsStr::from_bytes(b"odd_\xff name");
    fs::write(
        directory.path().join("dir").join(weird),
        b"\x00\x01binary\n",
    )
    .unwrap();
    symlink("plain.txt", directory.path().join("dir/link")).unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "fixture"]);
    let before_worktree = snapshot_worktree(directory.path());
    let before_index = git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]);

    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    rm::apply(
        &repo,
        directory.path(),
        &options(&["dir"], true, false, false),
    )
    .unwrap();
    assert!(!directory.path().join("dir").exists());

    undo::apply(&repo).unwrap();
    assert_eq!(snapshot_worktree(directory.path()), before_worktree);
    assert_eq!(
        git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]),
        before_index
    );
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn failpoint_matrix_reconciles_or_rolls_back_safely() {
    for failpoint in [
        Failpoint::BeforePendingWrite,
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ] {
        let directory = init_repo();
        fs::create_dir_all(directory.path().join("tree/sub")).unwrap();
        fs::write(directory.path().join("tree/a.txt"), b"a\n").unwrap();
        fs::write(directory.path().join("tree/sub/b.txt"), b"b\n").unwrap();
        git(directory.path(), &["add", "."]);
        git(directory.path(), &["commit", "-q", "-m", "initial"]);
        let repo = LocalRepository::discover(directory.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();

        let error = rm::apply_with_hook(
            &repo,
            directory.path(),
            &options(&["tree"], true, false, false),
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
            error.to_string().contains("injected failure"),
            "{failpoint:?}: {error}"
        );

        let recovery = RecoveryRepository::open(directory.path()).unwrap();
        if transaction::pending(&recovery).unwrap().is_some() {
            transaction::recover(&recovery).unwrap();
        }
        assert!(
            transaction::pending(&recovery).unwrap().is_none(),
            "{failpoint:?}"
        );
        git(directory.path(), &["fsck", "--full", "--strict"]);
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        let operation = store.read_operation(store.head().unwrap()).unwrap();
        store.read_view(operation.after).unwrap();
        let current: View = store.read_view(store.current_view().unwrap()).unwrap();
        assert!(current.index.is_some(), "{failpoint:?}");
    }
}

#[test]
fn rollback_after_partial_removal_restores_the_pre_operation_view() {
    let directory = init_repo();
    fs::create_dir_all(directory.path().join("tree/sub")).unwrap();
    fs::write(directory.path().join("tree/a.txt"), b"a\n").unwrap();
    fs::write(directory.path().join("tree/sub/b.txt"), b"b\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "initial"]);
    let before = snapshot_worktree(directory.path());
    let before_index = git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();

    let error = rm::apply_with_hook(
        &repo,
        directory.path(),
        &options(&["tree"], true, false, false),
        |seen| {
            if seen == Failpoint::AfterAction(1) {
                Err(git2_core::Error::Io(std::io::Error::other(
                    "injected failure",
                )))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("injected failure"));

    let recovery = RecoveryRepository::open(directory.path()).unwrap();
    transaction::rollback(&recovery).unwrap();
    assert!(transaction::pending(&recovery).unwrap().is_none());
    assert_eq!(snapshot_worktree(directory.path()), before);
    assert_eq!(
        git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]),
        before_index
    );
    assert_eq!(
        RecoveryStore::open(repo.git_dir()).unwrap().head().unwrap(),
        adoption.operation_id
    );
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn unadopted_and_gitlink_states_are_refused() {
    let directory = init_repo();
    fs::write(directory.path().join("tracked"), b"tracked\n").unwrap();
    git(directory.path(), &["add", "tracked"]);
    git(directory.path(), &["commit", "-q", "-m", "base"]);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let error = rm::apply(
        &repo,
        directory.path(),
        &options(&["tracked"], false, false, false),
    )
    .unwrap_err();
    assert!(error.to_string().contains("run `git2 adopt`"), "{error}");
    assert_eq!(
        fs::read(directory.path().join("tracked")).unwrap(),
        b"tracked\n"
    );

    // Gitlink (`160000`) entries are opaque and cannot be removed from the worktree.
    let head = git(directory.path(), &["rev-parse", "HEAD"]);
    git(
        directory.path(),
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},sub", head.trim()),
        ],
    );
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before = git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]);
    let error = rm::apply(
        &repo,
        directory.path(),
        &options(&["sub"], false, false, false),
    )
    .unwrap_err();
    assert!(error.to_string().contains("submodule"), "{error}");
    assert_eq!(
        git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]),
        before
    );
    let outcome = rm::apply(
        &repo,
        directory.path(),
        &options(&["sub"], false, false, true),
    )
    .unwrap();
    assert_eq!(outcome.entries.len(), 1);
    assert!(!git_stdout_bytes(directory.path(), &["ls-files", "-z"]).contains(&b's'));
    undo::apply(&repo).unwrap();
    assert_eq!(
        git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]),
        before
    );
}

#[test]
fn sparse_skip_worktree_paths_are_refused() {
    // Sparse skip-worktree entries require --sparse, which git2 refuses instead of exposing.
    let sparse = init_repo();
    fs::create_dir(sparse.path().join("kept")).unwrap();
    fs::create_dir(sparse.path().join("pruned")).unwrap();
    fs::write(sparse.path().join("kept/file.txt"), b"kept\n").unwrap();
    fs::write(sparse.path().join("pruned/file.txt"), b"pruned\n").unwrap();
    git(sparse.path(), &["add", "."]);
    git(sparse.path(), &["commit", "-q", "-m", "sparse"]);
    git(
        sparse.path(),
        &[
            "sparse-checkout",
            "set",
            "--cone",
            "--no-sparse-index",
            "kept",
        ],
    );
    let repo = LocalRepository::discover(sparse.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before = git_stdout_bytes(sparse.path(), &["ls-files", "--stage", "-z"]);
    let error = rm::apply(
        &repo,
        sparse.path(),
        &options(&["pruned/file.txt"], false, false, false),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("sparse") || error.to_string().contains("skip-worktree"),
        "{error}"
    );
    assert_eq!(
        git_stdout_bytes(sparse.path(), &["ls-files", "--stage", "-z"]),
        before
    );
    assert!(!sparse.path().join("pruned/file.txt").exists());
}

#[test]
fn unmerged_index_is_refused_before_mutation() {
    let conflicted = init_repo();
    fs::write(conflicted.path().join("a"), b"base\n").unwrap();
    git(conflicted.path(), &["add", "a"]);
    git(conflicted.path(), &["commit", "-q", "-m", "base"]);
    git(conflicted.path(), &["branch", "side"]);
    fs::write(conflicted.path().join("a"), b"main\n").unwrap();
    git(conflicted.path(), &["commit", "-qam", "main"]);
    git(conflicted.path(), &["checkout", "-q", "side"]);
    fs::write(conflicted.path().join("a"), b"side\n").unwrap();
    git(conflicted.path(), &["commit", "-qam", "side"]);
    git(conflicted.path(), &["checkout", "-q", "main"]);
    let repo = LocalRepository::discover(conflicted.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let merge = git_cmd(
        conflicted.path(),
        &[OsStr::new("merge"), OsStr::new("side")],
    );
    assert!(!merge.status.success());
    let before = fs::read(conflicted.path().join(".git/index")).unwrap();
    let error = rm::apply(
        &repo,
        conflicted.path(),
        &options(&["a"], false, false, false),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("unmerged") || message.contains("conflict"),
        "{message}"
    );
    assert_eq!(
        fs::read(conflicted.path().join(".git/index")).unwrap(),
        before
    );
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
}

#[test]
fn empty_directories_are_removed_only_after_present_files_are_removed() {
    let directory = init_repo();
    fs::create_dir_all(directory.path().join("dir/sub")).unwrap();
    fs::write(directory.path().join("dir/sub/file.txt"), b"file\n").unwrap();
    fs::write(directory.path().join("dir/.gitkeep"), b"\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "dirs"]);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    rm::apply(
        &repo,
        directory.path(),
        &options(&["dir"], true, false, false),
    )
    .unwrap();
    assert!(!directory.path().join("dir").exists());

    // A tracked path already missing from the worktree is fine, but its remaining
    // directories must not be removed just because the path is listed.
    fs::create_dir_all(directory.path().join("gone")).unwrap();
    fs::write(directory.path().join("gone/file.txt"), b"gone\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "gone"]);
    repo.import_external_changes().unwrap();
    fs::remove_file(directory.path().join("gone/file.txt")).unwrap();
    rm::apply(
        &repo,
        directory.path(),
        &options(&["gone/file.txt"], false, false, false),
    )
    .unwrap();
    assert!(
        directory.path().join("gone").is_dir(),
        "Git leaves an existing directory when the file was already missing"
    );
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn empty_dir_helper_tracks_only_fully_removed_children() {
    // The planner only removes a directory when every child disappears; an ignored or
    // unrelated file keeps it, matching Git's rmdir-after-unlink behaviour.
    let directory = init_repo();
    fs::create_dir_all(directory.path().join("dir")).unwrap();
    fs::write(directory.path().join("dir/a.txt"), b"a\n").unwrap();
    fs::write(directory.path().join("dir/keep.ignored"), b"keep\n").unwrap();
    fs::write(directory.path().join(".gitignore"), b"*.ignored\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "dirs"]);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    rm::apply(
        &repo,
        directory.path(),
        &options(&["dir/a.txt"], false, false, false),
    )
    .unwrap();
    assert_eq!(
        fs::read(directory.path().join("dir/keep.ignored")).unwrap(),
        b"keep\n"
    );
    assert!(directory.path().join("dir").is_dir());
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn ambiguous_pathspec_order_and_duplicate_flags_are_stable() {
    // An exclude-only pathspec implicitly selects "." and therefore needs -r. Duplicate
    // arguments must still resolve to one entry.
    let directory = init_repo();
    fs::write(directory.path().join("a.txt"), b"a\n").unwrap();
    fs::write(directory.path().join("b.txt"), b"b\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "-q", "-m", "files"]);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let error = rm::plan(
        &repo,
        directory.path(),
        &options(&[":!a.txt"], false, false, false),
    )
    .unwrap_err();
    assert_eq!(
        rm_message(&error),
        "fatal: not removing '.' recursively without -r"
    );

    let plan = rm::plan(
        &repo,
        directory.path(),
        &options(&[":!a.txt"], true, false, false),
    )
    .unwrap();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].path.as_slice(), b"b.txt");

    let plan = rm::plan(
        &repo,
        directory.path(),
        &options(&["a.txt", "a.txt"], false, false, false),
    )
    .unwrap();
    assert_eq!(plan.entries.len(), 1);
    assert_eq!(plan.entries[0].path.as_slice(), b"a.txt");
}

#[test]
fn constants_and_formatting_are_byte_safe() {
    assert_eq!(rm::format_rm_line(b"plain"), b"rm 'plain'\n");
    assert_eq!(
        rm::format_rm_line(b"bad\nname_\xff"),
        b"rm 'bad\nname_\xff'\n"
    );
}

fn symlinked_index_fixture() -> tempfile::TempDir {
    let directory = init_repo();
    fs::create_dir(directory.path().join("linkdir")).unwrap();
    fs::write(directory.path().join("linkdir/a.txt"), b"tracked\n").unwrap();
    git(directory.path(), &["add", "linkdir/a.txt"]);
    git(directory.path(), &["commit", "-q", "-m", "symlinked index"]);
    directory
}

#[test]
fn cached_removal_below_a_symlinked_directory_is_index_only() {
    let left = symlinked_index_fixture();
    let right = symlinked_index_fixture();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::remove_dir_all(directory.join("linkdir")).unwrap();
        fs::create_dir(directory.join("realdir")).unwrap();
        fs::write(directory.join("realdir/a.txt"), b"real bytes\n").unwrap();
        symlink("realdir", directory.join("linkdir")).unwrap();
    }
    let before_index = git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]);
    let before_target = fs::read(left.path().join("realdir/a.txt")).unwrap();

    let outcome = rm::apply(
        &repo,
        left.path(),
        &options(&["linkdir/a.txt"], false, false, true),
    )
    .unwrap();
    git(right.path(), &["rm", "--cached", "--", "linkdir/a.txt"]);

    assert_eq!(lines(&outcome.entries), b"rm 'linkdir/a.txt'\n");
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );
    assert_eq!(
        git_stdout_bytes(left.path(), &["status", "--porcelain=v1", "-z"]),
        git_stdout_bytes(right.path(), &["status", "--porcelain=v1", "-z"])
    );
    assert_eq!(
        fs::read(left.path().join("realdir/a.txt")).unwrap(),
        before_target
    );
    assert!(
        fs::symlink_metadata(left.path().join("linkdir"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    undo::apply(&repo).unwrap();
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        before_index
    );
    git(left.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn plain_removal_never_deletes_through_a_symlink() {
    let directory = symlinked_index_fixture();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::remove_dir_all(directory.path().join("linkdir")).unwrap();
    fs::create_dir(directory.path().join("realdir")).unwrap();
    fs::write(directory.path().join("realdir/a.txt"), b"real bytes\n").unwrap();
    symlink("realdir", directory.path().join("linkdir")).unwrap();
    let before_index = git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]);
    let before_snapshot = snapshot_worktree(directory.path());

    let error = rm::apply(
        &repo,
        directory.path(),
        &options(&["linkdir/a.txt"], false, false, false),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("beyond a symbolic link"),
        "unexpected error: {error}"
    );
    assert_eq!(snapshot_worktree(directory.path()), before_snapshot);
    assert_eq!(
        git_stdout_bytes(directory.path(), &["ls-files", "--stage", "-z"]),
        before_index
    );
    assert!(
        transaction::pending(&RecoveryRepository::open(directory.path()).unwrap())
            .unwrap()
            .is_none()
    );
}

#[test]
fn plain_removal_below_a_missing_symlink_target_matches_git_index_only() {
    let left = symlinked_index_fixture();
    let right = symlinked_index_fixture();
    let repo = LocalRepository::discover(left.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    for directory in [left.path(), right.path()] {
        fs::remove_dir_all(directory.join("linkdir")).unwrap();
        symlink("missing", directory.join("linkdir")).unwrap();
    }
    let before_index = git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]);

    rm::apply(
        &repo,
        left.path(),
        &options(&["linkdir/a.txt"], false, false, false),
    )
    .unwrap();
    git(right.path(), &["rm", "--", "linkdir/a.txt"]);

    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        git_stdout_bytes(right.path(), &["ls-files", "--stage", "-z"])
    );
    assert_eq!(
        git_stdout_bytes(left.path(), &["status", "--porcelain=v1", "-z"]),
        git_stdout_bytes(right.path(), &["status", "--porcelain=v1", "-z"])
    );
    assert!(
        fs::symlink_metadata(left.path().join("linkdir"))
            .unwrap()
            .file_type()
            .is_symlink()
    );

    undo::apply(&repo).unwrap();
    assert_eq!(
        git_stdout_bytes(left.path(), &["ls-files", "--stage", "-z"]),
        before_index
    );
    git(left.path(), &["fsck", "--full", "--strict"]);
}
