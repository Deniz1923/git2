use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::delegate::{self, DelegateCommand, DelegateStatus};
use git2_core::network::run_git_passthrough;
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::undo;

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Delegate Test")
        .env("GIT_AUTHOR_EMAIL", "delegate@example.invalid")
        .env("GIT_COMMITTER_NAME", "Delegate Test")
        .env("GIT_COMMITTER_EMAIL", "delegate@example.invalid")
        .output()
        .expect("git must be installed for delegated tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed in {}:\nstdout:\n{}\nstderr:\n{}",
        directory.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stdout(directory: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git(directory, arguments).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn setup(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Delegate Test"]);
    git(&work, &["config", "user.email", "delegate@example.invalid"]);
    fs::write(work.join("tracked.txt"), b"one\ntwo\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    work
}

fn repo(workdir: &Path) -> LocalRepository {
    LocalRepository::discover(workdir).unwrap()
}

fn recovery(workdir: &Path) -> RecoveryRepository {
    RecoveryRepository::open(workdir).unwrap()
}

fn adopt(work: &Path) {
    repo(work).adopt(AdoptOptions::default()).unwrap();
}

fn has_pending(work: &Path) -> bool {
    RecoveryStore::open(work.join(".git"))
        .unwrap()
        .has_pending()
        .unwrap()
}

fn apply_command(flag: Option<&str>) -> DelegateCommand {
    let mut args = vec![OsString::from("apply")];
    if let Some(flag) = flag {
        args.push(OsString::from(flag));
    }
    args.push(OsString::from("--"));
    args.push(OsString::from("change.patch"));
    DelegateCommand {
        kind: "apply".to_owned(),
        args,
        cwd: None,
        revisions_to_verify: Vec::new(),
        interactive: false,
        conflict_capable: true,
        quiet: true,
    }
}

fn write_patch(work: &Path) -> Vec<u8> {
    fs::write(work.join("tracked.txt"), b"one\nTWO\n").unwrap();
    let patch = git(work, &["diff"]).stdout;
    fs::write(work.join("change.patch"), &patch).unwrap();
    fs::write(work.join("tracked.txt"), b"one\ntwo\n").unwrap();
    patch
}

#[test]
fn passthrough_returns_child_exit_codes_without_capture() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "passthrough");

    let head = run_git_passthrough(
        &work,
        &[OsString::from("rev-parse"), OsString::from("HEAD")],
    )
    .unwrap();
    assert_eq!(head, 0);

    let missing_quiet = run_git_passthrough(
        &work,
        &[
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from("--quiet"),
            OsString::from("no-such-revision"),
        ],
    )
    .unwrap();
    assert_eq!(missing_quiet, 1);

    let missing = run_git_passthrough(
        &work,
        &[
            OsString::from("rev-parse"),
            OsString::from("--verify"),
            OsString::from("no-such-revision"),
        ],
    )
    .unwrap();
    assert_eq!(missing, 128);
}

#[test]
fn delegated_apply_records_one_undoable_operation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply-clean");
    adopt(&work);
    let patch = write_patch(&work);
    let before_status = git(&work, &["status", "--porcelain=v1", "-z"]).stdout;

    let outcome = delegate::run_delegated_command(&repo(&work), &apply_command(None)).unwrap();
    assert_eq!(outcome.status, DelegateStatus::Applied);
    assert!(outcome.operation_id.is_some());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\nTWO\n");
    assert_eq!(git(&work, &["diff"]).stdout, patch);
    assert!(!has_pending(&work));

    undo::apply(&repo(&work)).unwrap();
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\ntwo\n");
    assert!(!has_pending(&work));
    assert_eq!(
        git(&work, &["status", "--porcelain=v1", "-z"]).stdout,
        before_status
    );
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn delegated_apply_conflict_keeps_pending_and_rollback_restores_bytes() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply-conflict");
    adopt(&work);
    write_patch(&work);

    // `apply --3way` needs the index to describe the "ours" side; stage a conflicting edit.
    fs::write(work.join("tracked.txt"), b"one\nTHREE\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    let before_index = fs::read(work.join(".git/index")).unwrap();
    let before_status = git(&work, &["status", "--porcelain=v1", "-z"]).stdout;
    let handle = repo(&work);

    let stopped = delegate::run_delegated_command(&handle, &apply_command(Some("--3way"))).unwrap();
    assert_eq!(stopped.status, DelegateStatus::Stopped);
    assert_eq!(stopped.conflicts, vec![bstr::BString::from("tracked.txt")]);
    assert!(has_pending(&work));

    // A second command is refused before any write while the Stop state is live.
    let err = delegate::run_delegated_command(&handle, &apply_command(None)).unwrap_err();
    assert!(err.to_string().contains("already in progress"), "{err}");
    assert!(has_pending(&work));
    // Spelled with hex escapes so a source-wide conflict-marker grep stays clean.
    let ours_marker = b"\x3c\x3c\x3c\x3c\x3c\x3c\x3c ours";
    assert!(
        fs::read(work.join("tracked.txt"))
            .unwrap()
            .windows(ours_marker.len())
            .any(|window| window == ours_marker)
    );

    let rolled = transaction::rollback(&recovery(&work)).unwrap();
    assert!(matches!(
        rolled,
        transaction::RecoveryOutcome::RolledBack { .. }
    ));
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\nTHREE\n");
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    assert_eq!(
        git(&work, &["status", "--porcelain=v1", "-z"]).stdout,
        before_status
    );
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn delegated_apply_handles_byte_unsafe_patch_paths() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply-odd-path");
    adopt(&work);

    fs::write(work.join("tracked.txt"), b"one\nTWO\n").unwrap();
    let patch = git(&work, &["diff"]).stdout;
    fs::write(work.join("tracked.txt"), b"one\ntwo\n").unwrap();
    let name = OsStr::from_bytes(b"- odd \xff\tpatch");
    fs::write(work.join(name), &patch).unwrap();

    let command = DelegateCommand {
        kind: "apply".to_owned(),
        args: vec![
            OsString::from("apply"),
            OsString::from("--"),
            name.to_os_string(),
        ],
        cwd: None,
        revisions_to_verify: Vec::new(),
        interactive: false,
        conflict_capable: true,
        quiet: true,
    };
    let outcome = delegate::run_delegated_command(&repo(&work), &command).unwrap();
    assert_eq!(outcome.status, DelegateStatus::Applied);
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\nTWO\n");

    undo::apply(&repo(&work)).unwrap();
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\ntwo\n");
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn delegated_refuses_unadopted_repository_before_writing() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply-unadopted");

    let err = delegate::run_delegated_command(&repo(&work), &apply_command(None)).unwrap_err();
    assert!(err.to_string().contains("not adopted"), "{err}");
    assert!(!work.join(".git/git2").exists());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\ntwo\n");
}

#[test]
fn delegated_apply_failpoint_before_finalize_is_recoverable() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply-failpoint");
    adopt(&work);
    write_patch(&work);

    let err = delegate::run_delegated_command_with_hook(
        &repo(&work),
        &apply_command(None),
        |failpoint| {
            if failpoint == Failpoint::BeforeFinalize {
                Err(git2_core::Error::UnsupportedRepository(
                    "injected stop".to_owned(),
                ))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("injected stop"), "{err}");
    assert!(has_pending(&work));
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\nTWO\n");

    transaction::rollback(&recovery(&work)).unwrap();
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\ntwo\n");
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn skip_delegated_with_am_keeps_the_original_record_and_is_undoable() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "skip-am");

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("tracked.txt"), b"first\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "first"]);
    fs::write(work.join("b.txt"), b"second\n").unwrap();
    git(&work, &["add", "b.txt"]);
    git(&work, &["commit", "--quiet", "-m", "second"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("tracked.txt"), b"main change\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main change"]);
    let patches = git(&work, &["format-patch", "--stdout", "-2", "topic"]).stdout;
    fs::write(work.join("patches.mbox"), patches).unwrap();
    adopt(&work);

    let start = DelegateCommand {
        kind: "am".to_owned(),
        args: vec![
            OsString::from("am"),
            OsString::from("--"),
            OsString::from("patches.mbox"),
        ],
        cwd: None,
        revisions_to_verify: Vec::new(),
        interactive: false,
        conflict_capable: true,
        quiet: true,
    };
    let stopped = delegate::run_delegated_command(&repo(&work), &start).unwrap();
    assert_eq!(stopped.status, DelegateStatus::Stopped);
    assert!(has_pending(&work));
    assert_eq!(
        fs::read(work.join("tracked.txt")).unwrap(),
        b"main change\n"
    );
    assert!(!work.join("b.txt").exists());

    let skipped = delegate::skip_delegated(
        &recovery(&work),
        "am",
        &[OsString::from("am"), OsString::from("--skip")],
    )
    .unwrap();
    assert_eq!(skipped.status, DelegateStatus::Applied);
    assert_eq!(skipped.before_view, stopped.before_view);
    assert!(skipped.operation_id.is_some());
    assert!(!has_pending(&work));
    assert_eq!(fs::read(work.join("b.txt")).unwrap(), b"second\n");
    assert_eq!(stdout(&work, &["log", "-1", "--format=%s"]), "second");

    undo::apply(&repo(&work)).unwrap();
    assert!(!work.join("b.txt").exists());
    assert_eq!(
        fs::read(work.join("tracked.txt")).unwrap(),
        b"main change\n"
    );
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn rollback_restores_bounded_pseudo_state_and_removes_absent_files() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "pseudo-state");

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("tracked.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("tracked.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);
    adopt(&work);

    let orig_head = b"dddddddddddddddddddddddddddddddddddddddd\n".to_vec();
    let bisect_start = b"start\xff\n".to_vec();
    let bisect_terms = b"terms\xff\n".to_vec();
    let bisect_names = b"names\xff\n".to_vec();
    for (name, bytes) in [
        ("ORIG_HEAD", &orig_head),
        ("BISECT_START", &bisect_start),
        ("BISECT_TERMS", &bisect_terms),
        ("BISECT_NAMES", &bisect_names),
    ] {
        fs::write(work.join(".git").join(name), bytes).unwrap();
    }
    let before = fs::read(work.join("tracked.txt")).unwrap();

    let merge = DelegateCommand {
        kind: "merge".to_owned(),
        args: vec![
            OsString::from("merge"),
            OsString::from("--"),
            OsString::from("topic"),
        ],
        cwd: None,
        revisions_to_verify: vec!["topic".to_owned()],
        interactive: false,
        conflict_capable: true,
        quiet: true,
    };
    let stopped = delegate::run_delegated_command(&repo(&work), &merge).unwrap();
    assert_eq!(stopped.status, DelegateStatus::Stopped);
    assert_ne!(fs::read(work.join(".git/ORIG_HEAD")).unwrap(), orig_head);

    let aborted = delegate::abort_delegated(&recovery(&work), "merge").unwrap();
    assert_eq!(aborted.status, DelegateStatus::Aborted);
    assert_eq!(fs::read(work.join(".git/ORIG_HEAD")).unwrap(), orig_head);
    assert_eq!(
        fs::read(work.join(".git/BISECT_START")).unwrap(),
        bisect_start
    );
    assert_eq!(
        fs::read(work.join(".git/BISECT_TERMS")).unwrap(),
        bisect_terms
    );
    assert_eq!(
        fs::read(work.join(".git/BISECT_NAMES")).unwrap(),
        bisect_names
    );
    assert!(!work.join(".git/BISECT_EXPECTED_REV").exists());
    assert!(!work.join(".git/BISECT_RUN").exists());
    assert!(!work.join(".git/BISECT_LOG").exists());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), before);
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}
