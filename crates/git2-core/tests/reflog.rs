#![cfg(unix)]

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::amend::{self, AmendMessage};
use git2_core::branch;
use git2_core::commit::{self, CommitOptions};
use git2_core::object::Signature;
use git2_core::recovery::RecoveryStore;
use git2_core::redo;
use git2_core::reflog;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::reset::{self, ResetMode};
use git2_core::restore;
use git2_core::stage;
use git2_core::switch::{self, SwitchTarget};
use git2_core::tag;
use git2_core::transaction::{self, Failpoint, RecoveryOutcome, RecoveryRepository};
use git2_core::undo;

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .output()
        .expect("git must be installed for differential tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo(with_reflogs: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "C O Mitter"]);
    git(
        dir.path(),
        &["config", "user.email", "committer@example.invalid"],
    );
    if !with_reflogs {
        git(dir.path(), &["config", "core.logAllRefUpdates", "false"]);
    }
    dir
}

fn adopt(path: &Path) -> LocalRepository {
    let repo = LocalRepository::discover(path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    repo
}

fn stage_all(path: &Path, repo: &LocalRepository) {
    stage::apply(repo, path, true, &[]).unwrap();
}

fn commit_all(path: &Path, repo: &LocalRepository, message: &str) -> String {
    stage_all(path, repo);
    commit::apply(repo, message).unwrap().commit_oid.to_hex()
}

/// Extract `(old, new, message)` fields, ignoring the volatile ident/timestamp field.
fn reflog_fields(path: &Path) -> Vec<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let bytes = fs::read(path).unwrap_or_default();
    bytes
        .split(|&byte| byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            let mut fields = line.splitn(3, |&byte| byte == b' ');
            let old = fields.next().unwrap().to_vec();
            let new = fields.next().unwrap().to_vec();
            let tail = fields.next().expect("reflog ident field");
            assert!(
                tail.contains(&b'\t')
                    && tail.windows(2).any(|window| window == b" <")
                    && tail.windows(2).any(|window| window == b"> "),
                "invalid reflog ident: {}",
                String::from_utf8_lossy(tail)
            );
            let message = tail
                .splitn(2, |&byte| byte == b'\t')
                .nth(1)
                .unwrap()
                .to_vec();
            assert!(!message.contains(&b'\n') && !message.contains(&0));
            (old, new, message)
        })
        .collect()
}

fn log_files(root: &Path) -> Vec<PathBuf> {
    let logs = root.join(".git/logs");
    let mut out = Vec::new();
    if logs.exists() {
        let mut pending = vec![logs];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    out.push(path);
                }
            }
        }
    }
    out.sort();
    out
}

