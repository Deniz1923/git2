use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TOTAL_COMMITS: usize = 16;
const FIRST_BAD: usize = 10;

fn git2_os(directory: &Path, arguments: &[OsString], extra_env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Bisect CLI")
        .env("GIT_AUTHOR_EMAIL", "bisect-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "Bisect CLI")
        .env("GIT_COMMITTER_EMAIL", "bisect-cli@example.invalid");
    for &(key, value) in extra_env {
        command.env(key, value);
    }
    command.output().expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    git2_os(directory, &arguments, extra_env)
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Bisect CLI")
        .env("GIT_AUTHOR_EMAIL", "bisect-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "Bisect CLI")
        .env("GIT_COMMITTER_EMAIL", "bisect-cli@example.invalid")
        .output()
        .expect("git must be installed for delegated bisect CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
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
    // Background maintenance removes its lock file while a test copies the repository.
    git(&work, &["config", "maintenance.auto", "false"]);
    git(&work, &["config", "user.name", "Bisect CLI"]);
    git(
        &work,
        &["config", "user.email", "bisect-cli@example.invalid"],
    );
    for index in 1..=TOTAL_COMMITS {
        let state = if index < FIRST_BAD {
            format!("good {index}\n")
        } else {
            format!("bug {index}\n")
        };
        fs::write(work.join("state.txt"), state).unwrap();
        git(&work, &["add", "state.txt"]);
        git(&work, &["commit", "--quiet", "-m", &format!("c{index}")]);
    }
    work
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let destination = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).unwrap();
        }
    }
}

fn twin() -> (tempfile::TempDir, PathBuf, tempfile::TempDir) {
    let left = tempfile::tempdir().unwrap();
    let right = tempfile::tempdir().unwrap();
    let work = setup(left.path(), "work");
    copy_dir(&work, right.path());
    let adopt = git2(&work, &["adopt"], &[]);
    assert!(
        adopt.status.success(),
        "adopt: {}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    (left, work, right)
}

fn head(work: &Path) -> String {
    stdout(work, &["rev-parse", "HEAD"])
}

fn first_bad_commit(work: &Path) -> String {
    stdout(
        work,
        &["rev-parse", &format!("HEAD~{}", TOTAL_COMMITS - FIRST_BAD)],
    )
}

fn is_bad_checkout(work: &Path) -> bool {
    String::from_utf8(fs::read(work.join("state.txt")).unwrap())
        .unwrap()
        .contains("bug")
}

fn bisect_refs(work: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, output: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let entry = entry.unwrap();
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, output);
            } else {
                let relative = path.strip_prefix(root).unwrap().as_os_str().as_bytes();
                output.insert(relative.to_vec(), fs::read(&path).unwrap());
            }
        }
    }
    let mut output = BTreeMap::new();
    walk(
        &work.join(".git/refs/bisect"),
        &work.join(".git/refs/bisect"),
        &mut output,
    );
    output
}

fn pseudo_state(work: &Path) -> BTreeMap<&'static str, Option<Vec<u8>>> {
    const NAMES: [&str; 12] = [
        "BISECT_START",
        "BISECT_LOG",
        "BISECT_NAMES",
        "BISECT_TERMS",
        "BISECT_EXPECTED_REV",
        "BISECT_ANCESTORS_OK",
        "BISECT_HEAD",
        "BISECT_FIRST_PARENT",
        "BISECT_RUN",
        "BISECT_RESET_WHEN_FOUND",
        "ORIG_HEAD",
        "FETCH_HEAD",
    ];
    NAMES
        .into_iter()
        .map(|name| {
            let path = work.join(".git").join(name);
            (name, fs::read(path).ok())
        })
        .collect()
}

