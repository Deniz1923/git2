use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::delegate::DelegateStatus;
use git2_core::patches::{self, AmAction, ApplyMode};
use git2_core::recovery::{OperationKind, RecoveryStore};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::undo;

fn git_environment(cmd: &mut Command) {
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Patch Test")
        .env("GIT_AUTHOR_EMAIL", "patch@example.invalid")
        .env("GIT_COMMITTER_NAME", "Patch Test")
        .env("GIT_COMMITTER_EMAIL", "patch@example.invalid");
}

fn git_raw(directory: &Path, arguments: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    git_environment(&mut cmd);
    cmd.args(arguments)
        .current_dir(directory)
        .output()
        .expect("git must be installed for patch tests")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = git_raw(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed in {}:\nstdout:\n{}\nstderr:\n{}",
        directory.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_os(directory: &Path, arguments: &[&OsStr]) -> Output {
    let mut cmd = Command::new("git");
    git_environment(&mut cmd);
    let output = cmd
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("git must be installed for patch tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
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
    git(&work, &["config", "user.name", "Patch Test"]);
    git(&work, &["config", "user.email", "patch@example.invalid"]);
    fs::write(work.join("tracked.txt"), b"one\ntwo\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    work
}

fn clone_twin(root: &Path, source: &Path, name: &str) -> PathBuf {
    let dest = root.join(name);
    let parent = dest.parent().unwrap();
    git(
        parent,
        &[
            "clone",
            "--quiet",
            source.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
    );
    git(&dest, &["config", "user.name", "Patch Test"]);
    git(&dest, &["config", "user.email", "patch@example.invalid"]);
    dest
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

fn head(work: &Path) -> String {
    stdout(work, &["rev-parse", "HEAD"])
}

fn snapshot(root: &Path) -> BTreeMap<Vec<u8>, (u8, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<Vec<u8>, (u8, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().as_bytes() == b".git" {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(base).unwrap();
            let mut key = Vec::new();
            for component in relative.components() {
                key.extend_from_slice(component.as_os_str().as_bytes());
                key.push(b'/');
            }
            key.pop();
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(key, (b'l', target.as_os_str().as_bytes().to_vec()));
            } else if metadata.is_dir() {
                walk(base, &path, out);
            } else {
                let kind = if metadata.permissions().mode() & 0o111 != 0 {
                    b'x'
                } else {
                    b'f'
                };
                out.insert(key, (kind, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn status(work: &Path) -> Vec<u8> {
    git(work, &["status", "--porcelain=v1", "-z"]).stdout
}

fn index(work: &Path) -> Vec<u8> {
    git(work, &["ls-files", "--stage", "-z"]).stdout
}

fn write_edit_patch(work: &Path, contents: &[u8]) -> Vec<u8> {
    fs::write(work.join("tracked.txt"), contents).unwrap();
    let patch = git(work, &["diff"]).stdout;
    git(work, &["checkout", "--quiet", "--", "tracked.txt"]);
    patch
}

fn write_series(work: &Path) -> Vec<u8> {
    git(work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("tracked.txt"), b"first\n").unwrap();
    git(work, &["commit", "--quiet", "-am", "first"]);
    fs::write(work.join("b.txt"), b"second\n").unwrap();
    git(work, &["add", "b.txt"]);
    git(work, &["commit", "--quiet", "-m", "second"]);
    git(work, &["checkout", "--quiet", "main"]);
    git(work, &["format-patch", "--stdout", "-2", "topic"]).stdout
}

#[test]
fn apply_clean_patch_matches_git_and_undo_restores_bytes() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply");
    let twin = clone_twin(root.path(), &work, "apply-twin");
    adopt(&work);
    let patch = write_edit_patch(&work, b"one\nTWO\n");
    let patch_file = root.path().join("change.patch");
    fs::write(&patch_file, &patch).unwrap();
    let before = snapshot(&work);
    let before_status = status(&work);
    let patch_arg = OsString::from(patch_file.as_os_str());

    let outcome = patches::apply(&repo(&work), &[OsString::from("--"), patch_arg.clone()]).unwrap();
    assert_eq!(outcome.status, DelegateStatus::Applied);
    assert!(outcome.operation_id.is_some());
    git(&twin, &["apply", patch_file.to_str().unwrap()]);

    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\nTWO\n");
    assert_eq!(fs::read(twin.join("tracked.txt")).unwrap(), b"one\nTWO\n");
    assert_eq!(status(&work), status(&twin));
    assert_eq!(index(&work), index(&twin));
    assert_eq!(git(&work, &["diff"]).stdout, git(&twin, &["diff"]).stdout);
    assert!(!has_pending(&work));

    undo::apply(&repo(&work)).unwrap();
    assert_eq!(snapshot(&work), before);
    assert_eq!(status(&work), before_status);
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn apply_check_writes_nothing_and_mutating_guard_refuses_it() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "check");
    adopt(&work);
    let patch = write_edit_patch(&work, b"one\nTWO\n");
    let patch_file = root.path().join("change.patch");
    fs::write(&patch_file, &patch).unwrap();
    let patch_arg = OsString::from(patch_file.as_os_str());
    let before = snapshot(&work);
    let before_index = fs::read(work.join(".git/index")).unwrap();
    let before_head = RecoveryStore::open(work.join(".git"))
        .unwrap()
        .head()
        .unwrap();

    assert_eq!(
        patches::apply_mode(&[OsString::from("--check"), patch_arg.clone()]).unwrap(),
        ApplyMode::Inspect
    );
    assert_eq!(
        patches::apply_passthrough(&work, &[OsString::from("--check"), patch_arg.clone()]).unwrap(),
        0
    );
    assert_eq!(
        patches::apply_passthrough(&work, &[OsString::from("--stat"), patch_arg.clone()]).unwrap(),
        0
    );
    assert_eq!(snapshot(&work), before);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    assert!(!has_pending(&work));
    assert_eq!(
        RecoveryStore::open(work.join(".git"))
            .unwrap()
            .head()
            .unwrap(),
        before_head
    );

    let err = patches::apply(&repo(&work), &[OsString::from("--check"), patch_arg]).unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    assert!(!has_pending(&work));
}

#[test]
fn refused_apply_modes_fail_before_mutation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "refused");
    adopt(&work);
    let patch = write_edit_patch(&work, b"one\nTWO\n");
    let patch_file = root.path().join("change.patch");
    fs::write(&patch_file, &patch).unwrap();
    let patch_arg = OsString::from(patch_file.as_os_str());
    let before = snapshot(&work);

    for flag in ["--reject", "--unidiff-zero"] {
        let err =
            patches::apply(&repo(&work), &[OsString::from(flag), patch_arg.clone()]).unwrap_err();
        assert!(err.to_string().contains("partial"), "{flag}: {err}");
        assert!(!has_pending(&work), "{flag} left pending state");
        assert_eq!(snapshot(&work), before, "{flag} mutated the worktree");
    }
    let err = patches::apply_passthrough(
        &work,
        &[
            OsString::from("--stat"),
            OsString::from("--reject"),
            patch_arg.clone(),
        ],
    )
    .unwrap_err();
    assert!(err.to_string().contains("partial"), "{err}");
    let err =
        patches::apply(&repo(&work), &[OsString::from("--unsafe-paths"), patch_arg]).unwrap_err();
    assert!(err.to_string().contains("outside the worktree"), "{err}");
    assert!(!has_pending(&work));
    assert_eq!(snapshot(&work), before);
}

#[test]
fn failing_apply_leaves_no_pending_record_and_no_changes() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "failure");
    adopt(&work);
    let patch = write_edit_patch(&work, b"one\nTWO\n");
    let patch_file = root.path().join("change.patch");
    fs::write(&patch_file, &patch).unwrap();
    // Change the file so the patch no longer applies; git apply is atomic by default.
    fs::write(work.join("tracked.txt"), b"different\n").unwrap();
    let before = snapshot(&work);
    let before_index = fs::read(work.join(".git/index")).unwrap();

    let err = patches::apply(
        &repo(&work),
        &[OsString::from("--"), OsString::from(patch_file.as_os_str())],
    )
    .unwrap_err();
    assert!(err.to_string().contains("apply"), "{err}");
    assert!(!has_pending(&work));
    assert_eq!(snapshot(&work), before);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    let store = RecoveryStore::open(work.join(".git")).unwrap();
    let head_operation = store.read_operation(store.head().unwrap()).unwrap();
    assert!(
        !matches!(&head_operation.kind, OperationKind::Git2(command) if command.starts_with(b"apply")),
        "failed apply was recorded as an operation"
    );
}

#[test]
fn apply_three_way_conflict_rolls_back_byte_for_byte() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "three-way");
    adopt(&work);
    let patch = write_edit_patch(&work, b"one\nTWO\n");
    let patch_file = root.path().join("change.patch");
    fs::write(&patch_file, &patch).unwrap();

    fs::write(work.join("tracked.txt"), b"one\nTHREE\n").unwrap();
    git(&work, &["add", "tracked.txt"]);
    let before = snapshot(&work);
    let before_index = fs::read(work.join(".git/index")).unwrap();

    let stopped = patches::apply(
        &repo(&work),
        &[
            OsString::from("--3way"),
            OsString::from("--"),
            OsString::from(patch_file.as_os_str()),
        ],
    )
    .unwrap();
    assert_eq!(stopped.status, DelegateStatus::Stopped);
    assert_eq!(stopped.conflicts, vec![bstr::BString::from("tracked.txt")]);
    assert!(has_pending(&work));

    let rolled = transaction::rollback(&recovery(&work)).unwrap();
    assert!(matches!(
        rolled,
        transaction::RecoveryOutcome::RolledBack { .. }
    ));
    assert_eq!(snapshot(&work), before);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn apply_handles_byte_unsafe_patch_and_target_paths() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "odd-paths");
    let odd_name = OsStr::from_bytes(b"- odd \xff\tname\n.txt");
    fs::write(work.join(odd_name), b"before\n").unwrap();
    git_os(&work, &[OsStr::new("add"), OsStr::new("--"), odd_name]);
    git_os(
        &work,
        &[
            OsStr::new("commit"),
            OsStr::new("--quiet"),
            OsStr::new("-m"),
            OsStr::new("add odd path"),
        ],
    );
    adopt(&work);

    fs::write(work.join(odd_name), b"after\n").unwrap();
    let patch = git(&work, &["diff"]).stdout;
    git_os(
        &work,
        &[
            OsStr::new("checkout"),
            OsStr::new("--quiet"),
            OsStr::new("--"),
            odd_name,
        ],
    );
    let patch_name = OsStr::from_bytes(b"patch \xff\tfile");
    let patch_file = root.path().join(patch_name);
    fs::write(&patch_file, &patch).unwrap();
    let before = snapshot(&work);

    let outcome = patches::apply(
        &repo(&work),
        &[OsString::from("--"), OsString::from(patch_file.as_os_str())],
    )
    .unwrap();
    assert_eq!(outcome.status, DelegateStatus::Applied);
    assert_eq!(fs::read(work.join(odd_name)).unwrap(), b"after\n");
    assert!(!has_pending(&work));

    undo::apply(&repo(&work)).unwrap();
    assert_eq!(snapshot(&work), before);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_two_patch_series_matches_git_am() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "series");
    let series = write_series(&work);
    let mbox = root.path().join("series.mbox");
    fs::write(&mbox, &series).unwrap();
    let twin = clone_twin(root.path(), &work, "series-twin");
    adopt(&work);
    let before = head(&work);

    let mbox_arg = OsString::from(mbox.as_os_str());
    let outcome = patches::am_start(
        &repo(&work),
        &[
            OsString::from("--committer-date-is-author-date"),
            mbox_arg.clone(),
        ],
    )
    .unwrap();
    assert_eq!(outcome.status, DelegateStatus::Applied);
    assert!(outcome.operation_id.is_some());
    git(
        &twin,
        &[
            "am",
            "--committer-date-is-author-date",
            mbox.to_str().unwrap(),
        ],
    );

    assert_eq!(head(&work), head(&twin));
    assert_eq!(
        git(&work, &["cat-file", "-p", "HEAD"]).stdout,
        git(&twin, &["cat-file", "-p", "HEAD"]).stdout
    );
    assert_eq!(
        git(&work, &["log", "--format=%H%n%s"]).stdout,
        git(&twin, &["log", "--format=%H%n%s"]).stdout
    );
    assert_eq!(fs::read(work.join("b.txt")).unwrap(), b"second\n");
    assert_eq!(status(&work), status(&twin));
    assert!(!has_pending(&work));

    let store = RecoveryStore::open(work.join(".git")).unwrap();
    let operation = store.read_operation(store.head().unwrap()).unwrap();
    assert!(matches!(
        &operation.kind,
        OperationKind::Git2(command) if command.starts_with(b"am ")
    ));

    undo::apply(&repo(&work)).unwrap();
    assert_eq!(head(&work), before);
    assert!(!work.join("b.txt").exists());
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\ntwo\n");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_conflict_skip_continues_with_second_patch() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "conflict");
    let series = write_series(&work);
    let mbox = root.path().join("conflict.mbox");
    fs::write(&mbox, &series).unwrap();
    fs::write(work.join("tracked.txt"), b"main change\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main change"]);
    let twin = clone_twin(root.path(), &work, "conflict-twin");
    adopt(&work);
    let before = snapshot(&work);
    let before_head = head(&work);

    let mbox_arg = OsString::from(mbox.as_os_str());
    let stopped = patches::am_start(
        &repo(&work),
        &[
            OsString::from("--committer-date-is-author-date"),
            mbox_arg.clone(),
        ],
    )
    .unwrap();
    assert_eq!(stopped.status, DelegateStatus::Stopped);
    assert!(has_pending(&work));
    assert!(work.join(".git/rebase-apply").exists());
    assert!(
        !git_raw(
            &twin,
            &[
                "am",
                "--committer-date-is-author-date",
                mbox.to_str().unwrap()
            ]
        )
        .status
        .success()
    );

    let skipped = patches::am_skip(&recovery(&work)).unwrap();
    assert_eq!(skipped.status, DelegateStatus::Applied);
    assert_eq!(skipped.before_view, stopped.before_view);
    assert_eq!(
        fs::read(work.join("tracked.txt")).unwrap(),
        b"main change\n"
    );
    assert_eq!(fs::read(work.join("b.txt")).unwrap(), b"second\n");
    assert_eq!(
        String::from_utf8(git(&work, &["log", "-1", "--format=%s"]).stdout).unwrap(),
        "second\n"
    );
    assert!(!has_pending(&work));

    git(&twin, &["am", "--skip"]);
    // Git forgets `--committer-date-is-author-date` on `--skip`, so commit IDs depend on the clock.
    let commit = ["log", "-1", "--format=%T %P %an %ae %at%n%B"];
    assert_eq!(git(&work, &commit).stdout, git(&twin, &commit).stdout);
    assert_eq!(status(&work), status(&twin));

    undo::apply(&repo(&work)).unwrap();
    assert_eq!(snapshot(&work), before);
    assert_eq!(head(&work), before_head);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_abort_restores_the_before_view_and_removes_rebase_state() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "abort");
    let series = write_series(&work);
    let mbox = root.path().join("abort.mbox");
    fs::write(&mbox, &series).unwrap();
    fs::write(work.join("tracked.txt"), b"main change\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main change"]);
    adopt(&work);
    let before = snapshot(&work);
    let before_head = head(&work);

    let stopped = patches::am_start(&repo(&work), &[OsString::from(mbox.as_os_str())]).unwrap();
    assert_eq!(stopped.status, DelegateStatus::Stopped);
    assert!(work.join(".git/rebase-apply").exists());

    let aborted = patches::am_abort(&recovery(&work)).unwrap();
    assert_eq!(aborted.status, DelegateStatus::Aborted);
    assert_eq!(aborted.before_view, stopped.before_view);
    assert_eq!(snapshot(&work), before);
    assert_eq!(head(&work), before_head);
    assert!(!has_pending(&work));
    assert!(!work.join(".git/rebase-apply").exists());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_interruption_before_finalize_rolls_back_to_the_before_view() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "interrupted");
    let series = write_series(&work);
    let mbox = root.path().join("interrupted.mbox");
    fs::write(&mbox, &series).unwrap();
    adopt(&work);
    let before = snapshot(&work);
    let before_head = head(&work);

    let err = patches::am_start_with_hook(
        &repo(&work),
        &[OsString::from(mbox.as_os_str())],
        |failpoint| {
            if failpoint == Failpoint::BeforeFinalize {
                Err(Error::Io(std::io::Error::other("injected stop")))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("injected stop"), "{err}");
    assert!(has_pending(&work));
    assert_ne!(head(&work), before_head);

    let rolled = transaction::rollback(&recovery(&work)).unwrap();
    assert!(matches!(
        rolled,
        transaction::RecoveryOutcome::RolledBack { .. }
    ));
    assert_eq!(snapshot(&work), before);
    assert_eq!(head(&work), before_head);
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn am_lifecycle_refusals_and_wrong_kind_are_explicit() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "am-refusals");
    adopt(&work);
    let before = snapshot(&work);

    assert_eq!(
        patches::am_action(&[OsString::from("--show-current-patch")]).unwrap(),
        AmAction::ShowCurrentPatch
    );
    assert_eq!(
        patches::am_action(&[OsString::from("--continue")]).unwrap(),
        AmAction::Continue
    );
    for args in [
        vec![OsString::from("--quit")],
        vec![OsString::from("-i")],
        vec![OsString::from("--interactive")],
        vec![OsString::from("-3i")],
        vec![OsString::from("--continue"), OsString::from("--skip")],
        vec![OsString::from("--continue"), OsString::from("mbox")],
    ] {
        let err = patches::am_action(&args).unwrap_err();
        assert!(
            err.to_string().contains("not supported")
                || err.to_string().contains("refused")
                || err.to_string().contains("only one")
                || err.to_string().contains("no other"),
            "{args:?}: {err}"
        );
    }
    assert_eq!(snapshot(&work), before);

    // Unadopted mutation refusal happens before any sidecar write.
    let plain = setup(root.path(), "am-unadopted");
    let err = patches::am_start(&repo(&plain), &[OsString::from("no-such.mbox")]).unwrap_err();
    assert!(err.to_string().contains("not adopted"), "{err}");
    assert!(!plain.join(".git/git2").exists());

    // No pending record: continue/skip/abort name the missing record.
    for action in ["continue", "skip", "abort"] {
        let err = match action {
            "continue" => patches::am_continue(&recovery(&work)).unwrap_err(),
            "skip" => patches::am_skip(&recovery(&work)).unwrap_err(),
            _ => patches::am_abort(&recovery(&work)).unwrap_err(),
        };
        assert!(err.to_string().contains("no pending"), "{action}: {err}");
    }
    assert!(!has_pending(&work));
}