#[test]
#[allow(clippy::too_many_lines)]
fn native_mutation_reflog_messages_match_git_differentially() {
    let oracle = init_repo(true);
    let native = init_repo(true);
    for dir in [oracle.path(), native.path()] {
        fs::write(dir.join("base.txt"), b"base\n").unwrap();
        git(dir, &["add", "base.txt"]);
        git(dir, &["commit", "--quiet", "-m", "initial subject"]);
    }
    let repo = adopt(native.path());

    // initial commit -> second commit -> amend -> reset -> branch create/rename/delete
    // -> switch -c -> detached switch.
    fs::write(oracle.path().join("one.txt"), b"one\n").unwrap();
    fs::write(native.path().join("one.txt"), b"one\n").unwrap();
    git(oracle.path(), &["add", "one.txt"]);
    git(oracle.path(), &["commit", "-q", "-m", "second subject"]);
    commit_all(native.path(), &repo, "second subject\n\nbody line");

    git(
        oracle.path(),
        &["commit", "--amend", "-q", "-m", "amended subject"],
    );
    amend::apply(&repo, AmendMessage::Message("amended subject")).unwrap();

    git(oracle.path(), &["reset", "-q", "--soft", "HEAD~1"]);
    reset::apply(&repo, ResetMode::Soft, "HEAD~1").unwrap();

    git(oracle.path(), &["branch", "feature"]);
    branch::create(&repo, "feature", None).unwrap();
    git(oracle.path(), &["branch", "-m", "feature", "renamed"]);
    branch::rename(&repo, Some("feature"), "renamed").unwrap();

    git(oracle.path(), &["switch", "-q", "-c", "topic"]);
    switch::apply(
        &repo,
        &SwitchTarget::Create {
            name: "topic".to_owned(),
            start_point: None,
            force: false,
        },
    )
    .unwrap();

    git(oracle.path(), &["switch", "-q", "--detach", "HEAD"]);
    switch::apply(
        &repo,
        &SwitchTarget::Detach {
            commit: Some("HEAD".to_owned()),
        },
    )
    .unwrap();

    git(oracle.path(), &["branch", "-D", "renamed"]);
    branch::delete(&repo, "renamed", true).unwrap();

    // Commit OIDs differ because each repo has its own clock; compare the reflog messages and
    // per-line ordering byte-for-byte (the CLI differential test pins dates and compares the
    // complete line bytes).
    for relative in [
        PathBuf::from(".git/logs/HEAD"),
        PathBuf::from(".git/logs/refs/heads/main"),
        PathBuf::from(".git/logs/refs/heads/renamed"),
        PathBuf::from(".git/logs/refs/heads/topic"),
    ] {
        let oracle_messages: Vec<_> = reflog_fields(&oracle.path().join(&relative))
            .into_iter()
            .map(|(_, _, message)| message)
            .collect();
        let native_fields = reflog_fields(&native.path().join(&relative));
        let native_messages: Vec<_> = native_fields
            .iter()
            .map(|(_, _, message)| message.clone())
            .collect();
        assert_eq!(
            oracle_messages,
            native_messages,
            "reflog differs: {}",
            relative.display()
        );
        for (index, (old, new, _)) in native_fields.iter().enumerate() {
            if index == 0 {
                assert!(old.iter().all(|&byte| byte == b'0'));
            } else {
                assert_eq!(old, &native_fields[index - 1].1);
            }
            assert_eq!(new.len(), 40);
        }
    }
    let head_fields = reflog_fields(&native.path().join(".git/logs/HEAD"));
    let messages: Vec<_> = head_fields
        .iter()
        .map(|(_, _, message)| String::from_utf8_lossy(message).into_owned())
        .collect();
    assert!(messages[0].starts_with("commit (initial): "));
    assert!(messages.iter().any(|m| m == "commit: second subject"));
    assert!(
        messages
            .iter()
            .any(|m| m == "commit (amend): amended subject")
    );
    assert!(messages.iter().any(|m| m == "reset: moving to HEAD~1"));
    assert!(
        messages
            .iter()
            .any(|m| m == "checkout: moving from main to topic")
    );
    assert!(
        messages
            .iter()
            .any(|m| m == "checkout: moving from topic to HEAD")
    );
    assert_eq!(head_fields[1].0, head_fields[0].1);
    assert_eq!(head_fields[1].0, head_fields[0].1);

    git(native.path(), &["reflog", "show"]);
    git(native.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn switch_force_and_tag_delete_match_git_reflog_lifecycle() {
    let dir = init_repo(true);
    fs::write(dir.path().join("a.txt"), b"a\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "seed"]);
    let repo = adopt(dir.path());
    branch::create(&repo, "feature", None).unwrap();
    switch::apply(
        &repo,
        &SwitchTarget::Create {
            name: "feature".to_owned(),
            start_point: Some("HEAD".to_owned()),
            force: true,
        },
    )
    .unwrap();
    let branch_log = reflog_fields(&dir.path().join(".git/logs/refs/heads/feature"));
    assert_eq!(
        String::from_utf8_lossy(&branch_log.last().unwrap().2),
        "branch: Reset to HEAD"
    );

    git(dir.path(), &["config", "core.logAllRefUpdates", "always"]);
    // The core caches its config snapshot, so rediscover after changing the policy.
    let repo = LocalRepository::discover(dir.path()).unwrap();
    tag::create_lightweight(&repo, "v1", None).unwrap();
    assert!(dir.path().join(".git/logs/refs/tags/v1").is_file());
    tag::delete(&repo, "v1").unwrap();
    assert!(!dir.path().join(".git/logs/refs/tags/v1").exists());
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn log_all_ref_updates_false_only_appends_existing_logs() {
    let dir = init_repo(false);
    // A repository created with logging disabled has no reflogs at all.
    let repo = adopt(dir.path());
    fs::write(dir.path().join("a.txt"), b"a\n").unwrap();
    commit_all(dir.path(), &repo, "no logs");
    branch::create(&repo, "silent", None).unwrap();
    tag::create_lightweight(&repo, "v0", None).unwrap();
    assert!(
        log_files(dir.path()).is_empty(),
        "logAllRefUpdates=false wrote reflogs"
    );

    // Existing logs are still appended to when the policy is false.
    let enabled = init_repo(true);
    fs::write(enabled.path().join("a.txt"), b"a\n").unwrap();
    git(enabled.path(), &["add", "a.txt"]);
    git(enabled.path(), &["commit", "-q", "-m", "seeded"]);
    git(
        enabled.path(),
        &["config", "core.logAllRefUpdates", "false"],
    );
    let repo = adopt(enabled.path());
    let head_before = fs::read(enabled.path().join(".git/logs/HEAD")).unwrap();
    let branch_before = fs::read(enabled.path().join(".git/logs/refs/heads/main")).unwrap();
    fs::write(enabled.path().join("b.txt"), b"b\n").unwrap();
    commit_all(enabled.path(), &repo, "append only");
    let head_after = fs::read(enabled.path().join(".git/logs/HEAD")).unwrap();
    let branch_after = fs::read(enabled.path().join(".git/logs/refs/heads/main")).unwrap();
    assert!(head_after.starts_with(&head_before));
    assert!(branch_after.starts_with(&branch_before));
    assert_eq!(count_lines(&head_after) - count_lines(&head_before), 1);
    assert_eq!(count_lines(&branch_after) - count_lines(&branch_before), 1);
    assert!(head_after.ends_with(b"\tcommit: append only\n"));
    assert!(branch_after.ends_with(b"\tcommit: append only\n"));
}

#[test]
fn tag_reflog_follows_log_all_ref_updates_always() {
    let dir = init_repo(false);
    fs::write(dir.path().join("a.txt"), b"a\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "tag target"]);
    git(dir.path(), &["config", "core.logAllRefUpdates", "always"]);
    let repo = adopt(dir.path());
    tag::create_lightweight(&repo, "v1", None).unwrap();
    tag::create_annotated(&repo, "v2", "annotated message", None).unwrap();
    for name in ["v1", "v2"] {
        let log = fs::read(dir.path().join(format!(".git/logs/refs/tags/{name}"))).unwrap();
        let fields = reflog_fields(&dir.path().join(format!(".git/logs/refs/tags/{name}")));
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].0, vec![b'0'; 40]);
        let message = String::from_utf8_lossy(&fields[0].2).into_owned();
        assert!(
            message.starts_with("tag: tagging ") && message.contains(" (tag target, "),
            "{message}"
        );
        assert!(log.ends_with(b"\n"));
    }
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn undo_redo_and_restore_append_git2_reflog_lines() {
    let dir = init_repo(true);
    fs::write(dir.path().join("a.txt"), b"a\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "seed"]);
    let repo = adopt(dir.path());
    let baseline = adopt_baseline(&dir);
    fs::write(dir.path().join("b.txt"), b"b\n").unwrap();
    stage_all(dir.path(), &repo);
    let index_before = fs::read(dir.path().join(".git/index")).unwrap();
    let head_before = fs::read(dir.path().join(".git/HEAD")).unwrap();
    commit::apply(&repo, "to undo").unwrap();

    let before_undo = reflog_fields(&dir.path().join(".git/logs/HEAD"));
    undo::apply(&repo).unwrap();
    assert_eq!(
        fs::read(dir.path().join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(fs::read(dir.path().join(".git/HEAD")).unwrap(), head_before);
    let after_undo = reflog_fields(&dir.path().join(".git/logs/HEAD"));
    assert_eq!(after_undo.len(), before_undo.len() + 1);
    assert!(after_undo.last().unwrap().2.starts_with(b"git2: undo "));
    assert_eq!(
        after_undo.last().unwrap().2.len(),
        b"git2: undo ".len() + 12
    );

    redo::apply(&repo).unwrap();
    let after_redo = reflog_fields(&dir.path().join(".git/logs/HEAD"));
    assert_eq!(after_redo.len(), after_undo.len() + 1);
    assert!(after_redo.last().unwrap().2.starts_with(b"git2: redo "));

    restore::apply(&repo, baseline).unwrap();
    let after_restore = reflog_fields(&dir.path().join(".git/logs/HEAD"));
    assert_eq!(after_restore.len(), after_redo.len() + 1);
    assert!(
        after_restore
            .last()
            .unwrap()
            .2
            .starts_with(b"git2: restore ")
    );
    assert_eq!(
        after_restore.last().unwrap().2.len(),
        b"git2: restore ".len() + 12
    );

    // Appended entries remain readable as ordinary Git reflog history.
    let reflog_output = git(dir.path(), &["reflog", "show"]);
    let reflog = String::from_utf8_lossy(&reflog_output.stdout);
    assert!(reflog.contains("git2: undo "));
    assert!(reflog.contains("git2: redo "));
    assert!(reflog.contains("git2: restore "));
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

fn adopt_baseline(dir: &tempfile::TempDir) -> git2_core::recovery::ContentId {
    let store = RecoveryStore::open(dir.path().join(".git")).unwrap();
    store.current_view().unwrap()
}

#[test]
fn reflog_appends_are_idempotent_across_failpoint_recovery() {
    for failpoint in [
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::AfterAction(1),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
    ] {
        let dir = init_repo(true);
        fs::write(dir.path().join("a.txt"), b"a\n").unwrap();
        git(dir.path(), &["add", "a.txt"]);
        git(dir.path(), &["commit", "-q", "-m", "seed"]);
        let repo = adopt(dir.path());
        let head_before = fs::read(dir.path().join(".git/logs/HEAD")).unwrap();
        let branch_before = fs::read(dir.path().join(".git/logs/refs/heads/main")).unwrap();
        fs::write(dir.path().join("b.txt"), b"b\n").unwrap();
        stage_all(dir.path(), &repo);

        let failure = commit::apply_with_options_with_hook(
            &repo,
            "crash commit",
            CommitOptions::default(),
            |fp| {
                if fp == failpoint {
                    Err(Error::Io(std::io::Error::other("injected reflog failure")))
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
        assert!(failure.to_string().contains("injected reflog failure"));

        let recovery_repo = RecoveryRepository::open(dir.path()).unwrap();
        transaction::recover(&recovery_repo).unwrap();
        let head_after = fs::read(dir.path().join(".git/logs/HEAD")).unwrap();
        let branch_after = fs::read(dir.path().join(".git/logs/refs/heads/main")).unwrap();
        assert!(head_after.starts_with(&head_before));
        assert!(branch_after.starts_with(&branch_before));
        assert_eq!(
            count_lines(&head_after) - count_lines(&head_before),
            1,
            "{failpoint:?}"
        );
        assert_eq!(
            count_lines(&branch_after) - count_lines(&branch_before),
            1,
            "{failpoint:?}"
        );
        assert!(head_after.ends_with(b"\tcommit: crash commit\n"));
        git(dir.path(), &["reflog", "show"]);
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn rollback_keeps_appended_reflog_history() {
    let dir = init_repo(true);
    fs::write(dir.path().join("a.txt"), b"a\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "seed"]);
    let repo = adopt(dir.path());
    let head_before = fs::read(dir.path().join(".git/logs/HEAD")).unwrap();
    let branch_before = fs::read(dir.path().join(".git/logs/refs/heads/main")).unwrap();
    let oid_before = String::from_utf8(git(dir.path(), &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    fs::write(dir.path().join("b.txt"), b"b\n").unwrap();
    stage_all(dir.path(), &repo);
    let failure = commit::apply_with_options_with_hook(
        &repo,
        "rolled back",
        CommitOptions::default(),
        |fp| {
            if fp == Failpoint::BeforeFinalize {
                Err(Error::Io(std::io::Error::other("injected")))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(failure.to_string().contains("injected"));
    let recovery_repo = RecoveryRepository::open(dir.path()).unwrap();
    assert!(matches!(
        transaction::rollback(&recovery_repo).unwrap(),
        RecoveryOutcome::RolledBack { .. }
    ));
    assert_eq!(
        String::from_utf8(git(dir.path(), &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim(),
        oid_before
    );
    // Both reflog appends happen before the failpoint; rollback restores refs but keeps the
    // appended lines because reflogs are append-only history.
    for (before, path) in [
        (&head_before, ".git/logs/HEAD"),
        (&branch_before, ".git/logs/refs/heads/main"),
    ] {
        let after = fs::read(dir.path().join(path)).unwrap();
        assert!(after.starts_with(before), "{path}");
        assert_eq!(count_lines(&after) - count_lines(before), 1, "{path}");
        assert!(after.ends_with(b"\tcommit: rolled back\n"), "{path}");
    }
}

#[test]
fn reflog_line_preserves_byte_subject_and_validation() {
    let identity = Signature {
        name: "A U Thor".into(),
        email: "author@example.invalid".into(),
        timestamp: 1_700_000_111,
        timezone_offset_minutes: 330,
    };
    let line = reflog::format_line(
        reflog::zero_oid(),
        git2_core::object::GitOid::from_bytes([0x11; 20]),
        &identity,
        b"tab\tand - dash",
    )
    .unwrap();
    assert_eq!(
        line.as_slice(),
        b"0000000000000000000000000000000000000000 \
          1111111111111111111111111111111111111111 \
          A U Thor <author@example.invalid> 1700000111 +0530\ttab\tand - dash\n"
    );
    assert!(reflog::format_line(reflog::zero_oid(), reflog::zero_oid(), &identity, b"").is_err());
    assert!(
        reflog::format_line(reflog::zero_oid(), reflog::zero_oid(), &identity, b"a\nb").is_err()
    );
    assert!(
        reflog::format_line(reflog::zero_oid(), reflog::zero_oid(), &identity, b"a\0b").is_err()
    );
    assert_eq!(
        reflog::subject(b"first line\nsecond\n").as_slice(),
        b"first line"
    );
}

#[test]
fn repeated_identical_reset_lines_are_appended_like_git() {
    let dir = init_repo(true);
    fs::write(dir.path().join("a.txt"), b"a\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "seed"]);
    let repo = adopt(dir.path());
    let log_path = dir.path().join(".git/logs/HEAD");
    let baseline = fs::read(&log_path).unwrap();

    // Two quick resets resolve the same committer identity. Retry until two consecutive
    // appended lines are byte-identical (a second boundary can separate the first pair); every
    // reset must append its own line, exactly as ordinary Git does.
    let mut previous = Vec::new();
    let mut appended = 0;
    let mut saw_identical_pair = false;
    for _ in 0..10 {
        let before = fs::read(&log_path).unwrap();
        reset::apply(&repo, ResetMode::Soft, "HEAD").unwrap();
        let after = fs::read(&log_path).unwrap();
        let added = after[before.len()..].to_vec();
        assert!(!added.is_empty(), "reset did not append a reflog line");
        appended += 1;
        if added == previous {
            saw_identical_pair = true;
            break;
        }
        previous = added;
    }
    assert!(
        saw_identical_pair,
        "could not obtain two byte-identical reset reflog lines"
    );
    let after = fs::read(&log_path).unwrap();
    assert!(after.starts_with(&baseline));
    assert_eq!(count_lines(&after) - count_lines(&baseline), appended);
    git(dir.path(), &["reflog", "show"]);
}

#[test]
fn replay_repairs_short_torn_reflog_fragments() {
    // A crash during a reflog append can leave fewer than 81 bytes on disk. A replay must
    // complete a fragment that is a prefix of the line, and must start a fresh line for any
    // other fragment, instead of gluing the new line onto an unparseable tail.
    let oracle = init_repo(true);
    fs::write(oracle.path().join("a.txt"), b"a\n").unwrap();
    git(oracle.path(), &["add", "a.txt"]);
    git(oracle.path(), &["commit", "-q", "-m", "seed"]);
    for _ in 0..2 {
        git(oracle.path(), &["reset", "--soft", "HEAD"]);
    }
    let git_lines = count_lines(&fs::read(oracle.path().join(".git/logs/HEAD")).unwrap());

    for fragment_kind in ["zeros", "hex-prefix"] {
        let dir = init_repo(true);
        fs::write(dir.path().join("a.txt"), b"a\n").unwrap();
        git(dir.path(), &["add", "a.txt"]);
        git(dir.path(), &["commit", "-q", "-m", "seed"]);
        let repo = adopt(dir.path());
        let head_path = dir.path().join(".git/logs/HEAD");
        let branch_path = dir.path().join(".git/logs/refs/heads/main");
        let head_before = fs::read(&head_path).unwrap();
        let branch_before = fs::read(&branch_path).unwrap();
        fs::write(dir.path().join("b.txt"), b"b\n").unwrap();
        stage_all(dir.path(), &repo);

        // Crash before the first action: the pending plan still contains the reflog appends.
        let failed = commit::apply_with_options_with_hook(
            &repo,
            "crash commit",
            CommitOptions::default(),
            |fp| {
                if fp == Failpoint::BeforeAction(0) {
                    Err(Error::Io(std::io::Error::other("injected")))
                } else {
                    Ok(())
                }
            },
        );
        assert!(failed.is_err());

        let seed_oid = String::from_utf8(git(dir.path(), &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .as_bytes()
            .to_vec();
        let fragment: Vec<u8> = match fragment_kind {
            "zeros" => vec![b'0'; 39],
            // A strict prefix of the line that the pending action will append.
            _ => seed_oid[..20].to_vec(),
        };
        for path in [&head_path, &branch_path] {
            let mut file = fs::OpenOptions::new().append(true).open(path).unwrap();
            file.write_all(&fragment).unwrap();
        }

        transaction::recover(&RecoveryRepository::open(dir.path()).unwrap()).unwrap();

        for (before, path) in [(&head_before, &head_path), (&branch_before, &branch_path)] {
            let after = fs::read(path).unwrap();
            assert!(after.starts_with(before), "{fragment_kind}: {path:?}");
            assert_eq!(
                count_lines(&after) - count_lines(before),
                1,
                "{fragment_kind}: {path:?}: {}",
                String::from_utf8_lossy(&after[before.len()..])
            );
            let added = &after[before.len()..];
            assert!(
                added.starts_with(&seed_oid),
                "{fragment_kind}: {path:?}: added={}",
                String::from_utf8_lossy(added)
            );
            assert!(added.ends_with(b"\tcommit: crash commit\n"));
        }
        let output = git(dir.path(), &["reflog", "show"]);
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("commit: crash commit"),
            "{fragment_kind}: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
    // The control proves each reflog receives exactly one entry per reset in ordinary Git.
    assert_eq!(git_lines, 3);
}

fn count_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    bytes.split(|&byte| byte == b'\n').count() - usize::from(bytes.ends_with(b"\n"))
}
