use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::recovery::{ContentId, Operation, OperationKind, RecoveryStore};
use git2_core::repository::LocalRepository;

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "storage gc test")
        .env("GIT_AUTHOR_EMAIL", "gc@example.invalid")
        .env("GIT_COMMITTER_NAME", "storage gc test")
        .env("GIT_COMMITTER_EMAIL", "gc@example.invalid");
    for (key, value) in extra_env {
        command.env(key, value);
    }
    command.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "storage gc test")
        .env("GIT_AUTHOR_EMAIL", "gc@example.invalid")
        .env("GIT_COMMITTER_NAME", "storage gc test")
        .env("GIT_COMMITTER_EMAIL", "gc@example.invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(
        directory.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    directory
}

fn commit(path: &Path, message: &str) {
    let name = format!("{message}.txt");
    fs::write(path.join(&name), format!("{message} bytes\n")).unwrap();
    git(path, &["add", &name]);
    git(path, &["commit", "--quiet", "-m", message]);
}

fn history() -> tempfile::TempDir {
    let directory = repository();
    let path = directory.path();
    commit(path, "one");
    assert!(git2(path, &["adopt"], &[]).status.success());
    commit(path, "two");
    fs::write(path.join("native.txt"), b"native bytes\n").unwrap();
    assert!(git2(path, &["add", "--all"], &[]).status.success());
    assert!(
        git2(path, &["commit", "-m", "native"], &[])
            .status
            .success()
    );
    assert!(git2(path, &["checkpoint"], &[]).status.success());
    directory
}

fn sidecar_digest(path: &Path) -> ContentId {
    let root = path.join(".git/git2");
    let mut paths = vec![root.clone()];
    let mut files = Vec::new();
    while let Some(dir) = paths.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                paths.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut bytes = Vec::new();
    for path in files {
        bytes.extend_from_slice(
            path.strip_prefix(&root)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes(),
        );
        bytes.push(0);
        bytes.extend_from_slice(&fs::read(path).unwrap());
        bytes.push(0);
    }
    ContentId::for_bytes(&bytes)
}

fn porcelain(output: &Output) -> std::collections::BTreeMap<String, String> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    text.lines()
        .map(|line| {
            let (key, value) = line.split_once(' ').expect("stable key value line");
            (key.to_owned(), value.to_owned())
        })
        .collect()
}

