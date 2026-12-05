use std::ffi::OsString;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use git2_core::editor::EditorEnv;
use git2_core::patch::{self, PatchRestoreOptions};
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::undo;

fn git_cmd(path: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .unwrap()
}

fn git(path: &Path, args: &[&str]) -> Vec<u8> {
    let output = git_cmd(path, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_with_input(path: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(child.stdin.as_mut().unwrap(), input).unwrap();
    child.wait_with_output().unwrap()
}

fn init_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for dir in [a.path(), b.path()] {
        git(dir, &["init", "--quiet", "-b", "main"]);
        git(dir, &["config", "user.name", "git2 test"]);
        git(dir, &["config", "user.email", "git2@example.invalid"]);
    }
    (a, b)
}

fn editor_env() -> EditorEnv {
    EditorEnv {
        git_editor: Some(OsString::from("true")),
        visual: None,
        editor: None,
        term: Some(OsString::from("xterm")),
    }
}

fn normalize_prompts(bytes: Vec<u8>) -> Vec<u8> {
    bytes
}

fn run_add_patch(
    repo: &LocalRepository,
    dir: &Path,
    answers: &[u8],
) -> (git2_core::Result<patch::PatchOutcome>, Vec<u8>, Vec<u8>) {
    let mut input = Cursor::new(answers.to_vec());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = patch::add_with_hook(
        repo,
        dir,
        &[],
        &editor_env(),
        &mut input,
        &mut out,
        &mut err,
        |_| Ok(()),
    );
    (result, out, err)
}

fn run_restore_patch(
    repo: &LocalRepository,
    dir: &Path,
    options: &PatchRestoreOptions,
    paths: &[OsString],
    answers: &[u8],
) -> (git2_core::Result<patch::PatchOutcome>, Vec<u8>, Vec<u8>) {
    let mut input = Cursor::new(answers.to_vec());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = patch::restore_with_hook(
        repo,
        dir,
        options,
        paths,
        &editor_env(),
        &mut input,
        &mut out,
        &mut err,
        |_| Ok(()),
    );
    (result, out, err)
}

#[test]
fn add_patch_scripted_selection_matches_git_and_undoes() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(
            dir.join("modify.txt"),
            b"one\ntwo\nthree\nfour\nfive\nsix\n",
        )
        .unwrap();
        fs::write(dir.join("split.txt"), b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").unwrap();
        fs::write(dir.join("delete.txt"), b"delete me\n").unwrap();
        fs::write(dir.join("mode.sh"), b"#!/bin/sh\n").unwrap();
        git(
            dir,
            &["add", "modify.txt", "split.txt", "delete.txt", "mode.sh"],
        );
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(
            dir.join("modify.txt"),
            b"one\ntwo\nthree\nfour\nfive\nSIX\n",
        )
        .unwrap();
        fs::write(dir.join("split.txt"), b"1\n2\nX\n4\n5\n6\n7\nY\n9\n10\n").unwrap();
        fs::remove_file(dir.join("delete.txt")).unwrap();
        fs::set_permissions(
            dir.join("mode.sh"),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
    }

    let repo = LocalRepository::discover(dir_git2.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before_index = fs::read(dir_git2.path().join(".git/index")).unwrap();

    let answers = b"y\nn\ny\ns\nn\nq\n";
    let oracle = normalize_prompts(git_with_input(dir_git.path(), &["add", "-p"], answers).stdout);
    let (result, ours, err) = run_add_patch(&repo, dir_git2.path(), answers);
    result.unwrap();
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(ours, oracle);
    assert_eq!(
        git(dir_git.path(), &["ls-files", "--stage", "-z"]),
        git(dir_git2.path(), &["ls-files", "--stage", "-z"])
    );
    git(dir_git2.path(), &["fsck", "--full", "--strict"]);

    undo::apply(&repo).unwrap();
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before_index
    );
    git(dir_git2.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn add_patch_split_a_and_d_match_git() {
    for answers in [&b"s\ny\nn\nq\n"[..], b"a\nq\n", b"d\ny\nn\nq\n"] {
        let (dir_git, dir_git2) = init_pair();
        for dir in [dir_git.path(), dir_git2.path()] {
            fs::write(
                dir.join("f.txt"),
                b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
            )
            .unwrap();
            fs::write(dir.join("g.txt"), b"a\nb\nc\n").unwrap();
            git(dir, &["add", "f.txt", "g.txt"]);
            git(dir, &["commit", "-q", "-m", "base"]);
            fs::write(
                dir.join("f.txt"),
                b"1\nTWO\n3\n4\n5\n6\n7\n8\nNINE\n10\n11\n12\n",
            )
            .unwrap();
            fs::write(dir.join("g.txt"), b"a\nB\nc\nd\n").unwrap();
        }
        let repo = LocalRepository::discover(dir_git2.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();

        let oracle =
            normalize_prompts(git_with_input(dir_git.path(), &["add", "-p"], answers).stdout);
        let (result, ours, err) = run_add_patch(&repo, dir_git2.path(), answers);
        result.unwrap();
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            ours,
            oracle,
            "answers {:?}",
            String::from_utf8_lossy(answers)
        );
        assert_eq!(
            git(dir_git.path(), &["ls-files", "--stage", "-z"]),
            git(dir_git2.path(), &["ls-files", "--stage", "-z"])
        );
    }
}

fn prepare_navigation_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        let mut base = String::new();
        for line in 1..=40 {
            writeln!(base, "{line}").unwrap();
        }
        fs::write(dir.join("f.txt"), base).unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(
            dir.join("f.txt"),
            "1\n2\nTHREE\n4\n5\n6\n7\n8\n9\nTEN\n11\n12\n13\n14\n15\n16\n17\n18\n19\nTWENTY\n21\n22\n23\n24\n25\n26\n27\n28\n29\nTHIRTY\n31\n32\n33\n34\n35\n36\n37\n38\n39\n40\n",
        )
        .unwrap();
    }
    (dir_git, dir_git2)
}

#[test]
fn add_patch_navigation_keys_match_git() {
    let cases: [&[u8]; 13] = [
        b"j\nq\n",
        b"J\nJ\nJ\nq\n",
        b"k\nq\n",
        b"K\nK\nq\n",
        b"n\nk\ny\nq\n",
        b"g\n2\nq\n",
        b"g3\nq\n",
        b"/TEN\nq\n",
        b"/\nTEN\nq\n",
        b"J\n?\nq\n",
        b"P\nq\n",
        b"y\nK\nn\nq\n",
        b"n\nK\ny\nq\n",
    ];
    for answers in cases {
        let (dir_git, dir_git2) = prepare_navigation_pair();
        let repo = LocalRepository::discover(dir_git2.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();

        let oracle = git_with_input(dir_git.path(), &["add", "-p"], answers).stdout;
        let (result, ours, err) = run_add_patch(&repo, dir_git2.path(), answers);
        result.unwrap();
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            ours,
            oracle,
            "answers {:?}",
            String::from_utf8_lossy(answers)
        );
        assert_eq!(
            git(dir_git.path(), &["ls-files", "--stage", "-z"]),
            git(dir_git2.path(), &["ls-files", "--stage", "-z"]),
            "answers {:?}",
            String::from_utf8_lossy(answers)
        );
        git(dir_git2.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn restore_patch_navigation_matches_git() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(
            dir.join("f.txt"),
            b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
        )
        .unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(
            dir.join("f.txt"),
            b"1\nTWO\n3\n4\n5\n6\n7\n8\nNINE\n10\n11\n12\n",
        )
        .unwrap();
    }
    let repo = LocalRepository::discover(dir_git2.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let options = PatchRestoreOptions {
        staged: false,
        worktree: true,
        source: None,
    };
    let answers = b"J\nk\ny\nq\n";
    let oracle = git_with_input(dir_git.path(), &["restore", "-p"], answers).stdout;
    let (result, ours, err) = run_restore_patch(&repo, dir_git2.path(), &options, &[], answers);
    result.unwrap();
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(ours, oracle);
    assert_eq!(
        fs::read(dir_git.path().join("f.txt")).unwrap(),
        fs::read(dir_git2.path().join("f.txt")).unwrap()
    );
    git(dir_git2.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn add_patch_navigation_errors_match_git() {
    for answers in [&b"k\nq\n"[..], b"K\nq\n", b"g\nq\n", b"/\nq\n", b"?\nq\n"] {
        let (dir_git, dir_git2) = init_pair();
        for dir in [dir_git.path(), dir_git2.path()] {
            fs::write(dir.join("f.txt"), b"one\ntwo\n").unwrap();
            git(dir, &["add", "f.txt"]);
            git(dir, &["commit", "-q", "-m", "base"]);
            fs::write(dir.join("f.txt"), b"ONE\ntwo\n").unwrap();
        }
        let repo = LocalRepository::discover(dir_git2.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();

        let oracle = git_with_input(dir_git.path(), &["add", "-p"], answers).stdout;
        let (result, ours, err) = run_add_patch(&repo, dir_git2.path(), answers);
        result.unwrap();
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            ours,
            oracle,
            "answers {:?}",
            String::from_utf8_lossy(answers)
        );
    }
}

#[test]
fn add_patch_unmatched_pathspec_is_noop() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"one\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"two\n").unwrap();
    }
    let repo = LocalRepository::discover(dir_git2.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before = fs::read(dir_git2.path().join(".git/index")).unwrap();
    let mut input = Cursor::new(Vec::new());
    let mut out = Vec::new();
    let mut err = Vec::new();
    let result = patch::add_with_hook(
        &repo,
        dir_git2.path(),
        &[OsString::from("missing.txt")],
        &editor_env(),
        &mut input,
        &mut out,
        &mut err,
        |_| Ok(()),
    );
    let outcome = result.unwrap();
    assert!(outcome.operation_id.is_none());
    assert_eq!(out, b"No changes.\n");
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before
    );
}

type RestoreCase = (&'static [&'static str], &'static [u8], fn(&Path));

#[test]
fn restore_patch_worktree_staged_and_source_match_git() {
    let cases: [RestoreCase; 6] = [
        (&[], b"s\ny\nn\nq\n", |dir| {
            fs::write(dir.join("f.txt"), b"1\nTWO\n3\n4\n5\n6\n7\n8\nNINE\n10\n").unwrap();
        }),
        (&[], b"y\nq\n", |dir| {
            fs::remove_file(dir.join("f.txt")).unwrap();
        }),
        (&["--staged"], b"y\nq\n", |dir| {
            fs::write(dir.join("new.txt"), b"added\n").unwrap();
            git(dir, &["add", "new.txt"]);
        }),
        (&["--staged"], b"y\nq\n", |dir| {
            fs::write(dir.join("f.txt"), b"1\nTWO\n3\n4\n5\n6\n7\n8\nNINE\n10\n").unwrap();
            git(dir, &["add", "f.txt"]);
        }),
        (&["--staged", "-s", "HEAD~1"], b"y\nq\n", |dir| {
            fs::write(dir.join("f.txt"), b"1\nB\n3\n").unwrap();
            git(dir, &["add", "f.txt"]);
            git(dir, &["commit", "-q", "-m", "second"]);
            fs::write(dir.join("f.txt"), b"1\nC\n3\n").unwrap();
            git(dir, &["add", "f.txt"]);
        }),
        (
            &["--staged", "--worktree", "-s", "HEAD~1"],
            b"y\nq\n",
            |dir| {
                fs::write(dir.join("f.txt"), b"1\nB\n3\n").unwrap();
                git(dir, &["add", "f.txt"]);
                git(dir, &["commit", "-q", "-m", "second"]);
                fs::write(dir.join("f.txt"), b"1\nC\n3\n").unwrap();
                git(dir, &["add", "f.txt"]);
            },
        ),
    ];
    for (args, answers, change) in cases {
        let (dir_git, dir_git2) = init_pair();
        for dir in [dir_git.path(), dir_git2.path()] {
            fs::write(dir.join("f.txt"), b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").unwrap();
            git(dir, &["add", "f.txt"]);
            git(dir, &["commit", "-q", "-m", "base"]);
            change(dir);
        }
        let repo = LocalRepository::discover(dir_git2.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        let options = PatchRestoreOptions {
            staged: args.contains(&"--staged"),
            worktree: args.contains(&"--worktree"),
            source: args
                .windows(2)
                .find(|pair| pair[0] == "-s")
                .map(|pair| pair[1].to_owned()),
        };
        let paths: Vec<OsString> = Vec::new();
        let oracle = normalize_prompts(
            git_with_input(
                dir_git.path(),
                &[["restore", "-p"].as_slice(), args].concat(),
                answers,
            )
            .stdout,
        );
        let (result, ours, err) =
            run_restore_patch(&repo, dir_git2.path(), &options, &paths, answers);
        result.unwrap();
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
        assert_eq!(ours, oracle, "args {args:?}");
        assert_eq!(
            git(dir_git.path(), &["ls-files", "--stage", "-z"]),
            git(dir_git2.path(), &["ls-files", "--stage", "-z"])
        );
        assert_eq!(
            fs::read(dir_git.path().join("f.txt")).unwrap(),
            fs::read(dir_git2.path().join("f.txt")).unwrap()
        );
        git(dir_git2.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn add_patch_quit_without_selection_changes_nothing() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"one\ntwo\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"ONE\ntwo\n").unwrap();
    }
    let repo = LocalRepository::discover(dir_git2.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    let before = fs::read(dir_git2.path().join(".git/index")).unwrap();
    let (result, _, err) = run_add_patch(&repo, dir_git2.path(), b"q\n");
    let outcome = result.unwrap();
    assert!(outcome.operation_id.is_none());
    assert!(err.is_empty());
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before
    );
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
}

#[test]
fn restore_patch_refuses_unknown_source_without_writing() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"one\ntwo\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"ONE\ntwo\n").unwrap();
    }
    let repo = LocalRepository::discover(dir_git2.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let before_index = fs::read(dir_git2.path().join(".git/index")).unwrap();
    let before_file = fs::read(dir_git2.path().join("f.txt")).unwrap();
    let options = PatchRestoreOptions {
        staged: false,
        worktree: true,
        source: Some("does-not-exist".to_owned()),
    };
    let (result, _, _) = run_restore_patch(&repo, dir_git2.path(), &options, &[], b"y\n");
    assert!(result.is_err());
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before_index
    );
    assert_eq!(
        fs::read(dir_git2.path().join("f.txt")).unwrap(),
        before_file
    );
}

#[test]
fn restore_patch_failpoint_recovers_worktree() {
    for failpoint in [
        Failpoint::BeforePendingWrite,
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
    ] {
        let (dir_git, dir_git2) = init_pair();
        for dir in [dir_git.path(), dir_git2.path()] {
            fs::write(dir.join("f.txt"), b"one\ntwo\nthree\n").unwrap();
            git(dir, &["add", "f.txt"]);
            git(dir, &["commit", "-q", "-m", "base"]);
            fs::write(dir.join("f.txt"), b"one\nTWO\nthree\n").unwrap();
        }
        let repo = LocalRepository::discover(dir_git2.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        let options = PatchRestoreOptions {
            staged: false,
            worktree: true,
            source: None,
        };
        let failure = patch::restore_with_hook(
            &repo,
            dir_git2.path(),
            &options,
            &[],
            &editor_env(),
            &mut Cursor::new(b"y\n".to_vec()),
            &mut Vec::new(),
            &mut Vec::new(),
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
        assert!(failure.to_string().contains("injected failure"));

        let recovery = RecoveryRepository::open(dir_git2.path()).unwrap();
        if transaction::pending(&recovery).unwrap().is_some() {
            transaction::recover(&recovery).unwrap();
        }
        assert!(transaction::pending(&recovery).unwrap().is_none());
        git(dir_git2.path(), &["fsck", "--full", "--strict"]);
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        let operation = store.read_operation(store.head().unwrap()).unwrap();
        store.read_view(operation.after).unwrap();
    }
}

#[test]
fn add_patch_crlf_conversion_matches_git() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        git(dir, &["config", "core.autocrlf", "true"]);
        fs::write(dir.join("f.txt"), b"a\r\nb\r\nc\r\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"a\r\nB\r\nc\r\n").unwrap();
    }
    let repo = LocalRepository::discover(dir_git2.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let answers = b"y\nq\n";
    let oracle = normalize_prompts(git_with_input(dir_git.path(), &["add", "-p"], answers).stdout);
    let (result, ours, err) = run_add_patch(&repo, dir_git2.path(), answers);
    result.unwrap();
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(ours, oracle);
    assert_eq!(
        git(dir_git.path(), &["ls-files", "--stage", "-z"]),
        git(dir_git2.path(), &["ls-files", "--stage", "-z"])
    );
    let blob = git(dir_git2.path(), &["cat-file", "blob", ":f.txt"]);
    assert_eq!(blob, b"a\nB\nc\n");
}

#[test]
fn add_patch_refuses_concurrent_index_update_during_prompt() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"a\nb\nc\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"a\nB\nc\n").unwrap();
    }
    let repo = LocalRepository::discover(dir_git2.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    let f_oid = String::from_utf8(git(dir_git2.path(), &["rev-parse", ":f.txt"]))
        .unwrap()
        .trim()
        .to_owned();

    let mut input = ConcurrentIndexInput {
        directory: dir_git2.path().to_owned(),
        blob: f_oid.clone(),
        raced: false,
        inner: Cursor::new(b"y\nq\n".to_vec()),
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    let error = patch::add_with_hook(
        &repo,
        dir_git2.path(),
        &[],
        &editor_env(),
        &mut input,
        &mut out,
        &mut err,
        |_| Ok(()),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("repository changed during capture"),
        "{error}"
    );

    // The concurrent entry survives byte-for-byte and the selected edit was not staged.
    let entries = String::from_utf8(git(dir_git2.path(), &["ls-files", "--stage"])).unwrap();
    assert!(
        entries.lines().any(|line| line.contains("concurrent")),
        "{entries}"
    );
    assert!(
        entries
            .lines()
            .any(|line| line.ends_with("\tf.txt") && line.starts_with(&format!("100644 {f_oid} "))),
        "f.txt was overwritten: {entries}"
    );
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
    assert!(!store.has_pending().unwrap());
}

#[test]
fn restore_patch_refuses_concurrent_index_update_during_prompt() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"a\nb\nc\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"a\nB\nc\n").unwrap();
    }
    let repo = LocalRepository::discover(dir_git2.path()).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    let f_oid = String::from_utf8(git(dir_git2.path(), &["rev-parse", ":f.txt"]))
        .unwrap()
        .trim()
        .to_owned();

    let mut input = ConcurrentIndexInput {
        directory: dir_git2.path().to_owned(),
        blob: f_oid.clone(),
        raced: false,
        inner: Cursor::new(b"y\nq\n".to_vec()),
    };
    let options = PatchRestoreOptions {
        staged: false,
        worktree: true,
        source: None,
    };
    let error = patch::restore_with_hook(
        &repo,
        dir_git2.path(),
        &options,
        &[],
        &editor_env(),
        &mut input,
        &mut Vec::new(),
        &mut Vec::new(),
        |_| Ok(()),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("repository changed during capture"),
        "{error}"
    );
    assert_eq!(
        fs::read(dir_git2.path().join("f.txt")).unwrap(),
        b"a\nB\nc\n",
        "the worktree edit was restored despite the concurrent index update"
    );
    let entries = String::from_utf8(git(dir_git2.path(), &["ls-files", "--stage"])).unwrap();
    assert!(
        entries.lines().any(|line| line.contains("concurrent")),
        "{entries}"
    );
    assert!(
        entries
            .lines()
            .any(|line| line.ends_with("\tf.txt") && line.starts_with(&format!("100644 {f_oid} "))),
        "f.txt was overwritten: {entries}"
    );
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), adoption.operation_id);
    assert!(!store.has_pending().unwrap());
}

struct ConcurrentIndexInput {
    directory: PathBuf,
    blob: String,
    raced: bool,
    inner: Cursor<Vec<u8>>,
}

impl Read for ConcurrentIndexInput {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let taken = {
            let available = self.fill_buf()?;
            let count = available.len().min(buf.len());
            buf[..count].copy_from_slice(&available[..count]);
            count
        };
        self.consume(taken);
        Ok(taken)
    }
}

impl BufRead for ConcurrentIndexInput {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        if !self.raced {
            self.raced = true;
            let cacheinfo = format!("100644,{},concurrent", self.blob);
            let output = Command::new("git")
                .args(["update-index", "--add", "--cacheinfo"])
                .arg(cacheinfo)
                .current_dir(&self.directory)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()?;
            assert!(
                output.status.success(),
                "concurrent git update-index failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        self.inner.fill_buf()
    }

    fn consume(&mut self, amount: usize) {
        self.inner.consume(amount);
    }
}

#[test]
fn add_patch_failpoint_recovers_index() {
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
        let (dir_git, dir_git2) = init_pair();
        for dir in [dir_git.path(), dir_git2.path()] {
            fs::write(dir.join("f.txt"), b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").unwrap();
            git(dir, &["add", "f.txt"]);
            git(dir, &["commit", "-q", "-m", "base"]);
            fs::write(dir.join("f.txt"), b"1\n2\nTHREE\n4\n5\n6\n7\n8\nNINE\n10\n").unwrap();
        }
        let repo = LocalRepository::discover(dir_git2.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        let mut input = Cursor::new(b"s\ny\nn\nq\n".to_vec());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let failure = patch::add_with_hook(
            &repo,
            dir_git2.path(),
            &[],
            &editor_env(),
            &mut input,
            &mut out,
            &mut err,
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
        assert!(failure.to_string().contains("injected failure"));

        let recovery = RecoveryRepository::open(dir_git2.path()).unwrap();
        if transaction::pending(&recovery).unwrap().is_some() {
            transaction::recover(&recovery).unwrap();
        }
        assert!(transaction::pending(&recovery).unwrap().is_none());
        git(dir_git2.path(), &["fsck", "--full", "--strict"]);
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        let operation = store.read_operation(store.head().unwrap()).unwrap();
        store.read_view(operation.after).unwrap();
    }
}
