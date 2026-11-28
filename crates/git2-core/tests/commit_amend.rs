#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use git2_core::Error;
use git2_core::amend::{AmendMessage, apply, apply_with_options, apply_with_options_with_hook};
use git2_core::commit;
use git2_core::commit::CommitOptions;
use git2_core::hooks::HookOptions;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::signing::SignRequest;
use git2_core::stage;
use git2_core::transaction::{Failpoint, RecoveryOutcome, RecoveryRepository, recover, rollback};
use git2_core::undo;

const AUTHOR_DATE: &str = "1700000000 +0000";
const COMMITTER_DATE: &str = "1800000000 +0000";

fn run_git(
    directory: &Path,
    arguments: &[&str],
    extra_env: &[(&str, &str)],
    input: Option<&[u8]>,
) -> Output {
    let mut command = Command::new("git");
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@e.invalid")
        .env("GIT_COMMITTER_NAME", "C")
        .env("GIT_COMMITTER_EMAIL", "c@e.invalid")
        .env("GIT_AUTHOR_DATE", AUTHOR_DATE)
        .env("GIT_COMMITTER_DATE", COMMITTER_DATE);
    for &(name, value) in extra_env {
        command.env(name, value);
    }
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().expect("git must be installed for tests");
    if let Some(bytes) = input {
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(bytes)
            .expect("write git stdin");
    }
    let output = child.wait_with_output().expect("wait for git");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    run_git(directory, arguments, &[], None)
}

fn git_stdin(directory: &Path, arguments: &[&str], input: &[u8]) -> Output {
    run_git(directory, arguments, &[], Some(input))
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "Cfg"]);
    git(dir.path(), &["config", "user.email", "cfg@example.invalid"]);
    LocalRepository::discover(dir.path())
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();
    dir
}

fn repo(dir: &Path) -> LocalRepository {
    LocalRepository::discover(dir).unwrap()
}

