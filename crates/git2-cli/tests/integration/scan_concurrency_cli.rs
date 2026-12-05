use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("run git2")
}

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
        .expect("Git must be installed for CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet"]);
    fs::write(directory.path().join("file.txt"), b"original\n").unwrap();
    git(directory.path(), &["add", "file.txt"]);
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
            "initial",
        ],
    );
    directory
}

#[test]
fn checkpoint_output_is_stable_with_stat_cache_disabled() {
    let directory = repository();
    let adopt = git2(directory.path(), &["adopt"]);
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    assert!(directory.path().join(".git/git2/statcache").is_file());

    let first = git2(directory.path(), &["checkpoint"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let line = String::from_utf8(first.stdout.clone()).unwrap();
    assert!(line.starts_with("checkpointed 1 files ("), "{line}");
    let words: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(words[words.len() - 2], "view");
    assert_eq!(words[words.len() - 1].len(), 64);

    git(
        directory.path(),
        &["config", "--local", "git2.statCache", "false"],
    );
    let second = git2(directory.path(), &["checkpoint"]);
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(first.stdout, second.stdout);
}

#[test]
fn checkpoint_refuses_foreign_lock_without_appending_history() {
    let directory = repository();
    assert!(git2(directory.path(), &["adopt"]).status.success());
    let head_path = directory.path().join(".git/git2/HEAD");
    let head_before = fs::read(&head_path).unwrap();
    let lock = directory.path().join(".git/index.lock");
    fs::write(&lock, b"foreign").unwrap();

    let blocked = git2(directory.path(), &["checkpoint"]);
    assert!(!blocked.status.success());
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(stderr.contains("unknown Git lock"), "{stderr}");
    assert_eq!(fs::read(&lock).unwrap(), b"foreign");
    assert_eq!(fs::read(&head_path).unwrap(), head_before);
}

#[test]
fn add_refuses_foreign_lock_without_touching_the_index() {
    let directory = repository();
    assert!(git2(directory.path(), &["adopt"]).status.success());
    fs::write(directory.path().join("file.txt"), b"changed\n").unwrap();
    let index_path = directory.path().join(".git/index");
    let index_before = fs::read(&index_path).unwrap();
    fs::write(directory.path().join(".git/index.lock"), b"foreign").unwrap();

    let blocked = git2(directory.path(), &["add", "file.txt"]);
    assert!(!blocked.status.success());
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("unknown Git lock"),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert_eq!(fs::read(&index_path).unwrap(), index_before);
}

#[test]
fn checkpoint_during_concurrent_git_succeeds_or_retries_cleanly() {
    let directory = repository();
    assert!(git2(directory.path(), &["adopt"]).status.success());
    let stop = Arc::new(AtomicBool::new(false));
    let workdir = directory.path().to_path_buf();
    let writer_stop = Arc::clone(&stop);
    let writer = thread::spawn(move || {
        let mut counter = 0_u64;
        while !writer_stop.load(Ordering::Relaxed) {
            counter += 1;
            fs::write(
                workdir.join(format!("cli-race-{}.txt", counter % 4)),
                format!("cli race {counter}\n").into_bytes(),
            )
            .unwrap();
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
                    "cli concurrent",
                ],
            )
            .output();
            // Leave a short capture window; hammering Git's locks without pause made the
            // success count depend on scheduler timing under a fully parallel test run.
            thread::sleep(Duration::from_millis(10));
        }
    });

    let mut successes = 0_usize;
    // A fixed number of attempts keeps the stress overlap deterministic; a wall-clock deadline
    // turned process-start latency under load into a spurious "no checkpoint completed" failure.
    for _ in 0..32 {
        let output = git2(directory.path(), &["checkpoint"]);
        if output.status.success() {
            successes += 1;
            let line = String::from_utf8(output.stdout).unwrap();
            assert!(line.starts_with("checkpointed "), "{line}");
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("repository changed during capture")
                    || stderr.contains("unknown Git lock"),
                "unexpected checkpoint error: {stderr}"
            );
        }
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert!(successes > 0);
    git(directory.path(), &["fsck", "--full", "--strict"]);
}
