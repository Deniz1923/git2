use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use bstr::{BStr, BString};
use git2_core::fsmonitor::{self, FsMonitorDelta, SOURCE_CORE_HOOK};
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::statcache::StatCache;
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
    git(dir.path(), &["config", "user.email", "fsmon@example.invalid"]);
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
            b"#!/bin/sh\nif [ -z \"$2\" ]; then\n  printf 't1\\0/\\0'\nelse\n  printf 't2\\0alpha\\xff.bin\\0'\nfi\n",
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
            cfg_path.as_os_str().as_bytes().iter().map(|&b| b as char).collect::<String>(),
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