fn options(sign: SignRequest<'_>) -> CommitOptions<'_> {
    CommitOptions {
        sign,
        hooks: HookOptions::default(),
    }
}

fn stage_all(dir: &Path) {
    let repository = repo(dir);
    stage::apply(&repository, dir, true, &[]).unwrap();
}

fn commit_all(dir: &Path, message: &str) -> git2_core::object::GitOid {
    let repository = repo(dir);
    commit::apply(&repository, message).unwrap().commit_oid
}

fn rev_parse(dir: &Path, revision: &str) -> String {
    String::from_utf8(git(dir, &["rev-parse", revision]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn commit_bytes(dir: &Path, revision: &str) -> Vec<u8> {
    git(dir, &["cat-file", "commit", revision]).stdout
}

fn index_entries(dir: &Path) -> Vec<u8> {
    git(dir, &["ls-files", "--stage", "-z"]).stdout
}

fn head_tree(dir: &Path) -> git2_core::object::Tree {
    let oid = rev_parse(dir, "HEAD^{tree}");
    git2_core::object::Tree::parse(&git(dir, &["cat-file", "tree", &oid]).stdout).unwrap()
}

fn git_object_exists(dir: &Path, oid: &str) -> bool {
    Command::new("git")
        .args(["cat-file", "-e", oid])
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap()
        .status
        .success()
}

fn build_two_commit_history(dir: &Path) -> String {
    fs::write(dir.join("f.txt"), b"one\n").unwrap();
    git(dir, &["add", "f.txt"]);
    git(dir, &["commit", "--quiet", "-m", "base"]);
    let base = rev_parse(dir, "HEAD");
    fs::write(dir.join("g.txt"), b"two\n").unwrap();
    git(dir, &["add", "g.txt"]);
    git(dir, &["commit", "--quiet", "-m", "second"]);
    base
}

fn parse_committer(data: &[u8]) -> (String, String, String) {
    let line = data
        .split(|byte| *byte == b'\n')
        .find(|line| line.starts_with(b"committer "))
        .expect("commit has a committer line");
    let value = &line[b"committer ".len()..];
    let email_end = value.iter().rposition(|byte| *byte == b'>').unwrap();
    let email_start = value[..email_end]
        .iter()
        .rposition(|byte| *byte == b'<')
        .unwrap();
    let name = String::from_utf8(value[..email_start].to_vec())
        .unwrap()
        .trim_end()
        .to_owned();
    let email = String::from_utf8(value[email_start + 1..email_end].to_vec()).unwrap();
    let date_text = String::from_utf8(value[email_end + 1..].to_vec())
        .unwrap()
        .trim()
        .to_owned();
    (name, email, date_text)
}

/// Re-run the same amend with Git, pinning Git's committer to the one git2 resolved, so the
/// two resulting commit objects can be compared byte-for-byte.
fn assert_amend_matches_git(
    oracle_dir: &Path,
    subject_dir: &Path,
    arguments: &[&str],
    extra_env: &[(&str, &str)],
) {
    let subject_bytes = commit_bytes(subject_dir, "HEAD");
    let (name, email, date) = parse_committer(&subject_bytes);
    let mut env = vec![
        ("GIT_COMMITTER_NAME", name.as_str()),
        ("GIT_COMMITTER_EMAIL", email.as_str()),
        ("GIT_COMMITTER_DATE", date.as_str()),
    ];
    env.extend_from_slice(extra_env);
    run_git(oracle_dir, arguments, &env, None);
    let oracle_bytes = commit_bytes(oracle_dir, "HEAD");
    assert_eq!(
        oracle_bytes, subject_bytes,
        "amended commit bytes differ from git"
    );
    assert_eq!(
        rev_parse(oracle_dir, "HEAD"),
        rev_parse(subject_dir, "HEAD")
    );
    git(oracle_dir, &["fsck", "--full", "--strict"]);
    git(subject_dir, &["fsck", "--full", "--strict"]);
}

fn write_raw_commit(dir: &Path, data: &[u8]) -> String {
    String::from_utf8(
        git_stdin(dir, &["hash-object", "-t", "commit", "-w", "--stdin"], data).stdout,
    )
    .unwrap()
    .trim()
    .to_owned()
}

fn crafted_commit(tree: &str, parent: &str, extra: &[u8], message: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(format!("tree {tree}\nparent {parent}\n").as_bytes());
    data.extend_from_slice(b"author A <a@e.invalid> 1700000000 +0000\n");
    data.extend_from_slice(b"committer C <c@e.invalid> 1700000000 +0000\n");
    data.extend_from_slice(extra);
    data.push(b'\n');
    data.extend_from_slice(message);
    data
}

#[test]
fn amend_message_and_staged_changes_match_git_on_branch_and_detached_head() {
    for detached in [false, true] {
        let oracle_dir = init_repo();
        let subject_dir = init_repo();
        let base = build_two_commit_history(oracle_dir.path());
        assert_eq!(build_two_commit_history(subject_dir.path()), base);
        if detached {
            git(
                oracle_dir.path(),
                &["checkout", "--quiet", "--detach", "HEAD"],
            );
            git(
                subject_dir.path(),
                &["checkout", "--quiet", "--detach", "HEAD"],
            );
        }

        fs::write(oracle_dir.path().join("h.txt"), b"three\n").unwrap();
        fs::write(subject_dir.path().join("h.txt"), b"three\n").unwrap();
        stage_all(oracle_dir.path());
        stage_all(subject_dir.path());

        let outcome = apply_with_options_with_hook(
            &repo(subject_dir.path()),
            AmendMessage::Message("amended\nsecond line"),
            CommitOptions::default(),
            |_| Ok(()),
        )
        .unwrap();

        assert_amend_matches_git(
            oracle_dir.path(),
            subject_dir.path(),
            &["commit", "--amend", "-m", "amended\nsecond line"],
            &[],
        );
        assert_eq!(
            outcome.commit_oid.to_hex(),
            rev_parse(subject_dir.path(), "HEAD")
        );
        let amended = commit_bytes(subject_dir.path(), "HEAD");
        assert!(amended.starts_with(format!("tree {}\n", outcome.tree_oid).as_bytes()));
        assert!(amended.windows(base.len()).any(|w| w == base.as_bytes()));
        assert!(amended.ends_with(b"\n\namended\nsecond line\n"));
        assert!(
            amended
                .windows(b"author A <a@e.invalid> 1700000000 +0000".len())
                .any(|w| w == b"author A <a@e.invalid> 1700000000 +0000")
        );

        if detached {
            let head = fs::read_to_string(subject_dir.path().join(".git/HEAD")).unwrap();
            assert_eq!(head.trim(), outcome.commit_oid.to_hex());
        } else {
            let leaf = fs::read_to_string(subject_dir.path().join(".git/refs/heads/main")).unwrap();
            assert_eq!(leaf.trim(), outcome.commit_oid.to_hex());
        }
    }
}

#[test]
fn amend_no_edit_preserves_original_headers_and_raw_message_bytes() {
    let oracle_dir = init_repo();
    let subject_dir = init_repo();
    build_two_commit_history(oracle_dir.path());
    build_two_commit_history(subject_dir.path());
    let tree = rev_parse(oracle_dir.path(), "HEAD^{tree}");
    let parent = rev_parse(oracle_dir.path(), "HEAD^");
    let data = crafted_commit(
        &tree,
        &parent,
        b"encoding ISO-8859-1\ncustomheader customvalue\n",
        b"k\xe9sz\n",
    );

    let oid = write_raw_commit(oracle_dir.path(), &data);
    assert_eq!(oid, write_raw_commit(subject_dir.path(), &data));
    for dir in [oracle_dir.path(), subject_dir.path()] {
        git(dir, &["update-ref", "refs/heads/main", &oid]);
        git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    }

    apply(&repo(subject_dir.path()), AmendMessage::NoEdit).unwrap();
    assert_amend_matches_git(
        oracle_dir.path(),
        subject_dir.path(),
        &[
            "-c",
            "i18n.commitEncoding=ISO-8859-1",
            "commit",
            "--amend",
            "--no-edit",
        ],
        &[],
    );
    let amended = commit_bytes(subject_dir.path(), "HEAD");
    assert!(
        amended
            .windows(b"encoding ISO-8859-1".len())
            .any(|w| w == b"encoding ISO-8859-1")
    );
    assert!(
        amended
            .windows(b"customheader customvalue".len())
            .any(|w| w == b"customheader customvalue")
    );
    assert!(amended.ends_with(b"\n\nk\xe9sz\n"));
}

#[test]
fn amend_with_message_drops_original_encoding_header_like_git() {
    let oracle_dir = init_repo();
    let subject_dir = init_repo();
    build_two_commit_history(oracle_dir.path());
    build_two_commit_history(subject_dir.path());
    let tree = rev_parse(oracle_dir.path(), "HEAD^{tree}");
    let parent = rev_parse(oracle_dir.path(), "HEAD^");
    let data = crafted_commit(
        &tree,
        &parent,
        b"encoding ISO-8859-1\ncustomheader customvalue\n",
        b"k\xe9sz\n",
    );
    let oid = write_raw_commit(oracle_dir.path(), &data);
    assert_eq!(oid, write_raw_commit(subject_dir.path(), &data));
    for dir in [oracle_dir.path(), subject_dir.path()] {
        git(dir, &["update-ref", "refs/heads/main", &oid]);
        git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    }

    apply(
        &repo(subject_dir.path()),
        AmendMessage::Message("fresh ascii"),
    )
    .unwrap();
    assert_amend_matches_git(
        oracle_dir.path(),
        subject_dir.path(),
        &["commit", "--amend", "-m", "fresh ascii"],
        &[],
    );
    let amended = commit_bytes(subject_dir.path(), "HEAD");
    assert!(!amended.windows(b"encoding".len()).any(|w| w == b"encoding"));
    assert!(amended.ends_with(b"\n\nfresh ascii\n"));
    assert!(
        amended
            .windows(b"customheader customvalue".len())
            .any(|w| w == b"customheader customvalue")
    );
}

#[test]
fn amend_root_and_merge_commits_keep_the_exact_parent_list() {
    // Root commit stays a root.
    let oracle_dir = init_repo();
    let subject_dir = init_repo();
    for dir in [oracle_dir.path(), subject_dir.path()] {
        fs::write(dir.join("f.txt"), b"root file\n").unwrap();
        git(dir, &["add", "f.txt"]);
        git(dir, &["commit", "--quiet", "-m", "root"]);
        fs::write(dir.join("g.txt"), b"more\n").unwrap();
        git(dir, &["add", "g.txt"]);
    }
    apply(
        &repo(subject_dir.path()),
        AmendMessage::Message("root amended"),
    )
    .unwrap();
    assert_amend_matches_git(
        oracle_dir.path(),
        subject_dir.path(),
        &["commit", "--amend", "-m", "root amended"],
        &[],
    );
    let root_commit = commit_bytes(subject_dir.path(), "HEAD");
    assert!(
        !root_commit
            .windows(b"parent ".len())
            .any(|window| window == b"parent ")
    );

    // Merge commit keeps both parents.
    let oracle_dir = init_repo();
    let subject_dir = init_repo();
    for dir in [oracle_dir.path(), subject_dir.path()] {
        fs::write(dir.join("base.txt"), b"base\n").unwrap();
        git(dir, &["add", "base.txt"]);
        git(dir, &["commit", "--quiet", "-m", "base"]);
        git(dir, &["checkout", "--quiet", "-b", "side"]);
        fs::write(dir.join("side.txt"), b"side\n").unwrap();
        git(dir, &["add", "side.txt"]);
        git(dir, &["commit", "--quiet", "-m", "side"]);
        git(dir, &["checkout", "--quiet", "main"]);
        git(
            dir,
            &["merge", "--quiet", "--no-ff", "side", "-m", "merge side"],
        );
    }
    assert_eq!(
        run_git(
            oracle_dir.path(),
            &["rev-list", "--parents", "-n", "1", "HEAD"],
            &[],
            None
        )
        .stdout,
        run_git(
            subject_dir.path(),
            &["rev-list", "--parents", "-n", "1", "HEAD"],
            &[],
            None
        )
        .stdout
    );
    apply(
        &repo(subject_dir.path()),
        AmendMessage::Message("merge amended"),
    )
    .unwrap();
    assert_amend_matches_git(
        oracle_dir.path(),
        subject_dir.path(),
        &["commit", "--amend", "-m", "merge amended"],
        &[],
    );
    let amended = commit_bytes(subject_dir.path(), "HEAD");
    assert_eq!(
        amended
            .windows(b"parent ".len())
            .filter(|window| *window == b"parent ")
            .count(),
        2
    );
}

#[test]
fn amend_refuses_unborn_signed_empty_ita_config_and_locks_before_mutation() {
    let dir = init_repo();
    let repository = repo(dir.path());

    // Unborn HEAD: nothing to amend, no branch created.
    let error = apply(&repository, AmendMessage::Message("anything")).unwrap_err();
    assert!(error.to_string().contains("nothing to amend"), "{error}");
    assert!(!dir.path().join(".git/refs/heads/main").exists());

    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    stage_all(dir.path());
    let base = commit_all(dir.path(), "base");
    fs::write(dir.path().join("g.txt"), b"two\n").unwrap();
    stage_all(dir.path());
    let second = commit_all(dir.path(), "second");

    let snapshot =
        |dir: &Path| -> (String, Vec<u8>) { (rev_parse(dir, "HEAD"), index_entries(dir)) };
    let before = snapshot(dir.path());

    // Amending a signed commit without signing drops the stale `gpgsig` header (Git behavior).
    let tree = rev_parse(dir.path(), "HEAD^{tree}");
    let signed = crafted_commit(
        &tree,
        &base.to_hex(),
        b"gpgsig -----BEGIN PGP SIGNATURE-----\n dummy\n -----END PGP SIGNATURE-----\n",
        b"signed\n",
    );
    let signed_oid = write_raw_commit(dir.path(), &signed);
    git(dir.path(), &["update-ref", "refs/heads/main", &signed_oid]);
    let amended = apply_with_options(
        &repo(dir.path()),
        AmendMessage::Message("resign"),
        options(SignRequest::NoSign),
    )
    .unwrap();
    assert!(
        !commit_bytes(dir.path(), "HEAD")
            .windows(6)
            .any(|w| w == b"gpgsig")
    );
    assert_ne!(amended.commit_oid.to_hex(), signed_oid);
    git(
        dir.path(),
        &["update-ref", "refs/heads/main", &second.to_hex()],
    );
    assert_eq!(snapshot(dir.path()), before);

    // Resulting tree equal to the first parent tree is refused (also for an already-empty commit).
    fs::remove_file(dir.path().join("g.txt")).unwrap();
    stage_all(dir.path());
    let error = apply(&repo(dir.path()), AmendMessage::Message("empty")).unwrap_err();
    assert!(error.to_string().contains("empty"), "{error}");
    git(dir.path(), &["reset", "--quiet", "--hard", "HEAD"]);
    assert_eq!(snapshot(dir.path()), before);
    git(
        dir.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "already empty"],
    );
    let error = apply(&repo(dir.path()), AmendMessage::NoEdit).unwrap_err();
    assert!(error.to_string().contains("empty"), "{error}");
    git(
        dir.path(),
        &["reset", "--quiet", "--hard", &second.to_hex()],
    );
    assert_eq!(snapshot(dir.path()), before);

    // Intent-to-add refused.
    fs::write(dir.path().join("ita.txt"), b"pending\n").unwrap();
    git(dir.path(), &["add", "-N", "ita.txt"]);
    let error = apply(&repo(dir.path()), AmendMessage::Message("with ita")).unwrap_err();
    assert!(error.to_string().contains("intent-to-add"), "{error}");
    git(dir.path(), &["reset", "--quiet", "--", "ita.txt"]);
    fs::remove_file(dir.path().join("ita.txt")).unwrap();

    // Executable hook refused.
    let hooks = dir.path().join(".git/hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("prepare-commit-msg");
    fs::write(&hook, b"#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    let error = apply(&repo(dir.path()), AmendMessage::Message("hooked")).unwrap_err();
    assert!(error.to_string().contains("prepare-commit-msg"), "{error}");
    fs::remove_file(&hook).unwrap();

    // Signing and encoding config refusals.
    git(dir.path(), &["config", "commit.gpgSign", "true"]);
    let error = apply(&repo(dir.path()), AmendMessage::Message("signed by config")).unwrap_err();
    assert!(error.to_string().contains("gpgSign"), "{error}");
    git(dir.path(), &["config", "--unset", "commit.gpgSign"]);
    git(dir.path(), &["config", "i18n.commitEncoding", "latin1"]);
    let error = apply(&repo(dir.path()), AmendMessage::Message("latin1")).unwrap_err();
    assert!(error.to_string().contains("commitEncoding"), "{error}");
    git(dir.path(), &["config", "--unset", "i18n.commitEncoding"]);

    // Foreign ref lock refused before mutation.
    let lock = dir.path().join(".git/refs/heads/main.lock");
    fs::write(&lock, b"foreign\n").unwrap();
    let error = apply(&repo(dir.path()), AmendMessage::Message("locked")).unwrap_err();
    assert!(error.to_string().contains("lock"), "{error}");
    fs::remove_file(&lock).unwrap();

    // In-progress Git operation refused by repository discovery.
    fs::write(
        dir.path().join(".git/MERGE_HEAD"),
        format!("{second}\n").as_bytes(),
    )
    .unwrap();
    let Err(error) = LocalRepository::discover(dir.path()) else {
        panic!("in-progress repository must be refused")
    };
    assert!(error.to_string().contains("in-progress"), "{error}");
    fs::remove_file(dir.path().join(".git/MERGE_HEAD")).unwrap();

    assert_eq!(snapshot(dir.path()), before);
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn amend_keeps_byte_unsafe_paths_modes_and_symlinks_from_the_index() {
    let oracle_dir = init_repo();
    let subject_dir = init_repo();
    for dir in [oracle_dir.path(), subject_dir.path()] {
        fs::write(dir.join("base.txt"), b"base\n").unwrap();
        git(dir, &["add", "base.txt"]);
        git(dir, &["commit", "--quiet", "-m", "base"]);

        let non_utf8 = OsString::from_vec(vec![b'w', b'e', b'i', b'r', b'd', 0xff]);
        fs::write(dir.join(&non_utf8), b"bytes\n").unwrap();
        fs::write(dir.join("space tab\nnewline"), b"odd\n").unwrap();
        fs::write(dir.join("-leading"), b"dash\n").unwrap();
        let executable = dir.join("exec.sh");
        fs::write(&executable, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        symlink("base.txt", dir.join("link")).unwrap();
    }
    stage_all(subject_dir.path());
    git(oracle_dir.path(), &["add", "--all"]);
    assert_eq!(
        index_entries(oracle_dir.path()),
        index_entries(subject_dir.path())
    );

    apply(
        &repo(subject_dir.path()),
        AmendMessage::Message("byte-safe amend"),
    )
    .unwrap();
    assert_amend_matches_git(
        oracle_dir.path(),
        subject_dir.path(),
        &["commit", "--amend", "-m", "byte-safe amend"],
        &[],
    );
    let tree = head_tree(subject_dir.path());
    assert!(
        tree.entries
            .iter()
            .any(|entry| entry.name.as_slice() == b"exec.sh"
                && entry.mode == git2_core::object::TreeMode::Executable)
    );
    assert!(
        tree.entries
            .iter()
            .any(|entry| entry.name.as_slice() == b"link"
                && entry.mode == git2_core::object::TreeMode::Symlink)
    );
    assert!(
        tree.entries
            .iter()
            .any(|entry| entry.name.as_slice() == [b'w', b'e', b'i', b'r', b'd', 0xff])
    );
}

#[test]
fn amend_failpoints_recover_and_rollback_cleanly() {
    let cases: [(Failpoint, &str); 8] = [
        (Failpoint::BeforePendingWrite, "clean"),
        (Failpoint::AfterPrepare, "rollback"),
        (Failpoint::BeforeAction(0), "recover"),
        (Failpoint::AfterAction(0), "recover"),
        (Failpoint::BeforeFinalize, "recover"),
        (Failpoint::AfterOperationWrite, "recover"),
        (Failpoint::AfterHeadSelection, "recover"),
        (Failpoint::BeforePendingCleanup, "recover"),
    ];
    for (failpoint, strategy) in cases {
        let dir = init_repo();
        fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
        stage_all(dir.path());
        commit_all(dir.path(), "base");
        fs::write(dir.path().join("g.txt"), b"two\n").unwrap();
        stage_all(dir.path());
        let before = rev_parse(dir.path(), "HEAD");

        let error = apply_with_options_with_hook(
            &repo(dir.path()),
            AmendMessage::Message("crash"),
            CommitOptions::default(),
            |fp| {
                if fp == failpoint {
                    Err(Error::Io(std::io::Error::other("injected amend failure")))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("injected amend failure"),
            "{error}"
        );

        let recovery_repo = RecoveryRepository::open(dir.path()).unwrap();
        match strategy {
            "clean" => {
                assert_eq!(recover(&recovery_repo).unwrap(), RecoveryOutcome::Clean);
                assert_eq!(rev_parse(dir.path(), "HEAD"), before);
            }
            "rollback" => {
                let summary = git2_core::transaction::pending(&recovery_repo)
                    .unwrap()
                    .expect("prepared pending transaction");
                assert_eq!(
                    rollback(&recovery_repo).unwrap(),
                    RecoveryOutcome::RolledBack {
                        before_view: summary.before_view
                    }
                );
                assert_eq!(rev_parse(dir.path(), "HEAD"), before);
            }
            _ => {
                assert!(matches!(
                    recover(&recovery_repo).unwrap(),
                    RecoveryOutcome::Finalized { .. }
                ));
                assert_ne!(rev_parse(dir.path(), "HEAD"), before);
                let amended = commit_bytes(dir.path(), "HEAD");
                assert!(amended.ends_with(b"\n\ncrash\n"));
            }
        }
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn undo_restores_pre_amend_commit_after_gc_and_redo_returns_amendment() {
    let dir = init_repo();
    fs::write(dir.path().join("f.txt"), b"one\n").unwrap();
    stage_all(dir.path());
    commit_all(dir.path(), "base");
    fs::write(dir.path().join("g.txt"), b"two\n").unwrap();
    stage_all(dir.path());
    let old = commit_all(dir.path(), "second");

    fs::write(dir.path().join("h.txt"), b"three\n").unwrap();
    stage_all(dir.path());
    // The pre-operation view includes the staged `h.txt`, which undo must restore byte-for-byte.
    let index_before = index_entries(dir.path());
    let old_bytes = commit_bytes(dir.path(), "HEAD");
    let outcome = apply(&repo(dir.path()), AmendMessage::Message("amended")).unwrap();
    assert_ne!(outcome.commit_oid, old);

    // Pre-amend commit and tree stay readable from private retention after Git prunes them.
    // Reflogs now keep the pre-amend OID reachable, so expire them first to model a genuine
    // pruning of Git's ordinary reachability roots.
    git(dir.path(), &["reflog", "expire", "--expire=now", "--all"]);
    git(
        dir.path(),
        &["-c", "gc.packRefs=false", "gc", "--prune=now", "--quiet"],
    );
    assert!(!git_object_exists(dir.path(), &old.to_hex()));

    undo::apply(&repo(dir.path())).unwrap();
    assert_eq!(rev_parse(dir.path(), "HEAD"), old.to_hex());
    assert_eq!(commit_bytes(dir.path(), "HEAD"), old_bytes);
    assert_eq!(index_entries(dir.path()), index_before);
    assert_eq!(fs::read(dir.path().join("h.txt")).unwrap(), b"three\n");

    // Undo of the undo (redo) returns the exact amended commit.
    undo::apply(&repo(dir.path())).unwrap();
    assert_eq!(rev_parse(dir.path(), "HEAD"), outcome.commit_oid.to_hex());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}
