use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::object::{GitOid, ObjectKind};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::stash::{self, StashOptions};
use git2_core::store::ObjectStore;
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::undo;

const AUTHOR_DATE: &str = "1700000100 +0200";
const COMMITTER_DATE: &str = "1700000200 -0500";

fn run_git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_AUTHOR_DATE", AUTHOR_DATE)
        .env("GIT_COMMITTER_DATE", COMMITTER_DATE)
        .output()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = run_git(dir, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_text(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args))
        .unwrap()
        .trim_end()
        .to_owned()
}

fn init_repo(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "--quiet", "-b", "main"]);
    // Background maintenance removes its lock file while a test copies the repository.
    git(dir, &["config", "maintenance.auto", "false"]);
    git(dir, &["config", "user.name", "A U Thor"]);
    git(dir, &["config", "user.email", "author@example.invalid"]);
    fs::write(dir.join("a.txt"), b"base\n").unwrap();
    git(dir, &["add", "a.txt"]);
    git(dir, &["commit", "--quiet", "-m", "initial commit"]);
}

fn adopt(dir: &Path) {
    let repo = LocalRepository::discover(dir).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
}

fn repo(dir: &Path) -> LocalRepository {
    LocalRepository::discover(dir).unwrap()
}

fn stash_log(dir: &Path) -> Vec<u8> {
    fs::read(dir.join(".git/logs/refs/stash")).unwrap_or_default()
}

fn set_stash_log(dir: &Path, bytes: &[u8]) {
    let path = dir.join(".git/logs/refs/stash");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

fn cat_commit(dir: &Path, revision: &str) -> Vec<u8> {
    git(dir, &["cat-file", "-p", revision])
}

fn status_z(dir: &Path) -> Vec<u8> {
    git(dir, &["status", "--porcelain=v1", "-z"])
}

fn ls_files_z(dir: &Path) -> Vec<u8> {
    git(dir, &["ls-files", "--stage", "-z"])
}

fn fsck(dir: &Path) {
    git(dir, &["fsck", "--full", "--strict"]);
}

/// Make two identical repositories with staged, unstaged, and untracked changes.
fn prepare_pair(root: &Path) -> (PathBuf, PathBuf) {
    let git_dir = root.join("git");
    let core_dir = root.join("core");
    for dir in [&git_dir, &core_dir] {
        init_repo(dir);
        adopt(dir);
        fs::write(dir.join("a.txt"), b"staged\n").unwrap();
        fs::write(dir.join("new.txt"), b"new staged\n").unwrap();
        git(dir, &["add", "a.txt", "new.txt"]);
        fs::write(dir.join("a.txt"), b"worktree\n").unwrap();
        fs::write(dir.join("untracked.txt"), b"untracked\n").unwrap();
    }
    (git_dir, core_dir)
}

fn identity_from_commit(bytes: &[u8], header: &str) -> (String, String, String) {
    let prefix = format!("{header} ");
    let line = bytes
        .split(|&byte| byte == b'\n')
        .find(|line| line.starts_with(prefix.as_bytes()))
        .unwrap();
    let value = &line[prefix.len()..];
    let email_end = value.iter().rposition(|&byte| byte == b'>').unwrap();
    let email_start = value[..email_end]
        .iter()
        .rposition(|&byte| byte == b'<')
        .unwrap();
    let name = String::from_utf8(value[..email_start].to_vec())
        .unwrap()
        .trim_end()
        .to_owned();
    let email = String::from_utf8(value[email_start + 1..email_end].to_vec()).unwrap();
    let date = String::from_utf8(value[email_end + 1..].to_vec())
        .unwrap()
        .trim()
        .to_owned();
    (name, email, date)
}

/// Run Git with the same identity and timestamps git2 used, so commit and reflog bytes match.
fn git_pinned(dir: &Path, args: &[&str], author_date: &str, committer_date: &str) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "A U Thor")
        .env("GIT_COMMITTER_EMAIL", "author@example.invalid")
        .env("GIT_AUTHOR_DATE", author_date)
        .env("GIT_COMMITTER_DATE", committer_date)
        .output()
        .unwrap()
}

fn git_pinned_ok(dir: &Path, args: &[&str], author_date: &str, committer_date: &str) -> Vec<u8> {
    let output = git_pinned(dir, args, author_date, committer_date);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

/// Create the same stash in both repositories, pinning Git's reflog line to git2's bytes.
fn push_both(git_dir: &Path, core_dir: &Path, include_untracked: bool, message: Option<&str>) {
    let options = StashOptions {
        include_untracked,
        message: message.map(str::to_owned),
    };
    stash::push(&repo(core_dir), &options).unwrap().unwrap();
    let commit_bytes = cat_commit(core_dir, "refs/stash");
    let (_, _, author_date) = identity_from_commit(&commit_bytes, "author");
    let (_, _, committer_date) = identity_from_commit(&commit_bytes, "committer");
    let mut args = vec!["stash", "push"];
    if include_untracked {
        args.push("-u");
    }
    if let Some(message) = message {
        args.extend_from_slice(&["-m", message]);
    }
    git_pinned_ok(git_dir, &args, &author_date, &committer_date);
}

#[test]
fn push_matches_git_object_bytes_reflog_and_clean_state() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());

    let options = StashOptions {
        include_untracked: true,
        message: Some("a message".to_owned()),
    };
    let outcome = stash::push(&repo(&core_dir), &options).unwrap().unwrap();
    let core_w = cat_commit(&core_dir, "refs/stash");
    let (author, author_email, author_date) = identity_from_commit(&core_w, "author");
    let (committer, committer_email, committer_date) = identity_from_commit(&core_w, "committer");

    let mut command = Command::new("git");
    command
        .args(["stash", "push", "-u", "-m", "a message"])
        .current_dir(&git_dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", &author)
        .env("GIT_AUTHOR_EMAIL", &author_email)
        .env("GIT_AUTHOR_DATE", &author_date)
        .env("GIT_COMMITTER_NAME", &committer)
        .env("GIT_COMMITTER_EMAIL", &committer_email)
        .env("GIT_COMMITTER_DATE", &committer_date);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    for revision in ["refs/stash", "refs/stash^2", "refs/stash^3"] {
        assert_eq!(
            cat_commit(&git_dir, revision),
            cat_commit(&core_dir, revision),
            "{revision} bytes differ"
        );
    }
    assert_eq!(
        git_text(&git_dir, &["rev-parse", "refs/stash"]),
        outcome.commit.to_string()
    );
    assert_eq!(
        String::from_utf8(stash_log(&git_dir)).unwrap(),
        String::from_utf8(stash_log(&core_dir)).unwrap()
    );
    assert_eq!(
        git_text(&git_dir, &["stash", "list"]),
        git_text(&core_dir, &["stash", "list"])
    );
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert!(
        String::from_utf8_lossy(&outcome.message)
            .contains("Saved working directory and index state")
    );
    fsck(&core_dir);
}

