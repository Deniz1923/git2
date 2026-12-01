use std::ffi::{OsStr, OsString};
use std::fs::{self, File, FileTimes};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use git2_core::Error;
use git2_core::paths::{capture_read_count, reset_capture_read_count};
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::{stage, undo};

fn git_command(directory: &Path, arguments: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid");
    cmd
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = git_command(directory, arguments)
        .output()
        .expect("Git must be installed for scan-concurrency tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().expect("temporary repository");
    git(directory.path(), &["init", "--quiet"]);
    git(
        directory.path(),
        &[
            "-c",
            "user.name=git2 test",
            "-c",
            "user.email=git2@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "initial",
        ],
    );
    directory
}

fn populate(directory: &Path, files: usize) {
    for index in 0..files {
        let directory_name = format!("dir{:02}", index % 10);
        let path = directory
            .join(directory_name)
            .join(format!("file{index:03}.txt"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, format!("payload {index}\n").into_bytes()).unwrap();
    }
    git(directory, &["add", "-A"]);
    git(
        directory,
        &[
            "-c",
            "user.name=git2 test",
            "-c",
            "user.email=git2@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "populate",
        ],
    );
    backdate_mtimes(directory);
}

fn set_mtime(path: &Path, time: std::time::SystemTime) {
    let file = File::options().write(true).open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(time)).unwrap();
}

/// A cache written now must conservatively treat files created in the same whole second as
/// racily clean. Fixtures that want a warm cache backdate their files so they are strictly
/// older than the cache write time; their assertions about which reads happen stay unchanged.
fn backdate_file(path: &Path) {
    set_mtime(
        path,
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
    );
}

fn backdate_mtimes(directory: &Path) {
    let mut pending = vec![directory.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in fs::read_dir(&current).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.file_type().is_dir() {
                if path.file_name() != Some(OsStr::new(".git")) {
                    pending.push(path);
                }
            } else if metadata.file_type().is_file() {
                backdate_file(&path);
            }
        }
    }
}

#[test]
fn warm_cache_reads_no_file_contents() {
    let directory = repository();
    populate(directory.path(), 200);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    assert!(directory.path().join(".git/git2/statcache").is_file());

    reset_capture_read_count();
    let checkpoint = repo.checkpoint().unwrap();
    assert_eq!(
        capture_read_count(),
        0,
        "a warm cache must skip every file read"
    );
    assert_eq!(checkpoint.view_id, adopted.view_id);
    assert!(!checkpoint.changed);
}

#[test]
fn changed_size_or_mtime_rehashes_only_the_changed_file() {
    let directory = repository();
    populate(directory.path(), 12);
    let path = directory.path().join("dir00/file000.txt");
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    assert_eq!(repo.checkpoint().unwrap().view_id, adopted.view_id);

    fs::write(&path, b"payload 000 changed\n").unwrap();
    // The size change still forces a re-hash; backdating keeps the rebuilt cache warm for the
    // second assertion below instead of marking the freshly written file racily clean.
    backdate_file(&path);
    reset_capture_read_count();
    let changed = repo.checkpoint().unwrap();
    // `EnsureContent` hashes the file once and streams it into CAS once when its id is new.
    assert_eq!(
        capture_read_count(),
        2,
        "only the modified file is re-hashed"
    );
    assert_ne!(changed.view_id, adopted.view_id);

    reset_capture_read_count();
    let unchanged = repo.checkpoint().unwrap();
    assert_eq!(capture_read_count(), 0, "the rebuilt cache is warm again");
    assert_eq!(unchanged.view_id, changed.view_id);
}

#[test]
fn same_mtime_with_changed_content_is_rehashed() {
    let directory = repository();
    populate(directory.path(), 4);
    let path = directory.path().join("dir00/file000.txt");
    let original_mtime = fs::metadata(&path).unwrap().modified().unwrap();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(&path, b"payload 000 changed!!\n").unwrap();
    set_mtime(&path, original_mtime);
    reset_capture_read_count();
    let changed = repo.checkpoint().unwrap();
    assert_eq!(capture_read_count(), 2);
    assert_ne!(changed.view_id, adopted.view_id);
}

