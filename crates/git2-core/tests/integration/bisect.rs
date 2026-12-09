use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::bisect::{self, BisectAction, BisectStart, BisectTerm};
use git2_core::delegate::DelegateOutcome;
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::undo;

const TOTAL_COMMITS: usize = 16;
const FIRST_BAD: usize = 10;

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Bisect Test")
        .env("GIT_AUTHOR_EMAIL", "bisect@example.invalid")
        .env("GIT_COMMITTER_NAME", "Bisect Test")
        .env("GIT_COMMITTER_EMAIL", "bisect@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .expect("git must be installed for delegated bisect tests");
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
    // Background maintenance removes its lock file while a test copies the repository.
    git(&work, &["config", "maintenance.auto", "false"]);
    git(&work, &["config", "user.name", "Bisect Test"]);
    git(&work, &["config", "user.email", "bisect@example.invalid"]);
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
    adopt(&work);
    (left, work, right)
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

fn run(work: &Path, action: &BisectAction) -> git2_core::Result<DelegateOutcome> {
    bisect::execute_quiet(&repo(work), action, true)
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

fn start() -> BisectAction {
    BisectAction::Start(BisectStart {
        bad: Some("HEAD".to_owned()),
        good: vec![format!("HEAD~{}", TOTAL_COMMITS - 1)],
        ..BisectStart::default()
    })
}

fn mark(work: &Path) -> BisectAction {
    if is_bad_checkout(work) {
        BisectAction::Mark {
            term: BisectTerm::Bad,
            revisions: Vec::new(),
        }
    } else {
        BisectAction::Mark {
            term: BisectTerm::Good,
            revisions: Vec::new(),
        }
    }
}

#[test]
fn manual_session_matches_git_until_the_first_bad_commit() {
    let (_left, work, oracle) = twin();
    let expected = first_bad_commit(&work);

    run(&work, &start()).unwrap();
    git(oracle.path(), &["bisect", "start", "HEAD", "HEAD~15"]);
    assert_same_state(&work, oracle.path());

    let mut found = false;
    for _ in 0..8 {
        let action = mark(&work);
        run(&work, &action).unwrap();
        match &action {
            BisectAction::Mark {
                term: BisectTerm::Bad,
                ..
            } => {
                git(oracle.path(), &["bisect", "bad"]);
            }
            _ => {
                git(oracle.path(), &["bisect", "good"]);
            }
        }
        assert_same_state(&work, oracle.path());
        let log = String::from_utf8(git(oracle.path(), &["bisect", "log"]).stdout).unwrap();
        if log.contains("# first '") {
            found = true;
            break;
        }
    }

    assert!(found, "the session never reported a first bad commit");
    let log = fs::read(work.join(".git/BISECT_LOG")).unwrap();
    assert!(
        log.windows(expected.len())
            .any(|window| window == expected.as_bytes()),
        "session did not record the expected first bad commit {expected}"
    );
    assert_eq!(head(&work), head(oracle.path()));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn undo_after_a_mark_restores_the_previous_checkout_and_bisect_refs() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "undo");
    adopt(&work);

    run(&work, &start()).unwrap();
    let before_head = head(&work);
    let before_refs = bisect_refs(&work);
    let before_status = git(&work, &["status", "--porcelain=v1", "-z"]).stdout;

    run(&work, &mark(&work)).unwrap();
    assert_ne!(head(&work), before_head);
    assert_ne!(bisect_refs(&work), before_refs);

    undo::apply(&repo(&work)).unwrap();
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
fn interrupted_step_rollback_restores_bisect_files_byte_for_byte() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "rollback");
    adopt(&work);

    run(&work, &start()).unwrap();
    let before_head = head(&work);
    let before_refs = bisect_refs(&work);
    let before_state = pseudo_state(&work);
    let before_status = git(&work, &["status", "--porcelain=v1", "-z"]).stdout;
    let action = mark(&work);

    let error = bisect::execute_quiet_with_hook(&repo(&work), &action, true, |failpoint| {
        if failpoint == Failpoint::BeforeFinalize {
            Err(Error::UnsupportedRepository("injected stop".to_owned()))
        } else {
            Ok(())
        }
    })
    .unwrap_err();
    assert!(error.to_string().contains("injected stop"), "{error}");
    assert!(has_pending(&work));
    assert_ne!(pseudo_state(&work), before_state);

    let rollback = transaction::rollback(&recovery(&work));
    assert!(rollback.is_ok(), "rollback failed: {rollback:?}");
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
fn invalid_revision_is_refused_before_pending_or_bisect_state() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "refusal");
    adopt(&work);
    let before_head = head(&work);

    let error = run(
        &work,
        &BisectAction::Start(BisectStart {
            bad: Some("no-such-revision".to_owned()),
            ..BisectStart::default()
        }),
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("does not name a commit"),
        "{error}"
    );
    assert!(!has_pending(&work));
    assert_eq!(head(&work), before_head);
    assert!(
        pseudo_state(&work).values().all(Option::is_none),
        "no BISECT_* file may be written by a refused start"
    );
    assert!(bisect_refs(&work).is_empty());
}