#[test]
fn push_detached_and_no_changes() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    git(&dir, &["checkout", "--quiet", "--detach", "HEAD"]);
    adopt(&dir);
    fs::write(dir.join("a.txt"), b"stashed\n").unwrap();
    let outcome = stash::push(&repo(&dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    let message = cat_commit(&dir, "refs/stash");
    assert!(message.windows(11).any(|w| w == b"(no branch)"));
    let mut expected = b"WIP on (no branch): ".to_vec();
    expected.extend_from_slice(&git_text(&dir, &["rev-parse", "--short=7", "HEAD~0"]).into_bytes());
    assert!(String::from_utf8_lossy(&message).contains("WIP on (no branch): "));
    assert!(String::from_utf8_lossy(&outcome.message).contains("WIP on (no branch): "));

    assert!(
        stash::push(&repo(&dir), &StashOptions::default())
            .unwrap()
            .is_none()
    );
    fsck(&dir);
}

#[test]
fn show_stat_and_patch_match_git() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    push_both(&git_dir, &core_dir, true, Some("show me"));

    assert_eq!(
        git(&git_dir, &["stash", "show"]),
        stash::show(&repo(&core_dir), None, false).unwrap()
    );
    assert_eq!(
        git(&git_dir, &["stash", "show", "-p"]),
        stash::show(&repo(&core_dir), None, true).unwrap()
    );
}

#[test]
fn apply_matches_git_index_and_worktree() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    push_both(&git_dir, &core_dir, true, None);

    git(&git_dir, &["stash", "apply"]);
    stash::apply(&repo(&core_dir), None, false).unwrap();

    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    for path in ["a.txt", "new.txt", "untracked.txt"] {
        assert_eq!(
            fs::read(git_dir.join(path)).unwrap(),
            fs::read(core_dir.join(path)).unwrap(),
            "worktree bytes differ for {path}"
        );
    }
    assert_eq!(stash_log(&git_dir), stash_log(&core_dir));
    fsck(&core_dir);
}

#[test]
fn apply_index_restores_stashed_index_like_git_and_undoes() {
    for pop in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let (git_dir, core_dir) = prepare_pair(temp.path());
        push_both(&git_dir, &core_dir, true, None);
        // Run the oracle first: `git status` may refresh and rewrite the index, and the apply
        // below must capture the bytes that are on disk when it starts, not a stale snapshot.
        let status_before = status_z(&core_dir);
        let before = (
            fs::read(core_dir.join(".git/index")).unwrap(),
            status_before,
            worktree_digest(&core_dir),
            stash_log(&core_dir),
        );

        let mut args = vec!["stash", "apply"];
        if pop {
            args[1] = "pop";
        }
        args.push("--index");
        let git_output = run_git(&git_dir, &args);
        assert!(
            git_output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&git_output.stderr)
        );
        stash::apply_with_hook(&repo(&core_dir), None, pop, true, |_| Ok(())).unwrap();

        assert_eq!(status_z(&git_dir), status_z(&core_dir), "pop={pop} status");
        assert_eq!(
            ls_files_z(&git_dir),
            ls_files_z(&core_dir),
            "pop={pop} index"
        );
        assert_eq!(
            worktree_digest(&git_dir),
            worktree_digest(&core_dir),
            "pop={pop} worktree"
        );
        assert_eq!(stash_log(&git_dir), stash_log(&core_dir), "pop={pop} log");
        fsck(&core_dir);

        if !pop {
            undo::apply(&repo(&core_dir)).unwrap();
            assert_eq!(fs::read(core_dir.join(".git/index")).unwrap(), before.0);
            assert_eq!(status_z(&core_dir), before.1);
            assert_eq!(worktree_digest(&core_dir), before.2);
            assert_eq!(stash_log(&core_dir), before.3);
        }
    }
}

#[test]
fn apply_index_conflict_is_refused_before_any_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    for dir in [&git_dir, &core_dir] {
        fs::remove_file(dir.join("a.txt")).unwrap();
        fs::remove_file(dir.join("new.txt")).unwrap();
        fs::remove_file(dir.join("untracked.txt")).unwrap();
        fs::write(dir.join("a.txt"), b"line1\nline2\nline3\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "base lines"]);
        fs::write(dir.join("a.txt"), b"stashed1\nline2\nline3\n").unwrap();
        git(dir, &["add", "a.txt"]);
    }
    push_both(&git_dir, &core_dir, false, None);
    for dir in [&git_dir, &core_dir] {
        git(dir, &["reset", "--hard", "-q", "HEAD"]);
        fs::write(dir.join("a.txt"), b"local1\nline2\nline3\n").unwrap();
        git(dir, &["add", "a.txt"]);
    }
    let status_before = status_z(&core_dir);
    let index_before = ls_files_z(&core_dir);
    let log_before = stash_log(&core_dir);

    let git_output = run_git(&git_dir, &["stash", "apply", "--index"]);
    assert!(!git_output.status.success());
    assert!(
        String::from_utf8_lossy(&git_output.stderr)
            .to_lowercase()
            .contains("conflicts in index. try without --index."),
        "{}",
        String::from_utf8_lossy(&git_output.stderr)
    );
    let error =
        stash::apply_with_hook(&repo(&core_dir), None, false, true, |_| Ok(())).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Conflicts in index. Try without --index."),
        "{error}"
    );
    assert_eq!(status_z(&core_dir), status_before);
    assert_eq!(ls_files_z(&core_dir), index_before);
    assert_eq!(stash_log(&core_dir), log_before);
    fsck(&core_dir);
}

#[test]
fn apply_index_refuses_when_patch_context_differs_like_git() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    for dir in [&git_dir, &core_dir] {
        fs::remove_file(dir.join("a.txt")).unwrap();
        fs::remove_file(dir.join("new.txt")).unwrap();
        fs::remove_file(dir.join("untracked.txt")).unwrap();
        fs::write(dir.join("a.txt"), b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "base lines"]);
        fs::write(dir.join("a.txt"), b"1\n2\n3\n4\nFIVE\n6\n7\n8\n9\n10\n").unwrap();
        git(dir, &["add", "a.txt"]);
    }
    push_both(&git_dir, &core_dir, false, None);
    for dir in [&git_dir, &core_dir] {
        git(dir, &["reset", "--hard", "-q", "HEAD"]);
        fs::write(dir.join("a.txt"), b"1\n2\n3\nFOUR\n5\n6\n7\n8\n9\n10\n").unwrap();
        git(dir, &["add", "a.txt"]);
    }
    let status_before = status_z(&core_dir);
    let index_before = ls_files_z(&core_dir);

    let git_output = run_git(&git_dir, &["stash", "apply", "--index"]);
    assert!(
        !git_output.status.success(),
        "Git unexpectedly restored a conflicting index"
    );
    let error =
        stash::apply_with_hook(&repo(&core_dir), None, false, true, |_| Ok(())).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Conflicts in index. Try without --index."),
        "{error}"
    );
    assert_eq!(status_z(&core_dir), status_before);
    assert_eq!(ls_files_z(&core_dir), index_before);
    fsck(&core_dir);
}