#[test]
fn apply_in_caller_subdirectory_patches_the_subdirectory_file() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply-subdir");
    fs::create_dir(work.join("sub")).unwrap();
    fs::write(work.join("sub/target.txt"), b"same\n").unwrap();
    git(&work, &["add", "sub/target.txt"]);
    git(&work, &["commit", "--quiet", "-m", "sub target"]);
    adopt(&work);

    let patch = root.path().join("p.diff");
    fs::write(
        &patch,
        b"--- a/target.txt\n+++ b/target.txt\n@@ -1 +1 @@\n-same\n+patched\n",
    )
    .unwrap();
    let outcome = patches::apply_in(
        &work.join("sub"),
        &repo(&work),
        &[OsString::from(patch.as_os_str())],
    )
    .unwrap();
    assert_eq!(outcome.status, DelegateStatus::Applied);
    assert_eq!(fs::read(work.join("sub/target.txt")).unwrap(), b"patched\n");
    assert_eq!(fs::read(work.join("tracked.txt")).unwrap(), b"one\ntwo\n");
}

#[test]
fn apply_abbreviated_guard_flags_are_refused_before_mutation() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "apply-abbrev");
    adopt(&work);
    let before = snapshot(&work);

    let escaped = root.path().join("escaped.txt");
    let escape_patch = root.path().join("escape.diff");
    fs::write(
        &escape_patch,
        b"--- /dev/null\n+++ b/../escaped.txt\n@@ -0,0 +1 @@\n+escaped\n",
    )
    .unwrap();
    for flag in ["--unsafe-paths", "--unsafe-path"] {
        let error = patches::apply(
            &repo(&work),
            &[
                OsString::from(flag),
                OsString::from(escape_patch.as_os_str()),
            ],
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("outside the worktree"),
            "{flag}: {error}"
        );
        assert!(!escaped.exists(), "{flag} escaped the worktree");
        assert_eq!(snapshot(&work), before, "{flag} mutated the worktree");
    }

    let partial_patch = root.path().join("partial.diff");
    fs::write(
        &partial_patch,
        b"--- a/tracked.txt\n+++ b/tracked.txt\n@@ -1,2 +1,2 @@\n-one\n+ONE\n two\n\
--- a/missing.txt\n+++ b/missing.txt\n@@ -1 +1 @@\n-old\n+new\n",
    )
    .unwrap();
    for flag in ["--reject", "--rej"] {
        let error = patches::apply(
            &repo(&work),
            &[
                OsString::from(flag),
                OsString::from(partial_patch.as_os_str()),
            ],
        )
        .unwrap_err();
        assert!(error.to_string().contains("partial"), "{flag}: {error}");
        assert_eq!(
            snapshot(&work),
            before,
            "{flag} partially applied the patch"
        );
    }
}