#[test]
fn corrupt_cache_is_ignored_and_rebuilt() {
    let directory = repository();
    populate(directory.path(), 9);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    let cache_path = directory.path().join(".git/git2/statcache");
    fs::write(&cache_path, b"not a stat cache\0\xff").unwrap();

    reset_capture_read_count();
    let rebuilt = repo.checkpoint().unwrap();
    assert!(
        capture_read_count() > 0,
        "a corrupt cache forces a full re-hash"
    );
    assert_eq!(
        rebuilt.view_id, adopted.view_id,
        "the view itself is unchanged"
    );

    reset_capture_read_count();
    repo.checkpoint().unwrap();
    assert_eq!(
        capture_read_count(),
        0,
        "a valid cache was written after rebuilding"
    );
}

#[test]
fn stat_cache_opt_out_disables_reading() {
    let directory = repository();
    populate(directory.path(), 9);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    git(
        directory.path(),
        &["config", "--local", "git2.statCache", "false"],
    );
    let repo = LocalRepository::discover(directory.path()).unwrap();

    for _ in 0..2 {
        reset_capture_read_count();
        let result = repo.checkpoint().unwrap();
        assert_eq!(capture_read_count(), 9);
        assert_eq!(result.view_id, adopted.view_id);
    }
}

#[test]
fn stat_cache_preserves_byte_unsafe_paths_symlinks_and_modes() {
    let directory = repository();
    let names: &[&[u8]] = &[
        b"space name.txt",
        b"tab\tname",
        b"newline\nname",
        b"-leading-dash",
        b"\xff\xfe-raw.bin",
    ];
    let mut expected: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for name in names {
        let path = directory.path().join(Path::new(OsStr::from_bytes(name)));
        let bytes = [b"captured ".as_slice(), *name, b"\n"].concat();
        fs::write(&path, &bytes).unwrap();
        expected.push((name.to_vec(), bytes));
    }
    let executable = directory
        .path()
        .join(Path::new(OsStr::from_bytes(names[0])));
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    symlink("target-does-not-exist", directory.path().join("link")).unwrap();
    git(directory.path(), &["add", "--all"]);
    git(
        directory.path(),
        &[
            "-c",
            "user.name=git2 test",
            "-c",
            "user.email=git2@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "byte unsafe",
        ],
    );
    backdate_mtimes(directory.path());

    let repo = LocalRepository::discover(directory.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    reset_capture_read_count();
    let checkpoint = repo.checkpoint().unwrap();
    assert_eq!(capture_read_count(), 0, "byte-unsafe paths are cached too");
    assert_eq!(checkpoint.view_id, adopted.view_id);

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let view = store.read_view(checkpoint.view_id).unwrap();
    for (path, bytes) in expected {
        let record = view
            .files
            .iter()
            .find(|file| file.path.as_slice() == path)
            .unwrap();
        assert_eq!(store.read_content(record.content).unwrap(), bytes);
        assert_eq!(
            record.kind,
            if path == names[0] {
                git2_core::recovery::FileKind::Executable
            } else {
                git2_core::recovery::FileKind::Regular
            }
        );
    }
    let link = view
        .files
        .iter()
        .find(|file| file.path.as_slice() == b"link")
        .unwrap();
    assert_eq!(link.kind, git2_core::recovery::FileKind::Symlink);
    assert_eq!(
        store.read_content(link.content).unwrap(),
        b"target-does-not-exist"
    );

    let changed = directory
        .path()
        .join(Path::new(OsStr::from_bytes(names[4])));
    fs::write(&changed, b"changed raw bytes\n").unwrap();
    reset_capture_read_count();
    let updated = repo.checkpoint().unwrap();
    assert_eq!(capture_read_count(), 2);
    assert_ne!(updated.view_id, checkpoint.view_id);
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn foreign_locks_refuse_capture_before_a_view_is_recorded() {
    for lock in [
        "index.lock",
        "HEAD.lock",
        "refs/heads/master.lock",
        "refs/heads/main.lock",
    ] {
        let directory = repository();
        let repo = LocalRepository::discover(directory.path()).unwrap();
        let adopted = repo.adopt(AdoptOptions::default()).unwrap();
        let lock_path = directory.path().join(".git").join(lock);
        fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
        fs::write(&lock_path, b"foreign").unwrap();

        let error = repo.checkpoint().unwrap_err();
        assert!(
            matches!(error, Error::UnsupportedRepository(_)),
            "lock {lock}: {error:?}"
        );
        assert!(
            error.to_string().contains("unknown Git lock"),
            "lock {lock}: {error}"
        );
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        assert_eq!(store.head().unwrap(), adopted.operation_id);
        fs::remove_file(&lock_path).unwrap();
    }
}

#[test]
fn foreign_lock_refuses_adoption_before_any_sidecar() {
    let directory = repository();
    fs::write(directory.path().join("tracked.txt"), b"tracked\n").unwrap();
    git(directory.path(), &["add", "tracked.txt"]);
    fs::write(directory.path().join(".git/index.lock"), b"foreign").unwrap();
    let repo = LocalRepository::discover(directory.path()).unwrap();
    let error = repo.adopt(AdoptOptions::default()).unwrap_err();
    assert!(error.to_string().contains("unknown Git lock"), "{error}");
    assert!(!directory.path().join(".git/git2").exists());
}

#[test]
fn mutation_rechecks_touched_worktree_before_applying() {
    let directory = repository();
    let path = directory.path().join("file.txt");
    fs::write(&path, b"original\n").unwrap();
    git(directory.path(), &["add", "file.txt"]);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(&path, b"staged content\n").unwrap();
    repo.checkpoint().unwrap();
    let head_before = RecoveryStore::open(repo.git_dir()).unwrap().head().unwrap();
    let error = stage::apply_with_hook(
        &repo,
        directory.path(),
        false,
        &[OsString::from("file.txt")],
        |seen| {
            if seen == Failpoint::AfterPrepare {
                fs::write(&path, b"raced content!!!\n").unwrap();
            }
            Ok(())
        },
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("repository changed during capture"),
        "{error}"
    );

    let recovery = RecoveryRepository::open(directory.path()).unwrap();
    assert!(
        transaction::pending(&recovery).unwrap().is_none(),
        "a refused pre-Applying recheck leaves no pending record"
    );
    assert_eq!(
        RecoveryStore::open(repo.git_dir()).unwrap().head().unwrap(),
        head_before,
        "a refused pre-Applying recheck appends no operation"
    );
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn failpoints_and_undo_keep_captured_bytes_round_trippable() {
    for failpoint in [
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
    ] {
        let directory = repository();
        let path = directory.path().join("file.txt");
        fs::write(&path, b"original\n").unwrap();
        git(directory.path(), &["add", "file.txt"]);
        let repo = LocalRepository::discover(directory.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        fs::write(&path, b"staged content\n").unwrap();
        repo.checkpoint().unwrap();
        let store_before = RecoveryStore::open(repo.git_dir()).unwrap();
        let head_before = store_before.head().unwrap();
        let before_view = store_before
            .read_view(store_before.current_view().unwrap())
            .unwrap();
        let index_before = before_view
            .index
            .map(|id| store_before.read_content(id).unwrap());

        let error = stage::apply_with_hook(
            &repo,
            directory.path(),
            false,
            &[OsString::from("file.txt")],
            |seen| {
                if seen == failpoint {
                    Err(Error::Io(std::io::Error::other("injected failure")))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected failure"));

        let recovery = RecoveryRepository::open(directory.path()).unwrap();
        if transaction::pending(&recovery).unwrap().is_some() {
            transaction::recover(&recovery).unwrap();
        }
        assert!(transaction::pending(&recovery).unwrap().is_none());
        git(directory.path(), &["fsck", "--full", "--strict"]);
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        let operation = store.read_operation(store.head().unwrap()).unwrap();
        store.read_view(operation.after).unwrap();

        if store.head().unwrap() != head_before {
            undo::apply(&repo).unwrap();
            // Undo restores the captured pre-add view byte-for-byte: worktree bytes stay as
            // they were at checkpoint time and the staged index returns to HEAD.
            assert_eq!(fs::read(&path).unwrap(), b"staged content\n");
            let after_view = store.read_view(store.current_view().unwrap()).unwrap();
            assert_eq!(
                after_view.index.map(|id| store.read_content(id).unwrap()),
                index_before,
                "undo must restore the exact captured index bytes"
            );
            git(directory.path(), &["fsck", "--full", "--strict"]);
        }
    }
}

#[test]
fn concurrent_ordinary_git_never_yields_a_torn_view() {
    let directory = repository();
    populate(directory.path(), 24);
    let repo = LocalRepository::discover(directory.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let workdir = directory.path().to_path_buf();
    let writer_stop = Arc::clone(&stop);
    let writer = thread::spawn(move || {
        let mut counter = 0_u64;
        while !writer_stop.load(Ordering::Relaxed) {
            counter += 1;
            let path = workdir.join(format!("raced-{:04}.txt", counter % 8));
            fs::write(&path, format!("race {counter}\n").into_bytes()).unwrap();
            let _ = git_command(&workdir, &["add", "-A"]).output();
            let _ = git_command(
                &workdir,
                &[
                    "-c",
                    "user.name=git2 test",
                    "-c",
                    "user.email=git2@example.invalid",
                    "commit",
                    "--quiet",
                    "-m",
                    "concurrent",
                ],
            )
            .output();
            thread::sleep(Duration::from_millis(25));
        }
    });

    let deadline = Instant::now() + Duration::from_secs(3);
    let hard_deadline = Instant::now() + Duration::from_secs(10);
    let mut successes = 0_usize;
    while Instant::now() < deadline || (successes == 0 && Instant::now() < hard_deadline) {
        match repo.checkpoint() {
            Ok(result) => {
                successes += 1;
                let view = store.read_view(result.view_id).unwrap();
                if let Some(index) = view.index {
                    // The CAS read verifies the digest; ordinary Git decodes the live index.
                    store.read_content(index).unwrap();
                }
                let ls_files = git_command(directory.path(), &["ls-files", "--stage", "-z"])
                    .output()
                    .unwrap();
                assert!(
                    ls_files.status.success(),
                    "the captured repository's index must decode"
                );
                let head_oid =
                    String::from_utf8(git(directory.path(), &["rev-parse", "HEAD"]).stdout)
                        .unwrap()
                        .trim()
                        .to_owned();
                assert_eq!(head_oid.len(), 40, "rev-parse must yield a full SHA-1");
                assert!(
                    git_command(directory.path(), &["cat-file", "-e", &head_oid])
                        .status()
                        .unwrap()
                        .success(),
                    "HEAD {head_oid} must name a real Git object"
                );
                let head_text = String::from_utf8_lossy(view.head.as_ref()).into_owned();
                let head = head_text.trim();
                if head.len() == 40 && head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    assert_eq!(head, head_oid, "detached HEAD must match Git");
                } else {
                    assert!(head.starts_with("ref: "), "unexpected HEAD bytes {head:?}");
                }
            }
            Err(error) => {
                let message = error.to_string();
                assert!(
                    message.contains("repository changed during capture")
                        || message.contains("foreign Git lock")
                        || message.contains("unknown Git lock"),
                    "unexpected error from checkpoint during concurrency: {message}"
                );
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert!(successes > 0, "at least one checkpoint must complete");
    git(directory.path(), &["fsck", "--full", "--strict"]);
}