#[test]
fn failpoint_apply_index_then_undo_restores_state() {
    let targets = [
        Failpoint::AfterPrepare,
        Failpoint::BeforeFinalize,
        Failpoint::BeforePendingCleanup,
    ];
    for target in targets {
        let temp = tempfile::tempdir().unwrap();
        let (git_dir, core_dir) = prepare_pair(temp.path());
        push_both(&git_dir, &core_dir, false, None);
        let before = (
            status_z(&core_dir),
            ls_files_z(&core_dir),
            worktree_digest(&core_dir),
            stash_log(&core_dir),
        );

        let error = stash::apply_with_hook(&repo(&core_dir), None, false, true, |fp| {
            if fp == target {
                Err(Error::Io(std::io::Error::other("injected failpoint")))
            } else {
                Ok(())
            }
        });
        assert!(error.is_err(), "failpoint {target:?} did not fire");
        let recovery = RecoveryRepository::open(&core_dir).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(!recovery.store().has_pending().unwrap(), "{target:?}");
        if matches!(outcome, transaction::RecoveryOutcome::Finalized { .. }) {
            undo::apply(&repo(&core_dir)).unwrap();
        }
        assert_eq!(status_z(&core_dir), before.0, "failpoint {target:?}");
        assert_eq!(ls_files_z(&core_dir), before.1, "failpoint {target:?}");
        assert_eq!(worktree_digest(&core_dir), before.2, "failpoint {target:?}");
        assert_eq!(stash_log(&core_dir), before.3, "failpoint {target:?}");
    }
}

#[test]
fn sha256_apply_index_restores_index_like_git() {
    let temp = tempfile::tempdir().unwrap();
    let git_dir = temp.path().join("git");
    let core_dir = temp.path().join("core");
    for dir in [&git_dir, &core_dir] {
        fs::create_dir_all(dir).unwrap();
        git(
            dir,
            &["init", "--quiet", "-b", "main", "--object-format=sha256"],
        );
        git(dir, &["config", "maintenance.auto", "false"]);
        git(dir, &["config", "user.name", "A U Thor"]);
        git(dir, &["config", "user.email", "author@example.invalid"]);
        fs::write(dir.join("a.txt"), b"base\n").unwrap();
        git(dir, &["add", "a.txt"]);
        git(dir, &["commit", "--quiet", "-m", "initial commit"]);
        adopt(dir);
        fs::write(dir.join("a.txt"), b"staged\n").unwrap();
        git(dir, &["add", "a.txt"]);
        fs::write(dir.join("a.txt"), b"worktree\n").unwrap();
    }
    push_both(&git_dir, &core_dir, false, None);
    git(&git_dir, &["stash", "apply", "--index"]);
    stash::apply_with_hook(&repo(&core_dir), None, false, true, |_| Ok(())).unwrap();
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(
        fs::read(git_dir.join("a.txt")).unwrap(),
        fs::read(core_dir.join("a.txt")).unwrap()
    );
    fsck(&core_dir);
}

#[test]
fn pop_applies_and_drops_like_git() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    push_both(&git_dir, &core_dir, true, None);

    let git_out = git(&git_dir, &["stash", "pop"]);
    let outcome = stash::apply(&repo(&core_dir), None, true).unwrap();
    let patch = String::from_utf8_lossy(&git_out);
    assert!(patch.contains("Dropped refs/stash@{0}"));
    assert!(String::from_utf8_lossy(&outcome.message).contains("Dropped refs/stash@{0}"));
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert!(stash_log(&core_dir).is_empty());
    assert!(!core_dir.join(".git/refs/stash").exists());
    fsck(&core_dir);
}

#[test]
fn drop_rewrites_reflog_like_git() {
    for target in ["stash@{0}", "stash@{1}", "stash@{2}"] {
        let temp = tempfile::tempdir().unwrap();
        let (git_dir, core_dir) = prepare_pair(temp.path());
        for index in 0..3 {
            let value = format!("v{index}\n");
            fs::write(git_dir.join("a.txt"), value.as_bytes()).unwrap();
            fs::write(core_dir.join("a.txt"), value.as_bytes()).unwrap();
            push_both(&git_dir, &core_dir, false, Some(&format!("s{index}")));
        }
        let core_before = stash_log(&core_dir);
        let git_out = git(&git_dir, &["stash", "drop", target]);
        let outcome = stash::drop(&repo(&core_dir), Some(target)).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&outcome.message),
            String::from_utf8_lossy(&git_out).trim_end()
        );
        assert_eq!(
            stash_log(&git_dir),
            stash_log(&core_dir),
            "log after {target}"
        );
        assert_eq!(
            git_text(&git_dir, &["stash", "list"]),
            git_text(&core_dir, &["stash", "list"])
        );
        assert_eq!(
            git(&git_dir, &["rev-parse", "refs/stash"]).is_empty(),
            git(&core_dir, &["rev-parse", "refs/stash"]).is_empty()
        );
        // Undo restores the exact pre-drop file.
        undo::apply(&repo(&core_dir)).unwrap();
        assert_eq!(stash_log(&core_dir), core_before);
    }
}

#[test]
fn apply_refuses_overwrite_before_any_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    adopt(&dir);
    fs::write(dir.join("a.txt"), b"stashed\n").unwrap();
    stash::push(&repo(&dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    fs::write(dir.join("a.txt"), b"local edit\n").unwrap();
    let status_before = status_z(&dir);
    let log_before = stash_log(&dir);
    let error = stash::apply(&repo(&dir), None, false).unwrap_err();
    assert!(
        error.to_string().contains("would be overwritten"),
        "{error}"
    );
    assert_eq!(status_before, status_z(&dir));
    assert_eq!(log_before, stash_log(&dir));
    assert!(!git(&dir, &["rev-parse", "refs/stash"]).is_empty());
}

#[test]
fn undo_after_drop_restores_log_and_retains_dropped_commit() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    adopt(&dir);
    fs::write(dir.join("a.txt"), b"stashed\n").unwrap();
    stash::push(&repo(&dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    let dropped = git_text(&dir, &["rev-parse", "refs/stash"]);
    let log_before = stash_log(&dir);
    stash::drop(&repo(&dir), None).unwrap();
    assert!(stash_log(&dir).is_empty());
    undo::apply(&repo(&dir)).unwrap();
    assert_eq!(stash_log(&dir), log_before);
    assert_eq!(
        git_text(&dir, &["stash", "list"]),
        format!(
            "stash@{{0}}: WIP on main: {} initial commit",
            git_text(&dir, &["rev-parse", "--short=7", "HEAD"])
        )
    );

    git(&dir, &["reflog", "expire", "--expire=now", "--all"]);
    git(&dir, &["gc", "--prune=now"]);
    let object = ObjectStore::discover(&dir).unwrap();
    let parsed = GitOid::from_hex(dropped.as_bytes()).unwrap();
    assert_eq!(object.read(parsed).unwrap().kind, ObjectKind::Commit);
    fsck(&dir);
}

#[test]
fn apply_merges_staged_changes_and_refuses_conflicts_without_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    for dir in [&git_dir, &core_dir] {
        fs::remove_file(dir.join("a.txt")).unwrap();
        fs::remove_file(dir.join("new.txt")).unwrap();
        fs::remove_file(dir.join("untracked.txt")).unwrap();
        fs::write(dir.join("a.txt"), b"line1\nline2\nline3\n").unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "base lines"]);
    }

    // A stash that changes the first line.
    for dir in [&git_dir, &core_dir] {
        fs::write(dir.join("a.txt"), b"stashed1\nline2\nline3\n").unwrap();
    }
    push_both(&git_dir, &core_dir, false, Some("first line"));

    // A staged, non-overlapping local change: the merge must succeed and unstage it.
    for dir in [&git_dir, &core_dir] {
        fs::write(dir.join("a.txt"), b"line1\nline2\nlocal3\n").unwrap();
        git(dir, &["add", "a.txt"]);
    }
    git(&git_dir, &["stash", "apply"]);
    stash::apply(&repo(&core_dir), None, false).unwrap();
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(
        fs::read(git_dir.join("a.txt")).unwrap(),
        fs::read(core_dir.join("a.txt")).unwrap()
    );

    // Now a conflicting staged change must be refused before any write.
    for dir in [&git_dir, &core_dir] {
        git(dir, &["reset", "--hard", "-q", "HEAD"]);
        fs::write(dir.join("a.txt"), b"local1\nline2\nline3\n").unwrap();
        git(dir, &["add", "a.txt"]);
    }
    let status_before = status_z(&core_dir);
    let log_before = stash_log(&core_dir);
    let error = stash::apply(&repo(&core_dir), None, false).unwrap_err();
    assert!(error.to_string().contains("conflict"), "{error}");
    assert_eq!(status_before, status_z(&core_dir));
    assert_eq!(log_before, stash_log(&core_dir));
    fsck(&core_dir);
}