fn assert_same_state(work: &Path, oracle: &Path) {
    assert_eq!(head(work), head(oracle));
    assert_eq!(
        git(work, &["status", "--porcelain=v1", "-z"]).stdout,
        git(oracle, &["status", "--porcelain=v1", "-z"]).stdout
    );
    assert_eq!(bisect_refs(work), bisect_refs(oracle));
    assert_eq!(pseudo_state(work), pseudo_state(oracle));
}

fn assert_output_eq(actual: &Output, expected: &Output) {
    assert_eq!(
        actual.status.code(),
        expected.status.code(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
}

fn has_pending(work: &Path) -> bool {
    work.join(".git/git2/pending/delegated").exists()
        || work.join(".git/git2/pending/active").exists()
}

#[test]
fn manual_session_stdout_and_state_match_git() {
    let (_left, work, oracle) = twin();
    let expected = first_bad_commit(&work);

    let start = git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &[]);
    let oracle_start = git(oracle.path(), &["bisect", "start", "HEAD", "HEAD~15"]);
    assert_output_eq(&start, &oracle_start);
    assert_same_state(&work, oracle.path());

    let mut found = false;
    for _ in 0..8 {
        let term = if is_bad_checkout(&work) {
            "bad"
        } else {
            "good"
        };
        let actual = git2(&work, &["bisect", term], &[]);
        let oracle_mark = git(oracle.path(), &["bisect", term]);
        assert_output_eq(&actual, &oracle_mark);
        assert_same_state(&work, oracle.path());
        let log = String::from_utf8(git(oracle.path(), &["bisect", "log"]).stdout).unwrap();
        if log.contains("# first '") {
            found = true;
            break;
        }
    }
    assert!(found, "the session never reported a first bad commit");

    let log = git2(&work, &["bisect", "log"], &[]);
    let oracle_log = git(oracle.path(), &["bisect", "log"]);
    assert_output_eq(&log, &oracle_log);
    assert!(
        log.stdout
            .windows(expected.len())
            .any(|window| window == expected.as_bytes()),
        "log did not name the expected first bad commit {expected}"
    );

    let terms = git2(&work, &["bisect", "terms"], &[]);
    let oracle_terms = git(oracle.path(), &["bisect", "terms"]);
    assert_output_eq(&terms, &oracle_terms);

    let visualize = git2(&work, &["bisect", "visualize", "--oneline"], &[]);
    let oracle_visualize = git(oracle.path(), &["bisect", "visualize", "--oneline"]);
    assert_output_eq(&visualize, &oracle_visualize);

    let view = git2(&work, &["bisect", "view", "--oneline"], &[]);
    assert_output_eq(&view, &oracle_visualize);
}

#[test]
fn custom_terms_old_new_match_git() {
    let (_left, work, oracle) = twin();
    let start = git2(
        &work,
        &[
            "bisect",
            "start",
            "--term-old",
            "old",
            "--term-new",
            "new",
            "HEAD",
            "HEAD~15",
        ],
        &[],
    );
    let oracle_start = git(
        oracle.path(),
        &[
            "bisect",
            "start",
            "--term-old",
            "old",
            "--term-new",
            "new",
            "HEAD",
            "HEAD~15",
        ],
    );
    assert_output_eq(&start, &oracle_start);
    assert_same_state(&work, oracle.path());

    for term in ["old", "new", "old"] {
        let actual = git2(&work, &["bisect", term], &[]);
        let expected = git(oracle.path(), &["bisect", term]);
        assert_output_eq(&actual, &expected);
        assert_same_state(&work, oracle.path());
    }

    let terms = git2(&work, &["bisect", "terms"], &[]);
    let oracle_terms = git(oracle.path(), &["bisect", "terms"]);
    assert_output_eq(&terms, &oracle_terms);

    assert!(git2(&work, &["bisect", "reset"], &[]).status.success());
    git(oracle.path(), &["bisect", "reset"]);
}

#[test]
fn start_with_no_checkout_and_first_parent_matches_git() {
    let (_left, work, oracle) = twin();
    let arguments = [
        "bisect",
        "start",
        "--first-parent",
        "--no-checkout",
        "HEAD",
        "HEAD~15",
    ];
    let start = git2(&work, &arguments, &[]);
    let oracle_start = git(oracle.path(), &arguments);
    assert_output_eq(&start, &oracle_start);
    assert_same_state(&work, oracle.path());
    assert_eq!(stdout(&work, &["symbolic-ref", "--short", "HEAD"]), "main");

    assert!(git2(&work, &["bisect", "reset"], &[]).status.success());
    git(oracle.path(), &["bisect", "reset"]);
}

#[test]
fn run_finds_the_same_first_bad_commit_as_git() {
    let (_left, work, oracle) = twin();
    let expected = first_bad_commit(&work);
    let script = b"#!/bin/sh\n! grep -q bug state.txt\n";
    for directory in [work.as_path(), oracle.path()] {
        let path = directory.join("check.sh");
        crate::write_executable_script(&path, script);
    }

    let start = git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &[]);
    let oracle_start = git(oracle.path(), &["bisect", "start", "HEAD", "HEAD~15"]);
    assert_output_eq(&start, &oracle_start);

    let run = git2(&work, &["bisect", "run", "./check.sh"], &[]);
    let oracle_run = git(oracle.path(), &["bisect", "run", "./check.sh"]);
    assert_output_eq(&run, &oracle_run);
    assert_same_state(&work, oracle.path());

    let log = fs::read(work.join(".git/BISECT_LOG")).unwrap();
    assert!(
        log.windows(expected.len())
            .any(|window| window == expected.as_bytes()),
        "run did not record the expected first bad commit {expected}"
    );
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn undo_after_a_mark_restores_the_previous_checkout_and_bisect_refs() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "undo");
    assert!(git2(&work, &["adopt"], &[]).status.success());
    assert!(
        git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &[])
            .status
            .success()
    );
    let before_head = head(&work);
    let before_refs = bisect_refs(&work);
    let before_status = git(&work, &["status", "--porcelain=v1", "-z"]).stdout;

    let term = if is_bad_checkout(&work) {
        "bad"
    } else {
        "good"
    };
    let marked = git2(&work, &["bisect", term], &[]);
    assert!(
        marked.status.success(),
        "bisect {term}: {}",
        String::from_utf8_lossy(&marked.stderr)
    );
    assert_ne!(head(&work), before_head);
    assert_ne!(bisect_refs(&work), before_refs);

    let undo = git2(&work, &["undo"], &[]);
    assert!(
        undo.status.success(),
        "undo: {}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert_eq!(head(&work), before_head);
    assert_eq!(bisect_refs(&work), before_refs);
    assert_eq!(
        git(&work, &["status", "--porcelain=v1", "-z"]).stdout,
        before_status
    );
    assert!(!has_pending(&work));

    let oplog = String::from_utf8(git2(&work, &["oplog"], &[]).stdout).unwrap();
    assert!(oplog.contains("git2:bisect start"), "{oplog}");
    assert!(oplog.contains("git2:undo"), "{oplog}");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn reset_returns_to_the_original_branch_like_git() {
    let (_left, work, oracle) = twin();
    for directory in [work.as_path(), oracle.path()] {
        git(directory, &["bisect", "start", "HEAD", "HEAD~15"]);
    }
    let term = if is_bad_checkout(&work) {
        "bad"
    } else {
        "good"
    };
    git2(&work, &["bisect", term], &[]);
    git(oracle.path(), &["bisect", term]);

    let reset = git2(&work, &["bisect", "reset"], &[]);
    let oracle_reset = git(oracle.path(), &["bisect", "reset"]);
    assert_output_eq(&reset, &oracle_reset);
    assert_eq!(stdout(&work, &["symbolic-ref", "--short", "HEAD"]), "main");
    assert_eq!(head(&work), head(oracle.path()));
    assert!(bisect_refs(&work).is_empty());
    assert!(pseudo_state(&work).values().all(Option::is_none));
    assert!(!has_pending(&work));
}

#[test]
fn status_and_commit_keep_working_mid_session() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "native");
    assert!(git2(&work, &["adopt"], &[]).status.success());
    assert!(
        git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &[])
            .status
            .success()
    );
    let term = if is_bad_checkout(&work) {
        "bad"
    } else {
        "good"
    };
    assert!(git2(&work, &["bisect", term], &[]).status.success());

    let status = git2(&work, &["status", "-z"], &[]);
    assert!(
        status.status.success(),
        "status: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    assert_eq!(
        status.stdout,
        git(&work, &["status", "--porcelain=v1", "-z"]).stdout
    );

    fs::write(work.join("state.txt"), b"mid session\n").unwrap();
    assert!(git2(&work, &["add", "state.txt"], &[]).status.success());
    let commit = git2(&work, &["commit", "-m", "mid session"], &[]);
    assert!(
        commit.status.success(),
        "commit: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    assert_eq!(stdout(&work, &["log", "-1", "--format=%s"]), "mid session");

    let reset = git2(&work, &["bisect", "reset"], &[]);
    assert!(
        reset.status.success(),
        "reset: {}",
        String::from_utf8_lossy(&reset.stderr)
    );
    assert_eq!(stdout(&work, &["symbolic-ref", "--short", "HEAD"]), "main");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_step_rollback_restores_bisect_state_byte_for_byte() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "interrupted");
    assert!(git2(&work, &["adopt"], &[]).status.success());
    assert!(
        git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &[])
            .status
            .success()
    );
    let before_head = head(&work);
    let before_refs = bisect_refs(&work);
    let before_state = pseudo_state(&work);
    let before_status = git(&work, &["status", "--porcelain=v1", "-z"]).stdout;

    let term = if is_bad_checkout(&work) {
        "bad"
    } else {
        "good"
    };
    let interrupted = git2(
        &work,
        &["bisect", term],
        &[("GIT2_TEST_FAILPOINT", "abort:before_finalize")],
    );
    assert!(!interrupted.status.success());
    assert!(has_pending(&work));
    assert_ne!(pseudo_state(&work), before_state);

    let rollback = git2(&work, &["recover", "--rollback"], &[]);
    assert!(
        rollback.status.success(),
        "recover --rollback: {}",
        String::from_utf8_lossy(&rollback.stderr)
    );
    assert_eq!(pseudo_state(&work), before_state);
    assert_eq!(head(&work), before_head);
    assert_eq!(bisect_refs(&work), before_refs);
    assert_eq!(
        git(&work, &["status", "--porcelain=v1", "-z"]).stdout,
        before_status
    );
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn invalid_revision_is_refused_before_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "refusal");
    assert!(git2(&work, &["adopt"], &[]).status.success());
    let before_head = head(&work);

    let refused = git2(&work, &["bisect", "start", "no-such-revision", "HEAD"], &[]);
    assert!(!refused.status.success());
    assert!(!has_pending(&work));
    assert_eq!(head(&work), before_head);
    assert!(pseudo_state(&work).values().all(Option::is_none));
    assert!(bisect_refs(&work).is_empty());
}

