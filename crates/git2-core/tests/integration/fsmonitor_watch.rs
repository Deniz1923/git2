use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::Command;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::Duration;

use bstr::{BStr, BString};
use git2_core::fsmonitor::{self, FsMonitorDelta, SOURCE_CORE_HOOK};
use git2_core::oplog::{self, OplogOptions};
use git2_core::recovery::{FileKind, Operation, OperationKind, RecoveryStore};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::statcache::StatCache;
use git2_core::status::StatusOptions;
use git2_core::transaction::RecoveryRepository;
use git2_core::watch::{
    InotifyDelta, InotifyTree, WatchOptions, run_watch_until, watch_status, watch_stop,
};
use git2_core::{commit, gc, sidecar, stage, verify};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "fsmonitor test")
        .env("GIT_AUTHOR_EMAIL", "fsmon@example.invalid")
        .env("GIT_COMMITTER_NAME", "fsmonitor test")
        .env("GIT_COMMITTER_EMAIL", "fsmon@example.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn init_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    git(dir.path(), &["init", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "fsmonitor test"]);
    git(
        dir.path(),
        &["config", "user.email", "fsmon@example.invalid"],
    );
    fs::write(dir.path().join("tracked.txt"), b"initial\n").unwrap();
    git(dir.path(), &["add", "tracked.txt"]);
    git(dir.path(), &["commit", "-m", "initial"]);
    dir
}

#[test]
fn statcache_v2_round_trips_and_v1_triggers_silent_rebuild() {
    let repo_dir = init_repo();
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();

    // Write a legacy v1 statcache manually and verify RecoveryStore rebuilds cleanly on checkpoint.
    let cache_path = repo_dir.path().join(".git/git2/statcache");
    let mut v1 = Vec::new();
    v1.extend_from_slice(b"git2-statcache\0\x01");
    v1.extend_from_slice(&1_700_000_000_i64.to_le_bytes());
    v1.extend_from_slice(&0_u64.to_le_bytes());
    v1.extend_from_slice(&0_u64.to_le_bytes());
    let digest: [u8; 32] = Sha256::digest(&v1).into();
    v1.extend_from_slice(&digest);
    fs::write(&cache_path, &v1).unwrap();
    fs::set_permissions(&cache_path, fs::Permissions::from_mode(0o600)).unwrap();

    // v1 cache must be rejected by StatCache::decode without failing subsequent checkpoint.
    assert!(StatCache::decode(&v1).is_err());

    fs::write(repo_dir.path().join("tracked.txt"), b"updated\n").unwrap();
    let outcome = repo.checkpoint().unwrap();
    assert_ne!(outcome.view_id, adopted.view_id);

    // Rewritten cache is now valid v2.
    let raw = fs::read(&cache_path).unwrap();
    let decoded = StatCache::decode(&raw).expect("statcache rebuilt to v2");
    assert!(decoded.written_at_sec() > 0);

    let _ = RecoveryStore::open(repo.git_dir()).unwrap();
}