#[test]
fn byte_unsafe_paths_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    adopt(&dir);
    let names: Vec<&[u8]> = [
        b"space name.txt".as_slice(),
        b"tab\tname.txt",
        b"new\nline.txt",
        b"-leading.txt",
        b"\xff\xfe-nonutf8.txt",
    ]
    .to_vec();
    for name in &names {
        let path = dir.join(OsStr::from_bytes(name));
        fs::write(&path, b"untracked payload\n").unwrap();
    }
    let link_path = dir.join("link");
    symlink("a.txt", &link_path).unwrap();
    let exec_path = dir.join("run.sh");
    fs::write(&exec_path, b"#!/bin/sh\n").unwrap();
    let mut permissions = fs::metadata(&exec_path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&exec_path, permissions).unwrap();

    let outcome = stash::push(
        &repo(&dir),
        &StashOptions {
            include_untracked: true,
            ..StashOptions::default()
        },
    )
    .unwrap()
    .unwrap();
    assert!(outcome.has_untracked);
    assert!(status_z(&dir).is_empty());
    stash::apply(&repo(&dir), None, false).unwrap();
    let restored = status_z(&dir);
    assert!(restored.windows(names[4].len()).any(|w| w == names[4]));
    assert!(restored.windows(6).any(|w| w == b"run.sh"));
    assert_eq!(fs::read_link(&link_path).unwrap(), PathBuf::from("a.txt"));
    fsck(&dir);
}

#[test]
fn malformed_stash_log_is_refused_before_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    init_repo(&dir);
    adopt(&dir);
    let bad = b"0000000000000000000000000000000000000000 abcdef\n";
    set_stash_log(&dir, bad);
    let repo = repo(&dir);
    let error = repo.checkpoint().unwrap_err();
    assert!(matches!(error, Error::CorruptRecovery(_)), "{error}");
    let error = stash::list(&repo).unwrap_err();
    assert!(matches!(error, Error::CorruptRecovery(_)), "{error}");
    assert_eq!(stash_log(&dir), bad);
}

fn failpoint_push(dir: &Path, target: Failpoint) -> Result<(), Error> {
    let repo = repo(dir);
    // Start from dirty state so push has work to do.
    fs::write(dir.join("a.txt"), b"failpoint change\n").unwrap();
    stash::push_with_hook(&repo, &StashOptions::default(), |fp| {
        if fp == target {
            Err(Error::Io(std::io::Error::other("injected failpoint")))
        } else {
            Ok(())
        }
    })
    .map(|_| ())
}