#[test]
fn replay_accepts_a_byte_unsafe_logfile() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "replay");
    assert!(git2(&work, &["adopt"], &[]).status.success());
    let original_head = head(&work);
    assert!(
        git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &[])
            .status
            .success()
    );
    let term = if is_bad_checkout(&work) {
        "bad"
    } else {
        "good"
    };
    assert!(git2(&work, &["bisect", term], &[]).status.success());
    let session_head = head(&work);
    let session_refs = bisect_refs(&work);
    let session_state = pseudo_state(&work);
    let log = git2(&work, &["bisect", "log"], &[]);
    assert!(log.status.success());

    let logfile = OsStr::from_bytes(b"- odd \xff\tbisect.log");
    fs::write(work.join(logfile), log.stdout).unwrap();
    assert!(git2(&work, &["bisect", "reset"], &[]).status.success());
    assert_eq!(head(&work), original_head);

    let replay = git2_os(
        &work,
        &[
            OsString::from("bisect"),
            OsString::from("replay"),
            logfile.to_os_string(),
        ],
        &[],
    );
    assert!(
        replay.status.success(),
        "replay: {}",
        String::from_utf8_lossy(&replay.stderr)
    );
    assert_eq!(head(&work), session_head);
    assert_eq!(bisect_refs(&work), session_refs);
    assert_eq!(pseudo_state(&work), session_state);
    assert!(git2(&work, &["bisect", "reset"], &[]).status.success());
    assert_eq!(head(&work), original_head);
}