#[test]
fn repo_local_core_fsmonitor_hook_is_ignored_without_execution() {
    let repo_dir = init_repo();
    let marker = repo_dir.path().join("hook-ran.marker");
    let hook_script = repo_dir.path().join("evil-fsmonitor.sh");
    fs::write(
        &hook_script,
        format!(
            "#!/bin/sh\ntouch '{}'\nprintf 'tok\\0tracked.txt\\0'\n",
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook_script, fs::Permissions::from_mode(0o755)).unwrap();

    // Repo-local .git/config hook MUST NOT execute under any circumstances.
    git(
        repo_dir.path(),
        &[
            "config",
            "--local",
            "core.fsmonitor",
            hook_script.to_str().unwrap(),
        ],
    );
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    let delta = fsmonitor::query_fsmonitor(&repo, None);
    assert_eq!(
        delta,
        FsMonitorDelta::FullScan {
            source: None,
            new_token: None,
        }
    );
    assert!(
        !marker.exists(),
        "untrusted repo-local core.fsmonitor executed"
    );
}

#[test]
fn trusted_core_fsmonitor_hook_handles_trivial_and_non_utf8_paths() {
    if let Some(cfg_path) = std::env::var_os("GIT2_TEST_GLOBAL_FSMON_CFG") {
        let repo_dir = init_repo();
        let hook_script = repo_dir.path().join("trusted-fsmon.sh");
        fs::write(
            &hook_script,
            b"#!/bin/sh\nif [ -z \"$2\" ]; then\n  printf 't1\\0/\\0'\nelse\n  printf 't2\\0alpha\\377.bin\\0'\nfi\n",
        )
        .unwrap();
        fs::set_permissions(&hook_script, fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            &cfg_path,
            format!("[core]\n\tfsmonitor = {}\n", hook_script.display()),
        )
        .unwrap();

        let repo = LocalRepository::discover(repo_dir.path()).unwrap();
        let first = fsmonitor::query_fsmonitor(&repo, None);
        assert_eq!(
            first,
            FsMonitorDelta::FullScan {
                source: Some(BString::from(SOURCE_CORE_HOOK)),
                new_token: Some(BString::from("t1")),
            }
        );

        let second = fsmonitor::query_fsmonitor(&repo, Some(BStr::new("t1")));
        assert_eq!(
            second,
            FsMonitorDelta::Changed {
                source: BString::from(SOURCE_CORE_HOOK),
                new_token: BString::from("t2"),
                changed_paths: vec![BString::from(b"alpha\xff.bin".as_slice())],
            }
        );
        return;
    }

    let cfg_dir = TempDir::new().unwrap();
    let cfg_path = cfg_dir.path().join("gitconfig");
    fs::write(&cfg_path, b"").unwrap();
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args([
            "--exact",
            "fsmonitor_watch::trusted_core_fsmonitor_hook_handles_trivial_and_non_utf8_paths",
            "--nocapture",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", &cfg_path)
        .env(
            "GIT2_TEST_GLOBAL_FSMON_CFG",
            cfg_path
                .as_os_str()
                .as_bytes()
                .iter()
                .map(|&b| b as char)
                .collect::<String>(),
        )
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "isolated child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}

struct MockWatchServer {
    batches: Arc<Mutex<Vec<Vec<Vec<u8>>>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockWatchServer {
    fn start(git_dir: &Path) -> Self {
        let sock_path = git_dir.join("git2/watch.sock");
        let _ = fs::remove_file(&sock_path);
        let listener = UnixListener::bind(&sock_path).unwrap();
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600)).unwrap();
        listener.set_nonblocking(true).unwrap();

        let batches: Arc<Mutex<Vec<Vec<Vec<u8>>>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let batches_bg = Arc::clone(&batches);
        let stop_bg = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut line = String::new();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let _ = reader.read_line(&mut line);
                        let trimmed = line.trim();
                        let guard = batches_bg.lock().unwrap();
                        let latest = guard.len();
                        let mut reply = Vec::new();
                        if let Some(tok) = trimmed.strip_prefix("QUERY v")
                            && let Ok(since) = tok.parse::<usize>()
                            && since <= latest
                        {
                            reply.extend_from_slice(format!("DELTA v{latest}\0").as_bytes());
                            for batch in &guard[since..] {
                                for p in batch {
                                    reply.extend_from_slice(p);
                                    reply.push(0);
                                }
                            }
                        } else {
                            reply.extend_from_slice(format!("FULL v{latest}\0").as_bytes());
                        }
                        let _ = stream.write_all(&reply);
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            batches,
            stop,
            handle: Some(handle),
        }
    }

    fn push_changed(&self, paths: &[&[u8]]) {
        self.batches
            .lock()
            .unwrap()
            .push(paths.iter().map(|p| p.to_vec()).collect());
    }
}

impl Drop for MockWatchServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn accelerated_capture_matches_full_scan_across_edits_deletes_chmod_symlinks() {
    let repo_dir = init_repo();
    fs::write(repo_dir.path().join("keep.txt"), b"keep\n").unwrap();
    fs::write(repo_dir.path().join("del.txt"), b"delete me\n").unwrap();
    git(repo_dir.path(), &["add", "keep.txt", "del.txt"]);
    git(repo_dir.path(), &["commit", "-m", "setup"]);

    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let server = MockWatchServer::start(repo.git_dir());

    // Sleep past 1s coarse timestamp window and warm v2 statcache token.
    std::thread::sleep(Duration::from_millis(1100));
    fs::write(repo_dir.path().join("tracked.txt"), b"warm1\n").unwrap();
    server.push_changed(&[b"tracked.txt"]);
    let warm = repo.checkpoint().unwrap();
    assert!(warm.changed);

    // Wait past 1s so warm1 entry is non-racy.
    std::thread::sleep(Duration::from_millis(1100));

    // Edit, delete, chmod +x, untracked add via accelerated path.
    fs::write(repo_dir.path().join("tracked.txt"), b"edited fast\n").unwrap();
    fs::remove_file(repo_dir.path().join("del.txt")).unwrap();
    fs::set_permissions(
        repo_dir.path().join("keep.txt"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(
        repo_dir.path().join("new_untracked.txt"),
        b"hello untracked\n",
    )
    .unwrap();
    server.push_changed(&[
        b"tracked.txt",
        b"del.txt",
        b"keep.txt",
        b"new_untracked.txt",
    ]);

    fsmonitor::reset_accelerated_capture_count();
    let accel_c1 = repo.checkpoint().unwrap();
    assert_eq!(fsmonitor::accelerated_capture_count(), 1);
    assert!(accel_c1.changed);

    // Force a 100% cold full scan (remove statcache + disable fsmonitor) and verify exact View ContentId parity.
    fs::remove_file(repo.git_dir().join("git2/statcache")).unwrap();
    git(repo_dir.path(), &["config", "git2.fsmonitor", "false"]);
    let cold_repo = LocalRepository::discover(repo_dir.path()).unwrap();
    let full_c1 = cold_repo.checkpoint().unwrap();
    assert_eq!(accel_c1.view_id, full_c1.view_id);
    assert!(!full_c1.changed);

    // Re-enable fsmonitor, re-warm, then test symlink addition triggers fallback with exact parity.
    git(repo_dir.path(), &["config", "--unset", "git2.fsmonitor"]);
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    let _ = repo.checkpoint().unwrap();

    symlink("tracked.txt", repo_dir.path().join("sym.lnk")).unwrap();
    server.push_changed(&[b"sym.lnk"]);
    fsmonitor::reset_accelerated_capture_count();
    let accel_c2 = repo.checkpoint().unwrap();
    assert_eq!(fsmonitor::accelerated_capture_count(), 0);
    let view = RecoveryStore::open(repo.git_dir())
        .unwrap()
        .read_view(accel_c2.view_id)
        .unwrap();
    assert!(
        view.files
            .iter()
            .any(|f| f.path == "sym.lnk" && f.kind == FileKind::Symlink)
    );
}

#[test]
fn gitignore_change_triggers_full_scan_fallback() {
    let repo_dir = init_repo();
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let server = MockWatchServer::start(repo.git_dir());

    std::thread::sleep(Duration::from_millis(1100));
    let _ = repo.checkpoint().unwrap();
    fs::write(repo_dir.path().join(".gitignore"), b"*.ignored\n").unwrap();
    fs::write(repo_dir.path().join("secret.ignored"), b"do not capture\n").unwrap();
    server.push_changed(&[b".gitignore", b"secret.ignored"]);

    fsmonitor::reset_accelerated_capture_count();
    let ckpt = repo.checkpoint().unwrap();
    assert_eq!(fsmonitor::accelerated_capture_count(), 0);

    let view = RecoveryStore::open(repo.git_dir())
        .unwrap()
        .read_view(ckpt.view_id)
        .unwrap();
    assert!(!view.files.iter().any(|f| f.path == "secret.ignored"));
    assert!(view.files.iter().any(|f| f.path == ".gitignore"));
}

#[test]
fn accelerated_capture_reads_only_changed_file_across_thousand_files() {
    let repo_dir = init_repo();
    for i in 0..1000_usize {
        fs::write(
            repo_dir.path().join(format!("file_{i:04}.txt")),
            format!("payload {i}\n"),
        )
        .unwrap();
    }
    git(repo_dir.path(), &["add", "."]);
    git(repo_dir.path(), &["commit", "-m", "thousand files"]);

    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let server = MockWatchServer::start(repo.git_dir());

    // Wait >1s so all 1000 files have mtime_sec < written_at_sec, then seed fsmonitor token "v0".
    std::thread::sleep(Duration::from_millis(1100));
    let seed = repo.checkpoint().unwrap();
    assert!(!seed.changed);

    fs::write(repo_dir.path().join("file_0500.txt"), b"edited 500\n").unwrap();
    server.push_changed(&[b"file_0500.txt"]);

    fsmonitor::reset_accelerated_capture_count();
    fsmonitor::reset_capture_read_count();
    let ckpt = repo.checkpoint().unwrap();
    assert!(ckpt.changed);
    assert_eq!(fsmonitor::accelerated_capture_count(), 1);
    assert!(
        fsmonitor::capture_read_count() <= 2,
        "expected only 1 file hashed/captured, read count was {}",
        fsmonitor::capture_read_count()
    );
}

#[test]
fn status_fast_path_matches_git_status_porcelain_z() {
    let repo_dir = init_repo();
    for i in 0..20 {
        fs::write(
            repo_dir.path().join(format!("item_{i}.txt")),
            format!("item {i}\n"),
        )
        .unwrap();
    }
    git(repo_dir.path(), &["add", "."]);
    git(repo_dir.path(), &["commit", "-m", "items"]);

    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let server = MockWatchServer::start(repo.git_dir());

    std::thread::sleep(Duration::from_millis(1100));
    // Trigger one warm checkpoint after 1s so index & statcache stats match and are non-racy.
    let warm = repo.checkpoint().unwrap();
    assert!(!warm.changed);

    // 1. Clean status check.
    let clean_git2 = repo
        .status_with_options(StatusOptions::default())
        .unwrap()
        .porcelain_v1(true);
    let clean_git = Command::new("git")
        .args(["status", "--porcelain=v1", "-z"])
        .current_dir(repo_dir.path())
        .output()
        .unwrap()
        .stdout;
    assert_eq!(clean_git2, clean_git);

    // 2. Modified, deleted, untracked, and staged file parity.
    fs::write(repo_dir.path().join("item_3.txt"), b"modified\n").unwrap();
    fs::remove_file(repo_dir.path().join("item_7.txt")).unwrap();
    fs::write(repo_dir.path().join("brand_new.txt"), b"new\n").unwrap();
    fs::write(repo_dir.path().join("staged.txt"), b"staged\n").unwrap();
    server.push_changed(&[
        b"item_3.txt",
        b"item_7.txt",
        b"brand_new.txt",
        b"staged.txt",
    ]);
    let _ = stage::apply(
        &repo,
        repo_dir.path(),
        false,
        &[std::ffi::OsString::from("staged.txt")],
    )
    .unwrap();
    fs::write(repo_dir.path().join("item_4.txt"), b"modified after add\n").unwrap();
    server.push_changed(&[b"item_4.txt"]);

    let dirty_git2 = repo
        .status_with_options(StatusOptions::default())
        .unwrap()
        .porcelain_v1(true);
    let dirty_git = Command::new("git")
        .args(["status", "--porcelain=v1", "-z"])
        .current_dir(repo_dir.path())
        .output()
        .unwrap()
        .stdout;
    assert_eq!(dirty_git2, dirty_git);
}

#[test]
fn operation_kind_watch_round_trips_and_try_lock_optional_nonblocking() {
    let repo_dir = init_repo();
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();

    // OperationKind::Watch codec tag 4 round-trips cleanly.
    let op = Operation {
        parent: Some(adopted.operation_id),
        before: adopted.view_id,
        after: adopted.view_id,
        kind: OperationKind::Watch,
        timestamp_seconds: 1_700_000_000,
        message: None,
    };
    let encoded = op.encode().unwrap();
    assert_eq!(Operation::decode(&encoded).unwrap(), op);

    // try_lock_optional returns Ok(None) while another RecoveryLock is held and Ok(Some) when free.
    let held_lock = store.try_lock().unwrap();
    assert!(store.try_lock_optional().unwrap().is_none());
    drop(held_lock);
    assert!(store.try_lock_optional().unwrap().is_some());
}

#[test]
fn inotify_tree_captures_events_subdirs_and_overflow_epoch_reset() {
    let repo_dir = init_repo();
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    let mut tree = InotifyTree::open(repo.workdir(), repo.git_dir()).unwrap();
    let tok0 = tree.current_token();
    assert!(tok0.starts_with("1:"));

    // Create, modify, rename, and nested subdirectory creation with child file.
    fs::write(repo_dir.path().join("created.txt"), b"one\n").unwrap();
    fs::rename(
        repo_dir.path().join("created.txt"),
        repo_dir.path().join("renamed.txt"),
    )
    .unwrap();
    fs::create_dir_all(repo_dir.path().join("sub/deep")).unwrap();
    fs::write(repo_dir.path().join("sub/deep/leaf.txt"), b"leaf\n").unwrap();

    // Drain briefly in a small bounded loop until all kernel events arrive.
    let mut observed = false;
    for _ in 0..20 {
        if tree.drain_events().unwrap() {
            observed = true;
        }
        if let InotifyDelta::Changed { paths, .. } = tree.query_since(Some(&tok0))
            && paths.iter().any(|p| p == "sub/deep/leaf.txt")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(observed);
    match tree.query_since(Some(&tok0)) {
        InotifyDelta::Changed { token, paths } => {
            assert!(paths.iter().any(|p| p == "created.txt"));
            assert!(paths.iter().any(|p| p == "renamed.txt"));
            assert!(paths.iter().any(|p| p == "sub/deep/leaf.txt"));
            assert!(!paths.iter().any(|p| p.starts_with(b".git/objects")));

            // Simulated IN_Q_OVERFLOW bumps epoch and forces FULL on stale tokens.
            tree.mark_overflow();
            assert_eq!(tree.epoch(), 2);
            assert!(matches!(
                tree.query_since(Some(&token)),
                InotifyDelta::Full { token: new_tok } if new_tok.starts_with("2:")
            ));
        }
        InotifyDelta::Full { .. } => panic!("expected Changed delta for valid ring window"),
    }
}

fn wait_for_watch_running(repo_dir: &Path) {
    for _ in 0..100 {
        if let Ok(st) = watch_status(repo_dir)
            && st.running
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("watch daemon did not become ready in time");
}

#[test]
fn watch_daemon_debounces_burst_and_allows_verify_gc_sidecar_while_live() {
    let repo_dir = init_repo();
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let dir_bg = repo_dir.path().to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        run_watch_until(
            &dir_bg,
            WatchOptions {
                debounce_ms: 100,
                max_checkpoints_per_min: 12,
                no_checkpoint: false,
            },
            &stop_bg,
        )
    });

    wait_for_watch_running(repo_dir.path());
    let sock_meta = fs::symlink_metadata(repo.git_dir().join("git2/watch.sock")).unwrap();
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);
    assert!(repo.git_dir().join("git2/watch.pid").is_file());

    // 10 rapid edits inside the debounce window coalesce into 1 git2:watch checkpoint.
    for i in 0..10 {
        fs::write(repo_dir.path().join("tracked.txt"), format!("burst {i}\n")).unwrap();
        std::thread::sleep(Duration::from_millis(5));
    }

    let mut checkpoints = 0;
    for _ in 0..100 {
        let st = watch_status(repo_dir.path()).unwrap();
        if st.checkpoints_recorded >= 1 {
            checkpoints = st.checkpoints_recorded;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(checkpoints, 1);

    // Filter oplog by `watch`.
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let entries = oplog::read(
        &store,
        &OplogOptions {
            kind: Some(oplog::kind_filter("watch")),
            ..OplogOptions::default()
        },
    )
    .unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].operation.kind, OperationKind::Watch);
    assert_eq!(entries[0].kind, "git2:watch");

    // verify, storage, gc, and sidecar export work cleanly while watch.sock + watch.pid are live.
    let rec_repo = RecoveryRepository::open(repo_dir.path()).unwrap();
    let v_report = verify::verify(&rec_repo).unwrap();
    assert!(
        v_report.is_ok(),
        "verify issues with active watcher: {:?}",
        v_report.issues
    );
    let _ = gc::apply(&store, gc::Options::default()).unwrap();
    let archive_path = repo_dir.path().join("../live-watch-sidecar.git2a");
    let _ = sidecar::export(&rec_repo, &archive_path).unwrap();
    let _ = fs::remove_file(&archive_path);

    // Stop cleanly and verify transient socket + pid files are unlinked.
    assert!(watch_stop(repo_dir.path()).unwrap());
    let summary = handle.join().unwrap().unwrap();
    assert_eq!(summary.checkpoints_recorded, 1);
    assert!(!repo.git_dir().join("git2/watch.sock").exists());
    assert!(!repo.git_dir().join("git2/watch.pid").exists());
}

#[test]
fn watch_daemon_recovers_stale_socket_and_enforces_rate_limit() {
    let repo_dir = init_repo();
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // Plant a dead/stale listener socket + pid file.
    let sock_path = repo.git_dir().join("git2/watch.sock");
    let pid_path = repo.git_dir().join("git2/watch.pid");
    let stale_listener = UnixListener::bind(&sock_path).unwrap();
    drop(stale_listener);
    fs::write(&pid_path, b"999999\n").unwrap();

    let dir_bg = repo_dir.path().to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        run_watch_until(
            &dir_bg,
            WatchOptions {
                debounce_ms: 25,
                max_checkpoints_per_min: 1,
                no_checkpoint: false,
            },
            &stop_bg,
        )
    });

    wait_for_watch_running(repo_dir.path());

    // First edit consumes the 1/min checkpoint budget.
    fs::write(repo_dir.path().join("tracked.txt"), b"first allowed\n").unwrap();
    for _ in 0..80 {
        if watch_status(repo_dir.path()).unwrap().checkpoints_recorded >= 1 {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(
        watch_status(repo_dir.path()).unwrap().checkpoints_recorded,
        1
    );

    // Second edit within the same minute must be rate-limited.
    fs::write(repo_dir.path().join("tracked.txt"), b"second throttled\n").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        watch_status(repo_dir.path()).unwrap().checkpoints_recorded,
        1
    );

    assert!(watch_stop(repo_dir.path()).unwrap());
    let _ = handle.join().unwrap().unwrap();
}

#[test]
fn watch_daemon_concurrent_with_fifty_interactive_ops_has_zero_contention() {
    let repo_dir = init_repo();
    let repo = LocalRepository::discover(repo_dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let dir_bg = repo_dir.path().to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        run_watch_until(
            &dir_bg,
            WatchOptions {
                debounce_ms: 20,
                max_checkpoints_per_min: 120,
                no_checkpoint: false,
            },
            &stop_bg,
        )
    });

    wait_for_watch_running(repo_dir.path());

    // Run 50 interactive mutating git2 operations sequentially while the daemon actively polls & queries.
    for i in 0..50 {
        let fname = format!("op_{}.txt", i % 5);
        fs::write(repo_dir.path().join(&fname), format!("iteration {i}\n")).unwrap();
        let fresh = LocalRepository::discover(repo_dir.path()).unwrap();
        stage::apply(
            &fresh,
            repo_dir.path(),
            false,
            &[std::ffi::OsString::from(&fname)],
        )
        .unwrap_or_else(|e| panic!("interactive stage iter {i} failed: {e}"));
        if i % 5 == 4 {
            commit::apply(&fresh, &format!("commit {i}"))
                .unwrap_or_else(|e| panic!("interactive commit iter {i} failed: {e}"));
        } else {
            fresh
                .checkpoint()
                .unwrap_or_else(|e| panic!("interactive checkpoint iter {i} failed: {e}"));
        }
    }

    assert!(watch_stop(repo_dir.path()).unwrap());
    let _ = handle.join().unwrap().unwrap();

    let rec_repo = RecoveryRepository::open(repo_dir.path()).unwrap();
    let report = verify::verify(&rec_repo).unwrap();
    assert!(
        report.is_ok(),
        "verify failed after stress: {:?}",
        report.issues
    );
    git(repo_dir.path(), &["fsck", "--full", "--strict"]);
}