#[test]
fn failpoints_on_push_recover_and_undo_restore_everything() {
    let targets = [
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for target in targets {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repo");
        init_repo(&dir);
        adopt(&dir);
        let before_log = stash_log(&dir);
        let before_bytes = b"failpoint change\n".to_vec();
        let error = failpoint_push(&dir, target);
        assert!(error.is_err(), "failpoint {target:?} did not fire");
        let recovery = RecoveryRepository::open(&dir).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(
            matches!(
                outcome,
                transaction::RecoveryOutcome::Finalized { .. }
                    | transaction::RecoveryOutcome::Aborted { .. }
            ),
            "{target:?}: {outcome:?}"
        );
        assert!(!recovery.store().has_pending().unwrap());
        // Undo the completed push (an aborted operation leaves nothing to undo).
        if matches!(outcome, transaction::RecoveryOutcome::Finalized { .. }) {
            undo::apply(&repo(&dir)).unwrap();
            assert_eq!(
                fs::read(dir.join("a.txt")).unwrap(),
                before_bytes,
                "failpoint {target:?}, outcome {outcome:?}"
            );
            assert_eq!(stash_log(&dir), before_log, "failpoint {target:?}");
        }
    }
}

#[test]
fn failpoints_on_drop_recover_and_undo_restore_reflog() {
    let targets = [
        Failpoint::AfterPrepare,
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterHeadSelection,
    ];
    for target in targets {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repo");
        init_repo(&dir);
        adopt(&dir);
        fs::write(dir.join("a.txt"), b"one\n").unwrap();
        stash::push(&repo(&dir), &StashOptions::default())
            .unwrap()
            .unwrap();
        let before_log = stash_log(&dir);
        let error = stash::drop_with_hook(&repo(&dir), None, |fp| {
            if fp == target {
                Err(Error::Io(std::io::Error::other("injected failpoint")))
            } else {
                Ok(())
            }
        });
        assert!(error.is_err(), "failpoint {target:?} did not fire");
        let recovery = RecoveryRepository::open(&dir).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(!recovery.store().has_pending().unwrap(), "{target:?}");
        if matches!(outcome, transaction::RecoveryOutcome::Finalized { .. }) {
            undo::apply(&repo(&dir)).unwrap();
            assert_eq!(stash_log(&dir), before_log, "undo after {target:?}");
        }
    }
}

#[test]
fn native_git_can_apply_git2_stash_and_vice_versa() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = prepare_pair(temp.path());
    stash::push(&repo(&core_dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    // Copy the git2 stash objects into a clean clone-like repo and apply with git.
    let oracle_dir = temp.path().join("oracle");
    init_repo(&oracle_dir);
    let w_commit = git_text(&core_dir, &["rev-parse", "refs/stash"]);
    // Copy the whole object database so Git can read git2's stash commits and trees.
    fs::remove_dir_all(oracle_dir.join(".git/objects")).unwrap();
    copy_dir(
        &core_dir.join(".git/objects"),
        &oracle_dir.join(".git/objects"),
    );
    fs::write(oracle_dir.join("a.txt"), b"base\n").unwrap();
    let out = git(
        &oracle_dir,
        &["stash", "store", "-m", "imported", &w_commit],
    );
    assert!(out.is_empty());
    git(&oracle_dir, &["stash", "apply"]);
    assert_eq!(fs::read(oracle_dir.join("a.txt")).unwrap(), b"worktree\n");

    // And a Git-created stash applies with git2.
    git(&git_dir, &["stash", "push"]);
    stash::apply(&repo(&git_dir), None, false).unwrap();
    assert_eq!(fs::read(git_dir.join("a.txt")).unwrap(), b"worktree\n");
    fsck(&core_dir);
    fsck(&git_dir);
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

// ---------------------------------------------------------------------------
// Submodules, sparse checkouts and linked worktrees
// ---------------------------------------------------------------------------

/// Digest every file under a submodule checkout, excluding its internal `.git` directory.
fn submodule_digest(path: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().as_bytes() == b".git" && entry.file_type().unwrap().is_dir() {
                continue;
            }
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec();
                out.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(path, path, &mut out);
    out
}

fn submodule_source(root: &Path) -> PathBuf {
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    fs::write(source.join("inside.txt"), b"first\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);
    source
}

fn superproject_with_submodule(dir: &Path, source: &Path) {
    init_repo(dir);
    let source_path = source.to_string_lossy();
    git(
        dir,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            source_path.as_ref(),
            "sub",
        ],
    );
    git(dir, &["commit", "--quiet", "-m", "add submodule"]);
    adopt(dir);
}

fn bump_submodule(dir: &Path, second: &str) {
    let sub = dir.join("sub");
    git(
        &sub,
        &[
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "--quiet",
            "origin",
            "main",
        ],
    );
    git(&sub, &["checkout", "--quiet", second]);
    git(dir, &["add", "sub"]);
    fs::write(dir.join("a.txt"), b"worktree\n").unwrap();
}

#[test]
fn stash_with_gitlink_bump_matches_git() {
    let temp = tempfile::tempdir().unwrap();
    let source = submodule_source(temp.path());
    let git_dir = temp.path().join("git");
    let core_dir = temp.path().join("core");
    for dir in [&git_dir, &core_dir] {
        superproject_with_submodule(dir, &source);
    }
    fs::write(source.join("inside.txt"), b"second\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "second"]);
    let second = git_text(&source, &["rev-parse", "HEAD"]);
    for dir in [&git_dir, &core_dir] {
        bump_submodule(dir, &second);
    }
    let before = submodule_digest(&git_dir.join("sub"));

    push_both(&git_dir, &core_dir, false, Some("gitlink bump"));

    // Both I and W trees pin the staged gitlink exactly as Git writes them.
    for revision in ["refs/stash", "refs/stash^2"] {
        assert_eq!(
            cat_commit(&git_dir, revision),
            cat_commit(&core_dir, revision),
            "{revision} commit bytes differ"
        );
        let theirs = git_text(&git_dir, &["ls-tree", "-r", revision]);
        let ours = git_text(&core_dir, &["ls-tree", "-r", revision]);
        assert_eq!(theirs, ours, "{revision} trees differ");
        assert!(
            theirs.contains(&format!("160000 commit {second}\tsub")),
            "bumped gitlink missing from {revision}: {theirs}"
        );
    }
    // Push restores HEAD's gitlink in the index only; the submodule checkout is untouched.
    let head_link = git_text(&core_dir, &["ls-tree", "HEAD", "sub"]);
    let head_oid = head_link.split_whitespace().nth(2).unwrap();
    assert!(!head_link.contains(&second));
    assert!(git_text(&core_dir, &["ls-files", "--stage", "sub"]).contains(head_oid));
    assert_eq!(
        git_text(&core_dir.join("sub"), &["rev-parse", "HEAD"]),
        second
    );
    assert_eq!(submodule_digest(&git_dir.join("sub")), before);
    assert_eq!(submodule_digest(&core_dir.join("sub")), before);
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(stash_log(&git_dir), stash_log(&core_dir));
    assert_eq!(
        git(&git_dir, &["stash", "show", "-p"]),
        stash::show(&repo(&core_dir), None, true).unwrap(),
        "gitlink diff must match Git byte for byte"
    );

    git(&git_dir, &["stash", "apply"]);
    stash::apply(&repo(&core_dir), None, false).unwrap();
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(submodule_digest(&core_dir.join("sub")), before);
    assert_eq!(
        git_text(&core_dir.join("sub"), &["rev-parse", "HEAD"]),
        second
    );

    git(&git_dir, &["stash", "drop"]);
    stash::drop(&repo(&core_dir), None).unwrap();
    assert_eq!(stash_log(&git_dir), stash_log(&core_dir));
    assert!(stash_log(&core_dir).is_empty());

    // A second stash exercises pop with a gitlink present in HEAD and in the index.
    for dir in [&git_dir, &core_dir] {
        fs::write(dir.join("a.txt"), b"another edit\n").unwrap();
    }
    push_both(&git_dir, &core_dir, false, Some("second"));
    let git_out = git(&git_dir, &["stash", "pop"]);
    let outcome = stash::apply(&repo(&core_dir), None, true).unwrap();
    assert!(String::from_utf8_lossy(&git_out).contains("Dropped refs/stash@{0}"));
    assert!(String::from_utf8_lossy(&outcome.message).contains("Dropped refs/stash@{0}"));
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));
    assert_eq!(submodule_digest(&core_dir.join("sub")), before);
    assert!(stash_log(&core_dir).is_empty());
    fsck(&core_dir);
}

fn sparse_pair(root: &Path) -> (PathBuf, PathBuf) {
    let git_dir = root.join("git");
    let core_dir = root.join("core");
    for dir in [&git_dir, &core_dir] {
        init_repo(dir);
        fs::create_dir(dir.join("kept")).unwrap();
        fs::create_dir(dir.join("pruned")).unwrap();
        fs::write(dir.join("kept/file.txt"), b"kept\n").unwrap();
        fs::write(dir.join("pruned/file.txt"), b"pruned\n").unwrap();
        git(dir, &["add", "."]);
        git(dir, &["commit", "--quiet", "-m", "sparse files"]);
        git(
            dir,
            &[
                "sparse-checkout",
                "set",
                "--cone",
                "--no-sparse-index",
                "kept",
            ],
        );
        adopt(dir);
    }
    (git_dir, core_dir)
}

fn skip_worktree_flags(dir: &Path) -> Vec<(String, bool)> {
    let output = String::from_utf8(git(dir, &["ls-files", "-v"])).unwrap();
    output
        .lines()
        .map(|line| (line[2..].to_owned(), line.as_bytes()[0] == b'S'))
        .collect()
}

#[test]
fn stash_in_sparse_checkout_keeps_skipped_paths_absent() {
    let temp = tempfile::tempdir().unwrap();
    let (git_dir, core_dir) = sparse_pair(temp.path());
    let flags = skip_worktree_flags(&git_dir);
    assert!(
        flags
            .iter()
            .any(|(path, skipped)| path == "pruned/file.txt" && *skipped)
    );
    for dir in [&git_dir, &core_dir] {
        fs::write(dir.join("kept/file.txt"), b"edited\n").unwrap();
    }

    push_both(&git_dir, &core_dir, false, Some("sparse"));

    assert_eq!(
        cat_commit(&git_dir, "refs/stash"),
        cat_commit(&core_dir, "refs/stash")
    );
    for revision in ["refs/stash", "refs/stash^2"] {
        let theirs = git_text(&git_dir, &["ls-tree", "-r", revision]);
        let ours = git_text(&core_dir, &["ls-tree", "-r", revision]);
        assert_eq!(theirs, ours, "{revision} trees differ");
        assert!(
            theirs.contains("pruned/file.txt"),
            "{revision} lost skipped entry"
        );
    }
    assert!(!git_dir.join("pruned/file.txt").exists());
    assert!(!core_dir.join("pruned/file.txt").exists());
    assert_eq!(skip_worktree_flags(&git_dir), flags);
    assert_eq!(skip_worktree_flags(&core_dir), flags);
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));

    git(&git_dir, &["stash", "apply"]);
    stash::apply(&repo(&core_dir), None, false).unwrap();
    assert_eq!(skip_worktree_flags(&git_dir), flags);
    assert_eq!(skip_worktree_flags(&core_dir), flags);
    assert!(!core_dir.join("pruned/file.txt").exists());
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    assert_eq!(ls_files_z(&git_dir), ls_files_z(&core_dir));

    git(&git_dir, &["stash", "drop"]);
    stash::drop(&repo(&core_dir), None).unwrap();
    assert!(stash_log(&core_dir).is_empty());
    assert_eq!(stash_log(&git_dir), stash_log(&core_dir));
    assert_eq!(skip_worktree_flags(&git_dir), flags);
    assert_eq!(skip_worktree_flags(&core_dir), flags);
    assert!(!core_dir.join("pruned/file.txt").exists());
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    fsck(&core_dir);
}