#[test]
fn am_abort_keeps_untracked_file_created_during_conflict() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "am-abort-untracked");
    fs::write(work.join("tracked.txt"), b"main\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "main"]);
    adopt(&work);

    let mbox = root.path().join("conflict.mbox");
    fs::write(
        &mbox,
        b"From 0000000000000000000000000000000000000000 Mon Sep 17 00:00:00 2001\n\
From: Patch Author <patch@example.invalid>\n\
Date: Mon, 1 Jan 2024 00:00:00 +0000\n\
Subject: [PATCH] change\n\
\n\
---\n\
 tracked.txt | 2 +-\n\
 1 file changed, 1 insertion(+), 1 deletion(-)\n\
\n\
diff --git a/tracked.txt b/tracked.txt\n\
index df967b9..e019be0 100644\n\
--- a/tracked.txt\n\
+++ b/tracked.txt\n\
@@ -1 +1 @@\n\
-base\n\
+from patch\n",
    )
    .unwrap();

    let stopped = patches::am_start(&repo(&work), &[OsString::from(mbox.as_os_str())]).unwrap();
    assert_eq!(stopped.status, DelegateStatus::Stopped);
    assert!(has_pending(&work));

    fs::write(work.join("keep.txt"), b"keep me\n").unwrap();
    let aborted = patches::am_abort(&recovery(&work)).unwrap();
    assert_eq!(aborted.status, DelegateStatus::Aborted);
    assert!(
        work.join("keep.txt").exists(),
        "am --abort deleted the user's untracked file"
    );
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}