#[test]
fn bisect_session_runs_offline_with_empty_path() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "offline");
    assert!(git2(&work, &["adopt"], &[("PATH", "")]).status.success());
    let original_head = head(&work);
    let expected = first_bad_commit(&work);
    let no_path = [("PATH", "")];

    let started = git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &no_path);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(!has_pending(&work));

    let skipped = git2(&work, &["bisect", "skip"], &no_path);
    assert!(
        skipped.status.success(),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );

    let terms = git2(&work, &["bisect", "terms"], &no_path);
    assert!(terms.status.success());
    assert!(String::from_utf8_lossy(&terms.stdout).contains("'good'"));

    let visualize = git2(&work, &["bisect", "visualize", "--oneline"], &no_path);
    assert!(visualize.status.success());

    let log = git2(&work, &["bisect", "log"], &no_path);
    assert!(log.status.success());
    let logfile = work.join("saved.log");
    fs::write(&logfile, &log.stdout).unwrap();

    for _ in 0..8 {
        let term = if is_bad_checkout(&work) {
            "bad"
        } else {
            "good"
        };
        let step = git2(&work, &["bisect", term], &no_path);
        assert!(step.status.success());
        let current_log =
            String::from_utf8(git2(&work, &["bisect", "log"], &no_path).stdout).unwrap();
        if current_log.contains("# first '") {
            break;
        }
    }
    let final_log = String::from_utf8(git2(&work, &["bisect", "log"], &no_path).stdout).unwrap();
    assert!(final_log.contains(&expected), "{final_log}");

    assert!(git2(&work, &["bisect", "reset"], &no_path).status.success());
    assert_eq!(head(&work), original_head);
    assert!(pseudo_state(&work).values().all(Option::is_none));

    let replayed = git2(
        &work,
        &["bisect", "replay", logfile.to_str().unwrap()],
        &no_path,
    );
    assert!(
        replayed.status.success(),
        "{}",
        String::from_utf8_lossy(&replayed.stderr)
    );
    assert!(work.join(".git/BISECT_START").exists());
    assert!(git2(&work, &["undo"], &no_path).status.success());
    assert_eq!(head(&work), original_head);
    assert!(pseudo_state(&work).values().all(Option::is_none));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn merge_dag_and_skip_exhaustion_work_offline() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("dag");
    fs::create_dir(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Bisect CLI"]);
    git(
        &work,
        &["config", "user.email", "bisect-cli@example.invalid"],
    );
    fs::write(work.join("state.txt"), "good\n").unwrap();
    git(&work, &["add", "state.txt"]);
    git(&work, &["commit", "--quiet", "-m", "root"]);

    git(&work, &["checkout", "--quiet", "-b", "side"]);
    for i in 1..=3 {
        let content = if i >= 2 {
            format!("bug s{i}\n")
        } else {
            format!("good s{i}\n")
        };
        fs::write(work.join("state.txt"), content).unwrap();
        git(&work, &["commit", "--quiet", "-am", &format!("s{i}")]);
    }
    let expected_first_bad = head(&work);
    // Actually s2 introduced bug; let's resolve rev of s2.
    let s2 = stdout(&work, &["rev-parse", "HEAD~1"]);
    let _ = expected_first_bad;

    git(&work, &["checkout", "--quiet", "main"]);
    for i in 1..=2 {
        fs::write(work.join("main.txt"), format!("m{i}\n")).unwrap();
        git(&work, &["add", "main.txt"]);
        git(&work, &["commit", "--quiet", "-m", &format!("m{i}")]);
    }
    git(
        &work,
        &["merge", "--quiet", "--no-ff", "side", "-m", "merge"],
    );
    assert!(git2(&work, &["adopt"], &[("PATH", "")]).status.success());

    let no_path = [("PATH", "")];
    assert!(
        git2(&work, &["bisect", "start", "HEAD", "main~2"], &no_path)
            .status
            .success()
    );
    for _ in 0..8 {
        let term = if is_bad_checkout(&work) {
            "bad"
        } else {
            "good"
        };
        assert!(git2(&work, &["bisect", term], &no_path).status.success());
        let log = String::from_utf8(git2(&work, &["bisect", "log"], &no_path).stdout).unwrap();
        if log.contains("# first '") {
            break;
        }
    }
    let log = String::from_utf8(git2(&work, &["bisect", "log"], &no_path).stdout).unwrap();
    assert!(log.contains(&s2), "expected s2 ({s2}) in log:\n{log}");
    assert!(git2(&work, &["bisect", "reset"], &no_path).status.success());

    // Skip all intermediate commits cleanly without looping infinitely.
    assert!(
        git2(&work, &["bisect", "start", "HEAD", "HEAD~2"], &no_path)
            .status
            .success()
    );
    let mut saw_only_skipped = false;
    for _ in 0..10 {
        let skipped = git2(&work, &["bisect", "skip"], &no_path);
        assert!(skipped.status.success());
        if String::from_utf8_lossy(&skipped.stdout).contains("only 'skip'ped commits left") {
            saw_only_skipped = true;
            break;
        }
    }
    assert!(saw_only_skipped, "skip exhaustion never terminated");
    assert!(git2(&work, &["bisect", "reset"], &no_path).status.success());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn undo_after_reset_restores_a_usable_bisect_session() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "undo-reset");
    let adopt = git2(&work, &["adopt"], &[]);
    assert!(
        adopt.status.success(),
        "adopt: {}",
        String::from_utf8_lossy(&adopt.stderr)
    );

    let started = git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &[]);
    assert!(
        started.status.success(),
        "start: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(work.join(".git/BISECT_START").exists());
    let reset = git2(&work, &["bisect", "reset"], &[]);
    assert!(
        reset.status.success(),
        "reset: {}",
        String::from_utf8_lossy(&reset.stderr)
    );
    assert!(pseudo_state(&work).values().all(Option::is_none));

    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "undo: {}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert!(
        work.join(".git/BISECT_START").exists(),
        "undo did not restore BISECT_START"
    );
    let good = git2(&work, &["bisect", "good"], &[]);
    assert!(
        good.status.success(),
        "bisect session unusable after undoing reset: {}",
        String::from_utf8_lossy(&good.stderr)
    );
}

#[test]
fn undo_after_start_removes_the_created_session_state() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "undo-start");
    let adopt = git2(&work, &["adopt"], &[]);
    assert!(
        adopt.status.success(),
        "adopt: {}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    let before = head(&work);

    let started = git2(&work, &["bisect", "start", "HEAD", "HEAD~15"], &[]);
    assert!(
        started.status.success(),
        "start: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(work.join(".git/BISECT_START").exists());

    let undone = git2(&work, &["undo"], &[]);
    assert!(
        undone.status.success(),
        "undo: {}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(head(&work), before);
    assert!(
        pseudo_state(&work).values().all(Option::is_none),
        "undo left bisect session state behind"
    );
}