#[test]
fn bisect_refuses_an_unadopted_repository_before_writing() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "unadopted");

    let error = run(&work, &start()).unwrap_err();
    assert!(error.to_string().contains("not adopted"), "{error}");
    assert!(!work.join(".git/git2").exists());
    assert!(pseudo_state(&work).values().all(Option::is_none));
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

    run(&work, &start()).unwrap();
    git(oracle.path(), &["bisect", "start", "HEAD", "HEAD~15"]);
    run(
        &work,
        &BisectAction::Run(vec![OsString::from("./check.sh")]),
    )
    .unwrap();
    git(oracle.path(), &["bisect", "run", "./check.sh"]);

    let log = fs::read(work.join(".git/BISECT_LOG")).unwrap();
    assert!(
        log.windows(expected.len())
            .any(|window| window == expected.as_bytes()),
        "run did not record the expected first bad commit {expected}"
    );
    assert_same_state(&work, oracle.path());
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn old_new_terms_and_skip_match_git() {
    let (_left, work, oracle) = twin();

    let start = BisectAction::Start(BisectStart {
        bad: Some("HEAD".to_owned()),
        good: vec!["HEAD~15".to_owned()],
        term_old: Some("old".to_owned()),
        term_new: Some("new".to_owned()),
        first_parent: true,
        no_checkout: false,
    });
    run(&work, &start).unwrap();
    git(
        oracle.path(),
        &[
            "bisect",
            "start",
            "--term-old",
            "old",
            "--term-new",
            "new",
            "--first-parent",
            "HEAD",
            "HEAD~15",
        ],
    );
    assert_same_state(&work, oracle.path());

    run(
        &work,
        &BisectAction::Mark {
            term: BisectTerm::Old,
            revisions: Vec::new(),
        },
    )
    .unwrap();
    git(oracle.path(), &["bisect", "old"]);
    assert_same_state(&work, oracle.path());

    run(
        &work,
        &BisectAction::Mark {
            term: BisectTerm::New,
            revisions: Vec::new(),
        },
    )
    .unwrap();
    git(oracle.path(), &["bisect", "new"]);
    assert_same_state(&work, oracle.path());

    run(&work, &BisectAction::Skip(Vec::new())).unwrap();
    git(oracle.path(), &["bisect", "skip"]);
    assert_same_state(&work, oracle.path());
}

#[test]
fn reset_returns_to_the_original_branch_and_replay_accepts_byte_unsafe_logfile() {
    let directory = tempfile::tempdir().unwrap();
    let work = setup(directory.path(), "replay");
    adopt(&work);
    let original_branch = stdout(&work, &["symbolic-ref", "--short", "HEAD"]);
    let original_head = head(&work);

    run(&work, &start()).unwrap();
    run(&work, &mark(&work)).unwrap();
    let session_head = head(&work);
    let session_refs = bisect_refs(&work);
    let session_state = pseudo_state(&work);
    let log = git(&work, &["bisect", "log"]).stdout;
    let logfile = OsStr::from_bytes(b"- odd \xff\tbisect.log");
    fs::write(work.join(logfile), log).unwrap();

    run(&work, &BisectAction::Reset(None)).unwrap();
    assert_eq!(
        stdout(&work, &["symbolic-ref", "--short", "HEAD"]),
        original_branch
    );
    assert_eq!(head(&work), original_head);
    assert!(pseudo_state(&work).values().all(Option::is_none));

    run(&work, &BisectAction::Replay(logfile.to_os_string())).unwrap();
    assert_eq!(head(&work), session_head);
    assert_eq!(bisect_refs(&work), session_refs);
    assert_eq!(pseudo_state(&work), session_state);

    run(&work, &BisectAction::Reset(None)).unwrap();
    assert_eq!(
        stdout(&work, &["symbolic-ref", "--short", "HEAD"]),
        original_branch
    );
    assert_eq!(head(&work), original_head);
    git(&work, &["fsck", "--full", "--strict"]);
}