#[test]
fn storage_porcelain_and_human_reports_are_consistent() {
    let directory = history();
    let values = porcelain(&git2(directory.path(), &["storage", "--porcelain"], &[]));
    for key in [
        "cas_count",
        "cas_bytes",
        "views_count",
        "views_bytes",
        "operations_count",
        "operations_bytes",
        "retained_objects_count",
        "retained_objects_bytes",
        "pending_count",
        "pending_bytes",
        "top_count",
        "top_bytes",
        "total_count",
        "total_bytes",
        "reachable_bytes",
        "unreachable_bytes",
    ] {
        assert!(values.contains_key(key), "missing {key}");
        values[key]
            .parse::<u64>()
            .unwrap_or_else(|error| panic!("{key}: {error}"));
    }
    let total: u64 = [
        "cas_count",
        "views_count",
        "operations_count",
        "pending_count",
        "top_count",
    ]
    .iter()
    .map(|key| values[*key].parse::<u64>().unwrap())
    .sum();
    assert_eq!(total, values["total_count"].parse::<u64>().unwrap());
    let reachable: u64 = values["reachable_bytes"].parse().unwrap();
    let unreachable: u64 = values["unreachable_bytes"].parse().unwrap();
    assert_eq!(
        reachable + unreachable,
        values["total_bytes"].parse::<u64>().unwrap()
    );

    let human = git2(directory.path(), &["storage"], &[]);
    let text = String::from_utf8(human.stdout).unwrap();
    for label in [
        "cas: ",
        "views: ",
        "operations: ",
        "retained objects: ",
        "pending: ",
        "top-level: ",
        "total: ",
        "reachable: ",
        "unreachable: ",
    ] {
        assert!(text.contains(label), "missing {label} in:\n{text}");
    }
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn gc_dry_run_touches_no_byte_and_previews_the_apply() {
    let directory = history();
    let path = directory.path();
    let before = sidecar_digest(path);
    let preview = git2(path, &["gc", "--dry-run", "--porcelain"], &[]);
    assert_eq!(before, sidecar_digest(path));
    let preview_values = porcelain(&preview);
    assert_eq!(preview_values["dry_run"], "true");
    let no_horizon = git2(path, &["gc", "--dry-run", "--keep-last", "2"], &[]);
    assert!(no_horizon.status.success());
    assert_eq!(before, sidecar_digest(path));
    let output = String::from_utf8(no_horizon.stdout).unwrap();
    assert!(output.contains("would be removed"), "{output}");
    assert!(output.contains("before: "), "{output}");
    assert!(output.contains("after: "), "{output}");

    let applied = git2(path, &["gc"], &[]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied_values = porcelain(&git2(path, &["gc", "--dry-run", "--porcelain"], &[]));
    assert_eq!(
        applied_values["operations_removed"],
        preview_values["operations_removed"]
    );
    assert_eq!(applied_values["cas_removed"], preview_values["cas_removed"]);
    assert_eq!(applied_values["dry_run"], "true");
    assert_eq!(
        applied_values["bytes_removed"],
        preview_values["bytes_removed"]
    );
}

#[test]
fn gc_output_totals_match_storage_and_horizon_is_printed() {
    let directory = history();
    let path = directory.path();
    let before = porcelain(&git2(path, &["storage", "--porcelain"], &[]));
    let preview = porcelain(&git2(
        path,
        &["gc", "--dry-run", "--keep-last", "1", "--porcelain"],
        &[],
    ));
    assert_eq!(preview["before_bytes"], before["total_bytes"]);
    assert_eq!(preview["before_files"], before["total_count"]);
    let removed: u64 = preview["bytes_removed"].parse().unwrap();
    assert!(removed > 0);
    assert_eq!(preview["horizon"].len(), 64);

    let applied = git2(path, &["gc", "--keep-last", "1", "--porcelain"], &[]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied_values = porcelain(&applied);
    assert_eq!(applied_values["dry_run"], "false");
    assert_eq!(applied_values["horizon"], preview["horizon"]);
    let after = porcelain(&git2(path, &["storage", "--porcelain"], &[]));
    assert_eq!(applied_values["after_bytes"], after["total_bytes"]);
    assert_eq!(applied_values["after_files"], after["total_count"]);

    let oplog = git2(path, &["oplog"], &[]);
    assert!(oplog.status.success());
    let oplog_text = String::from_utf8(oplog.stdout).unwrap();
    let records = oplog_text
        .lines()
        .filter(|line| !line.starts_with("  summary:"))
        .count();
    assert_eq!(records, 1, "{oplog_text}");
    git(path, &["fsck", "--full", "--strict"]);
}

#[test]
fn conflicting_and_invalid_horizon_flags_fail_before_writing() {
    let directory = history();
    let path = directory.path();
    // Core takes the advisory lock before validating options; prime the lock
    // file so the digests below isolate the records themselves.
    assert!(
        !git2(path, &["gc", "--keep-last", "0"], &[])
            .status
            .success()
    );
    let before = sidecar_digest(path);
    for args in [
        vec!["gc", "--keep-last", "2", "--keep-days", "3"],
        vec!["gc", "--keep-last", "0"],
        vec!["gc", "--dry-run", "--keep-last", "1", "--keep-days", "1"],
    ] {
        let output = git2(path, &args, &[]);
        assert!(!output.status.success(), "{args:?} unexpectedly succeeded");
        assert_eq!(before, sidecar_digest(path), "{args:?} changed the sidecar");
    }
}

#[test]
fn gc_refuses_a_pending_transaction_without_deleting() {
    let directory = history();
    let path = directory.path();
    fs::write(path.join("staged.txt"), b"staged\n").unwrap();
    let crashed = git2(
        path,
        &["add", "--all"],
        &[("GIT2_TEST_FAILPOINT", "io:after_prepare")],
    );
    assert!(!crashed.status.success());
    let before = sidecar_digest(path);
    let output = git2(path, &["gc", "--dry-run"], &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("pending"));
    let output = git2(path, &["gc"], &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("pending"));
    assert_eq!(before, sidecar_digest(path));
    assert!(git2(path, &["recover"], &[]).status.success());
    assert!(git2(path, &["gc"], &[]).status.success());
}

#[test]
fn gc_failpoint_crash_then_retry_leaves_a_consistent_store() {
    let directory = history();
    let path = directory.path();
    let output = git2(
        path,
        &["gc", "--keep-last", "2"],
        &[("GIT2_GC_FAILPOINT", "io:before_delete:0")],
    );
    assert!(
        !output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let retry = git2(path, &["gc", "--keep-last", "2"], &[]);
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    let values = porcelain(&git2(path, &["storage", "--porcelain"], &[]));
    assert_eq!(values["unreachable_bytes"], "0");
    let oplog = git2(path, &["oplog"], &[]);
    assert!(oplog.status.success());
    let oplog_text = String::from_utf8(oplog.stdout).unwrap();
    let records = oplog_text
        .lines()
        .filter(|line| !line.starts_with("  summary:"))
        .count();
    assert_eq!(records, 2, "{oplog_text}");
    assert!(git2(path, &["undo", "--dry-run"], &[]).status.success());
    git(path, &["fsck", "--full", "--strict"]);
}

#[test]
fn undo_refuses_to_cross_the_horizon_from_the_cli() {
    let directory = history();
    let path = directory.path();
    let repo = LocalRepository::discover(path).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let parent = store.head().unwrap();
    let view = store.current_view().unwrap();
    let stat_only = store
        .put_operation(&Operation {
            parent: Some(parent),
            before: view,
            after: view,
            kind: OperationKind::ExternalGit,
            timestamp_seconds: 1,
            message: None,
        })
        .unwrap();
    store.set_head(stat_only).unwrap();
    assert!(
        git2(path, &["gc", "--keep-last", "1"], &[])
            .status
            .success()
    );
    let output = git2(path, &["undo"], &[]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("horizon"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dry = git2(path, &["undo", "--dry-run"], &[]);
    assert!(!dry.status.success());
}

#[test]
fn storage_and_gc_run_without_git_on_path() {
    let directory = history();
    let path = directory.path();
    let odd = path.join(OsString::from_vec(b"odd \xff\t\n-name".to_vec()));
    fs::write(&odd, b"odd bytes\n").unwrap();
    assert!(
        git2(path, &["checkpoint"], &[("PATH", "")])
            .status
            .success()
    );
    let storage = git2(path, &["storage", "--porcelain"], &[("PATH", "")]);
    assert!(
        storage.status.success(),
        "{}",
        String::from_utf8_lossy(&storage.stderr)
    );
    let dry = git2(path, &["gc", "--dry-run", "--porcelain"], &[("PATH", "")]);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let applied = git2(path, &["gc"], &[("PATH", "")]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
}

#[test]
fn legacy_formats_are_refused_by_both_commands() {
    let directory = repository();
    let root = directory.path().join(".git/git2");
    fs::create_dir(&root).unwrap();
    for marker in [b"2\n".as_slice(), b"3\n"] {
        fs::write(root.join("format"), marker).unwrap();
        for command in ["storage", "gc"] {
            let output = git2(directory.path(), &[command], &[]);
            assert!(!output.status.success());
            assert_eq!(fs::read(root.join("format")).unwrap(), marker);
        }
    }
}

#[test]
fn storage_counts_pseudo_snapshots_and_gc_removes_orphans() {
    let directory = history();
    let path = directory.path();
    let started = git2(path, &["bisect", "start", "HEAD", "HEAD~1"], &[]);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );

    let porcelain = git2(path, &["storage", "--porcelain"], &[]);
    assert!(porcelain.status.success());
    let text = String::from_utf8(porcelain.stdout).unwrap();
    let pseudo_count = text
        .lines()
        .find_map(|line| line.strip_prefix("pseudo_count "))
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0);
    assert!(
        pseudo_count > 0,
        "storage did not count pseudo snapshots:\n{text}"
    );

    let root = path.join(".git/git2/pseudo");
    let source = fs::read_dir(&root)
        .unwrap()
        .find_map(|entry| {
            let entry = entry.ok()?;
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            fs::read_dir(entry.path())
                .ok()?
                .find_map(|file| file.ok().map(|f| f.path()))
        })
        .expect("no pseudo snapshot found");
    let bytes = fs::read(&source).unwrap();
    let orphan_dir = root.join("00");
    fs::create_dir_all(&orphan_dir).unwrap();
    fs::set_permissions(&orphan_dir, fs::Permissions::from_mode(0o700)).unwrap();
    let orphan = orphan_dir.join("0".repeat(62));
    fs::write(&orphan, bytes).unwrap();
    fs::set_permissions(&orphan, fs::Permissions::from_mode(0o600)).unwrap();

    let gc = git2(path, &["gc"], &[]);
    assert!(
        gc.status.success(),
        "{}",
        String::from_utf8_lossy(&gc.stderr)
    );
    assert!(!orphan.exists(), "gc kept an orphan pseudo snapshot");
    assert!(source.exists(), "gc removed a reachable pseudo snapshot");
}