// ---------------------------------------------------------------------------
// W-tree fidelity regressions (review findings)
// ---------------------------------------------------------------------------

fn git_try(dir: &Path, args: &[&str]) -> Output {
    run_git(dir, args)
}

/// Byte-safe digest of every worktree entry outside `.git`: `R` regular, `X`
/// executable, `L` symlink, plus the exact bytes (or symlink target).
fn worktree_digest(dir: &Path) -> BTreeMap<Vec<u8>, (u8, Vec<u8>)> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<Vec<u8>, (u8, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if name.as_bytes() == b".git" && entry.file_type().unwrap().is_dir() {
                continue;
            }
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .unwrap()
                .as_os_str()
                .as_bytes()
                .to_vec();
            let file_type = entry.file_type().unwrap();
            if file_type.is_dir() {
                walk(root, &path, out);
            } else if file_type.is_symlink() {
                out.insert(
                    relative,
                    (
                        b'L',
                        fs::read_link(&path)
                            .unwrap()
                            .as_os_str()
                            .as_bytes()
                            .to_vec(),
                    ),
                );
            } else {
                let mode = fs::metadata(&path).unwrap().permissions().mode();
                let kind = if mode & 0o111 != 0 { b'X' } else { b'R' };
                out.insert(relative, (kind, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn stash_tree(dir: &Path, revision: &str) -> Vec<u8> {
    git(dir, &["cat-file", "-p", &format!("{revision}^{{tree}}")])
}

fn stash_tree_recursive(dir: &Path, revision: &str) -> String {
    git_text(dir, &["ls-tree", "-r", revision])
}

fn has_untracked_parent(dir: &Path) -> bool {
    git_try(dir, &["rev-parse", "--verify", "-q", "refs/stash^3"])
        .status
        .success()
}

/// Push both sides while pinning Git's identity to git2's bytes, then compare
/// W/I/U trees and the durable post-push state.
fn compare_push(repo_dir: &Path, git_dir: &Path, options: &StashOptions) {
    stash::push(&repo(repo_dir), options).unwrap().unwrap();
    let commit = cat_commit(repo_dir, "refs/stash");
    let (_, _, author_date) = identity_from_commit(&commit, "author");
    let (_, _, committer_date) = identity_from_commit(&commit, "committer");
    let mut args = vec!["stash", "push"];
    if options.include_untracked {
        args.push("-u");
    }
    if let Some(message) = &options.message {
        args.extend_from_slice(&["-m", message]);
    }
    git_pinned_ok(git_dir, &args, &author_date, &committer_date);

    for revision in ["refs/stash", "refs/stash^2"] {
        assert_eq!(
            stash_tree(git_dir, revision),
            stash_tree(repo_dir, revision),
            "{revision} tree differs"
        );
        assert_eq!(
            stash_tree_recursive(git_dir, revision),
            stash_tree_recursive(repo_dir, revision),
            "{revision} recursive tree differs"
        );
    }
    assert_eq!(
        has_untracked_parent(git_dir),
        has_untracked_parent(repo_dir),
        "U parent presence differs"
    );
    if has_untracked_parent(git_dir) {
        assert_eq!(
            stash_tree(git_dir, "refs/stash^3"),
            stash_tree(repo_dir, "refs/stash^3"),
            "U tree differs"
        );
        assert_eq!(
            stash_tree_recursive(git_dir, "refs/stash^3"),
            stash_tree_recursive(repo_dir, "refs/stash^3"),
            "U recursive tree differs"
        );
    }
    assert_eq!(status_z(git_dir), status_z(repo_dir), "post-push status");
    assert_eq!(ls_files_z(git_dir), ls_files_z(repo_dir), "post-push index");
    assert_eq!(
        worktree_digest(git_dir),
        worktree_digest(repo_dir),
        "post-push worktree"
    );
}

/// Apply both stashes and compare the resulting durable state byte for byte.
/// Some Git states cannot be applied (for example a `-u` stash whose untracked
/// entry collides with a HEAD path); in that case both must refuse and leave
/// the same durable state behind.
fn compare_apply(git_dir: &Path, repo_dir: &Path, name: &str) {
    let git_result = git_try(git_dir, &["stash", "apply"]);
    let core_result = stash::apply(&repo(repo_dir), None, false);
    assert_eq!(
        git_result.status.success(),
        core_result.is_ok(),
        "{name}: apply outcome differs: git={:?} core={:?}",
        String::from_utf8_lossy(&git_result.stderr),
        core_result.as_ref().err()
    );
    assert_eq!(
        status_z(git_dir),
        status_z(repo_dir),
        "{name}: post-apply status"
    );
    assert_eq!(
        ls_files_z(git_dir),
        ls_files_z(repo_dir),
        "{name}: post-apply index"
    );
    assert_eq!(
        worktree_digest(git_dir),
        worktree_digest(repo_dir),
        "{name}: post-apply worktree"
    );
    assert_eq!(
        stash_log(git_dir),
        stash_log(repo_dir),
        "{name}: stash reflog"
    );
    fsck(repo_dir);
}

#[test]
fn staged_add_deleted_from_worktree_is_kept_in_w_tree() {
    let temp = tempfile::tempdir().unwrap();
    let git_dir = temp.path().join("git");
    let core_dir = temp.path().join("core");
    for dir in [&git_dir, &core_dir] {
        init_repo(dir);
        adopt(dir);
        fs::write(dir.join("new.txt"), b"staged content\n").unwrap();
        git(dir, &["add", "new.txt"]);
        fs::remove_file(dir.join("new.txt")).unwrap();
    }
    assert_eq!(status_z(&git_dir), status_z(&core_dir));
    let staged_oid = git_text(&core_dir, &["rev-parse", ":new.txt"]);
    let options = StashOptions::default();
    compare_push(&core_dir, &git_dir, &options);

    // Git stores the staged blob in W even though the file is gone from the worktree.
    let w = stash_tree_recursive(&core_dir, "refs/stash");
    assert!(
        w.contains(&staged_oid),
        "W tree lost the staged blob for new.txt: {w}"
    );
    compare_apply(&git_dir, &core_dir, "AD");
    assert_eq!(
        fs::read(core_dir.join("new.txt")).unwrap(),
        b"staged content\n"
    );
}

#[test]
fn head_tracked_file_removed_from_index_is_kept_in_w_tree() {
    let temp = tempfile::tempdir().unwrap();
    let git_dir = temp.path().join("git");
    let core_dir = temp.path().join("core");
    for dir in [&git_dir, &core_dir] {
        init_repo(dir);
        adopt(dir);
        git(dir, &["rm", "--cached", "--quiet", "a.txt"]);
    }
    assert_eq!(status_z(&git_dir), b"D  a.txt\0?? a.txt\0");
    let options = StashOptions::default();
    compare_push(&core_dir, &git_dir, &options);

    let w = stash_tree_recursive(&core_dir, "refs/stash");
    let base_oid = git_text(&core_dir, &["rev-parse", "HEAD:a.txt"]);
    assert!(
        w.contains(&base_oid),
        "W tree lost the HEAD-tracked worktree file: {w}"
    );
    compare_apply(&git_dir, &core_dir, "D-with-worktree-file");
    assert_eq!(fs::read(core_dir.join("a.txt")).unwrap(), b"base\n");
    assert!(status_z(&core_dir).is_empty());
}

#[test]
fn autocrlf_leaves_untouched_worktree_bytes_verbatim() {
    let temp = tempfile::tempdir().unwrap();
    let git_dir = temp.path().join("git");
    let core_dir = temp.path().join("core");
    for dir in [&git_dir, &core_dir] {
        init_repo(dir);
        git(dir, &["config", "core.autocrlf", "true"]);
        adopt(dir);
        fs::write(dir.join("untracked.txt"), b"untracked\n").unwrap();
    }
    let options = StashOptions {
        include_untracked: true,
        ..StashOptions::default()
    };
    compare_push(&core_dir, &git_dir, &options);
    // `a.txt` is clean relative to HEAD; neither Git nor git2 may resmudge it.
    assert_eq!(fs::read(core_dir.join("a.txt")).unwrap(), b"base\n");
    assert_eq!(fs::read(git_dir.join("a.txt")).unwrap(), b"base\n");
    compare_apply(&git_dir, &core_dir, "autocrlf");
}

/// Cases where Git can build a stash; the W tree must match for every
/// index/worktree state combination, not just the two reported bugs.
struct WTreeCase {
    name: &'static str,
    setup: fn(&Path),
    include_untracked: bool,
    /// Git itself cannot apply a `-u` stash whose untracked entry collides with
    /// a HEAD-tracked path; git2 must refuse it before mutating anything.
    apply_succeeds: bool,
}

#[allow(clippy::too_many_lines)]
fn w_tree_cases() -> Vec<WTreeCase> {
    vec![
        WTreeCase {
            name: "AD",
            setup: |dir| {
                fs::write(dir.join("new.txt"), b"staged content\n").unwrap();
                git(dir, &["add", "new.txt"]);
                fs::remove_file(dir.join("new.txt")).unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "D-with-worktree-file",
            setup: |dir| {
                git(dir, &["rm", "--cached", "--quiet", "a.txt"]);
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "MD",
            setup: |dir| {
                fs::write(dir.join("a.txt"), b"staged\n").unwrap();
                git(dir, &["add", "a.txt"]);
                fs::write(dir.join("a.txt"), b"worktree\n").unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "AM",
            setup: |dir| {
                fs::write(dir.join("new.txt"), b"staged\n").unwrap();
                git(dir, &["add", "new.txt"]);
                fs::write(dir.join("new.txt"), b"worktree\n").unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "RM",
            setup: |dir| {
                git(dir, &["mv", "a.txt", "renamed.txt"]);
                fs::write(dir.join("renamed.txt"), b"worktree\n").unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "type-change-regular-to-symlink",
            setup: |dir| {
                fs::remove_file(dir.join("a.txt")).unwrap();
                symlink("target.txt", dir.join("a.txt")).unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "type-change-staged-both-ways",
            setup: |dir| {
                fs::remove_file(dir.join("a.txt")).unwrap();
                symlink("target.txt", dir.join("a.txt")).unwrap();
                git(dir, &["add", "a.txt"]);
                fs::remove_file(dir.join("a.txt")).unwrap();
                fs::write(dir.join("a.txt"), b"now regular\n").unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "exec-bit-unstaged",
            setup: |dir| {
                let mut permissions = fs::metadata(dir.join("a.txt")).unwrap().permissions();
                permissions.set_mode(0o755);
                fs::set_permissions(dir.join("a.txt"), permissions).unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "exec-bit-staged",
            setup: |dir| {
                let mut permissions = fs::metadata(dir.join("a.txt")).unwrap().permissions();
                permissions.set_mode(0o755);
                fs::set_permissions(dir.join("a.txt"), permissions).unwrap();
                git(dir, &["add", "a.txt"]);
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "symlink-target-change",
            setup: |dir| {
                fs::remove_file(dir.join("a.txt")).unwrap();
                symlink("new-target", dir.join("a.txt")).unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "AD-byte-unsafe-name",
            setup: |dir| {
                for name in [
                    b"\xff\xfe-leading.txt".as_slice(),
                    b"tab\tname.txt",
                    b"new\nline.txt",
                    b"space name.txt",
                ] {
                    fs::write(dir.join(OsStr::from_bytes(name)), b"staged\n").unwrap();
                }
                git(dir, &["add", "--all"]);
                for name in [
                    b"\xff\xfe-leading.txt".as_slice(),
                    b"tab\tname.txt",
                    b"new\nline.txt",
                    b"space name.txt",
                ] {
                    fs::remove_file(dir.join(OsStr::from_bytes(name))).unwrap();
                }
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "unstaged-delete",
            setup: |dir| {
                fs::remove_file(dir.join("a.txt")).unwrap();
            },
            include_untracked: false,
            apply_succeeds: true,
        },
        WTreeCase {
            name: "staged-delete-with-untracked-leftover",
            setup: |dir| {
                git(dir, &["rm", "--cached", "--quiet", "a.txt"]);
                fs::write(dir.join("a.txt"), b"leftover\n").unwrap();
            },
            include_untracked: true,
            apply_succeeds: false,
        },
    ]
}

#[test]
fn w_tree_matches_git_across_index_worktree_states() {
    for case in w_tree_cases() {
        let temp = tempfile::tempdir().unwrap();
        let git_dir = temp.path().join("git");
        let core_dir = temp.path().join("core");
        for dir in [&git_dir, &core_dir] {
            init_repo(dir);
            fs::write(dir.join("target.txt"), b"target\n").unwrap();
            git(dir, &["add", "target.txt"]);
            git(dir, &["commit", "--quiet", "-m", "target"]);
            adopt(dir);
            (case.setup)(dir);
        }
        assert_eq!(
            status_z(&git_dir),
            status_z(&core_dir),
            "{}: initial status",
            case.name
        );
        assert_eq!(
            worktree_digest(&git_dir),
            worktree_digest(&core_dir),
            "{}: initial worktree",
            case.name
        );

        let options = StashOptions {
            include_untracked: case.include_untracked,
            ..StashOptions::default()
        };
        compare_push(&core_dir, &git_dir, &options);
        if case.apply_succeeds {
            compare_apply(&git_dir, &core_dir, case.name);
        } else {
            let status_before = status_z(&core_dir);
            let worktree_before = worktree_digest(&core_dir);
            let index_before = ls_files_z(&core_dir);
            let log_before = stash_log(&core_dir);
            assert!(
                !git_try(&git_dir, &["stash", "apply"]).status.success(),
                "{}: Git should refuse this apply",
                case.name
            );
            let error = stash::apply(&repo(&core_dir), None, false).unwrap_err();
            assert!(error.to_string().contains("overwritten"), "{error}");
            assert_eq!(status_z(&core_dir), status_before);
            assert_eq!(worktree_digest(&core_dir), worktree_before);
            assert_eq!(ls_files_z(&core_dir), index_before);
            assert_eq!(stash_log(&core_dir), log_before);
        }
    }
}

#[test]
fn failpoint_push_then_undo_restores_missing_worktree_entry_state() {
    let targets = [
        Failpoint::AfterPrepare,
        Failpoint::BeforeFinalize,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for target in targets {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repo");
        init_repo(&dir);
        adopt(&dir);
        fs::write(dir.join("new.txt"), b"staged content\n").unwrap();
        git(&dir, &["add", "new.txt"]);
        fs::remove_file(dir.join("new.txt")).unwrap();
        let before = (
            status_z(&dir),
            ls_files_z(&dir),
            worktree_digest(&dir),
            stash_log(&dir),
        );

        let error = stash::push_with_hook(&repo(&dir), &StashOptions::default(), |fp| {
            if fp == target {
                Err(Error::Io(std::io::Error::other("injected failpoint")))
            } else {
                Ok(())
            }
        });
        assert!(error.is_err(), "failpoint {target:?} did not fire");
        let recovery = RecoveryRepository::open(&dir).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(!recovery.store().has_pending().unwrap(), "{target:?}");
        if matches!(outcome, transaction::RecoveryOutcome::Finalized { .. }) {
            undo::apply(&repo(&dir)).unwrap();
        }
        assert_eq!(status_z(&dir), before.0, "failpoint {target:?}");
        assert_eq!(ls_files_z(&dir), before.1, "failpoint {target:?}");
        assert_eq!(worktree_digest(&dir), before.2, "failpoint {target:?}");
        assert_eq!(stash_log(&dir), before.3, "failpoint {target:?}");
    }
}

#[test]
fn failpoint_apply_then_undo_restores_staged_add_byte_for_byte() {
    let targets = [
        Failpoint::AfterPrepare,
        Failpoint::BeforeFinalize,
        Failpoint::BeforePendingCleanup,
    ];
    for target in targets {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("repo");
        init_repo(&dir);
        adopt(&dir);
        fs::write(dir.join("new.txt"), b"staged content\n").unwrap();
        git(&dir, &["add", "new.txt"]);
        fs::remove_file(dir.join("new.txt")).unwrap();
        stash::push(&repo(&dir), &StashOptions::default())
            .unwrap()
            .unwrap();
        let before = (
            status_z(&dir),
            ls_files_z(&dir),
            worktree_digest(&dir),
            stash_log(&dir),
        );

        let error = stash::apply_with_hook(&repo(&dir), None, false, false, |fp| {
            if fp == target {
                Err(Error::Io(std::io::Error::other("injected failpoint")))
            } else {
                Ok(())
            }
        });
        assert!(error.is_err(), "failpoint {target:?} did not fire");
        let recovery = RecoveryRepository::open(&dir).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(!recovery.store().has_pending().unwrap(), "{target:?}");
        if matches!(outcome, transaction::RecoveryOutcome::Finalized { .. }) {
            undo::apply(&repo(&dir)).unwrap();
        }
        assert_eq!(status_z(&dir), before.0, "failpoint {target:?}");
        assert_eq!(ls_files_z(&dir), before.1, "failpoint {target:?}");
        assert_eq!(worktree_digest(&dir), before.2, "failpoint {target:?}");
        assert_eq!(stash_log(&dir), before.3, "failpoint {target:?}");
    }
}

#[test]
fn intent_to_add_is_refused_before_mutation_like_git() {
    let temp = tempfile::tempdir().unwrap();
    let git_dir = temp.path().join("git");
    let core_dir = temp.path().join("core");
    for dir in [&git_dir, &core_dir] {
        init_repo(dir);
        adopt(dir);
        fs::write(dir.join("ita.txt"), b"intent to add\n").unwrap();
        git(dir, &["add", "-N", "ita.txt"]);
    }
    let status_before = status_z(&core_dir);
    let worktree_before = worktree_digest(&core_dir);
    let index_before = ls_files_z(&core_dir);

    let git_out = git_try(&git_dir, &["stash", "push"]);
    assert!(
        !git_out.status.success(),
        "Git should refuse an intent-to-add stash"
    );
    let error = stash::push(&repo(&core_dir), &StashOptions::default()).unwrap_err();
    assert!(error.to_string().contains("intent-to-add"), "{error}");
    assert_eq!(status_z(&core_dir), status_before);
    assert_eq!(worktree_digest(&core_dir), worktree_before);
    assert_eq!(ls_files_z(&core_dir), index_before);
    assert!(stash_log(&core_dir).is_empty());
}

#[test]
fn stash_push_and_pop_in_linked_worktree_share_common_refs() {
    let temp = tempfile::tempdir().unwrap();
    let main = temp.path().join("main");
    init_repo(&main);
    let linked = temp.path().join("linked-parent/linked");
    fs::create_dir_all(linked.parent().unwrap()).unwrap();
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked-branch",
            linked.to_str().unwrap(),
        ],
    );
    let linked_git = main.join(".git/worktrees/linked");
    let repo = repo(&linked);
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(linked.join("a.txt"), b"linked edit\n").unwrap();

    let common_log = main.join(".git/logs/refs/stash");
    let private_log = linked_git.join("logs/refs/stash");
    let outcome = stash::push_with_hook(&repo, &StashOptions::default(), |point| {
        // All plan actions have been applied at this point: the reflog write must already
        // be visible in the common dir, never in the linked worktree's private git dir.
        if point == Failpoint::BeforeFinalize {
            assert!(
                common_log.exists(),
                "stash reflog was not written to the common dir"
            );
            assert!(
                !private_log.exists(),
                "stash reflog leaked into the per-worktree git dir"
            );
        }
        Ok(())
    })
    .unwrap()
    .unwrap();
    assert!(String::from_utf8_lossy(&outcome.message).contains("WIP on linked-branch"));

    // `refs/stash` and its reflog are shared: both worktrees see the same entry.
    assert!(main.join(".git/refs/stash").exists());
    assert!(!linked_git.join("refs/stash").exists());
    let listed = git_text(&main, &["stash", "list"]);
    assert!(listed.contains("WIP on linked-branch"), "{listed}");
    assert_eq!(git_text(&linked, &["stash", "list"]), listed);
    assert_eq!(stash::list(&repo).unwrap().len(), 1);
    assert!(!fs::read(&common_log).unwrap().is_empty());

    stash::apply(&repo, None, true).unwrap();
    assert_eq!(fs::read(linked.join("a.txt")).unwrap(), b"linked edit\n");
    assert!(git_text(&main, &["stash", "list"]).is_empty());
    assert!(!main.join(".git/refs/stash").exists());
    assert!(!common_log.exists());
    assert!(!private_log.exists());
    assert!(stash::list(&repo).unwrap().is_empty());
    fsck(&main);
    fsck(&linked);
}
