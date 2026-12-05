//! Permanent regressions for delegated rollback and abort safety.
//!
//! Git is the oracle: abort follows `reset --merge` outcomes, and rollback refuses to remove
//! worktree or module artifacts whose provenance it cannot prove.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::history::{self, HistoryKind, HistoryStatus, MergeOptions};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::RecoveryRepository;

fn git_cmd(directory: &Path, args: &[&OsStr]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "zz review")
        .env("GIT_AUTHOR_EMAIL", "zz@example.invalid")
        .env("GIT_COMMITTER_NAME", "zz review")
        .env("GIT_COMMITTER_EMAIL", "zz@example.invalid")
        .output()
        .expect("git must be installed")
}

fn git(directory: &Path, args: &[&str]) -> Output {
    let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    let output = git_cmd(directory, &refs);
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}",
        directory.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_raw(directory: &Path, args: &[&str]) -> Output {
    let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    git_cmd(directory, &refs)
}

fn git2(directory: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(&refs)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "zz review")
        .env("GIT_AUTHOR_EMAIL", "zz@example.invalid")
        .env("GIT_COMMITTER_NAME", "zz review")
        .env("GIT_COMMITTER_EMAIL", "zz@example.invalid");
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("run git2")
}

/// Build main -> topic divergence with an untracked `notes` file in both twins.
fn merge_pair(root: &Path) -> (PathBuf, PathBuf) {
    let mut paths = Vec::new();
    for name in ["work", "oracle"] {
        let path = root.join(name);
        fs::create_dir(&path).unwrap();
        git(
            &path,
            &["init", "--quiet", "-b", "main", "--object-format=sha1"],
        );
        git(&path, &["config", "user.name", "zz review"]);
        git(&path, &["config", "user.email", "zz@example.invalid"]);
        fs::write(path.join("base.txt"), b"base\n").unwrap();
        git(&path, &["add", "base.txt"]);
        git(&path, &["commit", "--quiet", "-m", "base"]);
        git(&path, &["checkout", "--quiet", "-b", "topic"]);
        fs::write(path.join("base.txt"), b"theirs\n").unwrap();
        git(&path, &["commit", "--quiet", "-am", "theirs"]);
        git(&path, &["checkout", "--quiet", "main"]);
        fs::write(path.join("base.txt"), b"ours\n").unwrap();
        git(&path, &["commit", "--quiet", "-am", "ours"]);
        fs::write(path.join("notes"), b"before\n").unwrap();
        paths.push(path);
    }
    (paths.remove(0), paths.remove(0))
}

fn stop_merge(work: &Path) {
    let repo = LocalRepository::discover(work).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let stopped = history::merge(
        &repo,
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
}

fn recovery(work: &Path) -> RecoveryRepository {
    RecoveryRepository::open(work).unwrap()
}

/// Adopted main worktree with one committed file and no linked worktrees yet.
fn worktree_main(root: &Path) -> PathBuf {
    let main = root.join("main");
    fs::create_dir(&main).unwrap();
    git(
        &main,
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    git(&main, &["config", "user.name", "zz review"]);
    git(&main, &["config", "user.email", "zz@example.invalid"]);
    fs::write(main.join("base.txt"), b"base\n").unwrap();
    git(&main, &["add", "base.txt"]);
    git(&main, &["commit", "--quiet", "-m", "base"]);
    LocalRepository::discover(&main)
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();
    main
}

/// Kill `worktree add` after its delegated record is durable, before Git runs.
fn crash_worktree_add(main: &Path, target: &Path, branch: &str) {
    let crashed = git2(
        main,
        &["worktree", "add", "-b", branch, target.to_str().unwrap()],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "failpoint must abort");
    assert!(main.join(".git/git2/pending/delegated").is_file());
}

fn create_worktree_at_recorded_path(main: &Path, target: &Path, branch: &str) {
    git(
        main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            branch,
            target.to_str().unwrap(),
        ],
    );
}

fn assert_rollback_refuses(main: &Path, target: &Path, needle: &str) {
    let rolled = git2(main, &["recover", "--rollback"], &[]);
    assert!(!rolled.status.success(), "rollback unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&rolled.stderr);
    assert!(stderr.contains(needle), "{stderr}");
    assert!(
        target.is_dir(),
        "refused rollback removed {}",
        target.display()
    );
    assert!(
        main.join(".git/git2/pending/delegated").is_file(),
        "refused rollback discarded its pending record"
    );
}

#[cfg(debug_assertions)]
fn admin_for(common: &Path, worktree: &Path) -> OsString {
    let target = fs::canonicalize(worktree).unwrap();
    for entry in fs::read_dir(common.join("worktrees")).unwrap() {
        let entry = entry.unwrap();
        if !entry.file_type().unwrap().is_dir() {
            continue;
        }
        let bytes = fs::read(entry.path().join("gitdir")).unwrap();
        let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let dot_git = PathBuf::from(OsStr::new(std::str::from_utf8(bytes).unwrap()));
        if fs::canonicalize(dot_git.parent().unwrap()).ok().as_deref() == Some(target.as_path()) {
            return entry.file_name();
        }
    }
    panic!("no admin directory for {}", worktree.display());
}

/// HIGH: rollback trusts a `gitdir:` file inside the recorded target and deletes whatever
/// linked-worktree admin directory that file names, even when it belongs to another worktree.
#[cfg(all(unix, debug_assertions))]
#[test]
fn rollback_does_not_delete_an_unrelated_worktrees_admin() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main");
    fs::create_dir(&main).unwrap();
    git(
        &main,
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    git(&main, &["config", "user.name", "zz review"]);
    git(&main, &["config", "user.email", "zz@example.invalid"]);
    fs::write(main.join("base.txt"), b"base\n").unwrap();
    git(&main, &["add", "base.txt"]);
    git(&main, &["commit", "--quiet", "-m", "base"]);
    LocalRepository::discover(&main)
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();

    // A perfectly healthy linked worktree that predates the crashed command.
    let other = dir.path().join("other");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "other",
            other.to_str().unwrap(),
        ],
    );
    let other_admin = admin_for(&main.join(".git"), &other);

    // Kill `worktree add` after its delegated record is durable, before Git runs.
    let target = dir.path().join("victim");
    let crashed = git2(
        &main,
        &["worktree", "add", "-b", "victim", target.to_str().unwrap()],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "failpoint must abort");
    assert!(main.join(".git/git2/pending/delegated").is_file());

    // The user reuses the recorded path with a `.git` file that names the other worktree's
    // admin directory. The recorded path did not exist before, but the admin entry did.
    fs::create_dir(&target).unwrap();
    fs::write(
        target.join(".git"),
        format!(
            "gitdir: {}/.git/worktrees/{}\n",
            main.display(),
            other_admin.to_string_lossy()
        ),
    )
    .unwrap();

    let rolled = git2(&main, &["recover", "--rollback"], &[]);
    assert!(
        !rolled.status.success(),
        "rollback accepted an admin entry that existed before the command"
    );
    assert!(
        String::from_utf8_lossy(&rolled.stderr).contains("existed before this command"),
        "{}",
        String::from_utf8_lossy(&rolled.stderr)
    );
    assert!(
        main.join(".git/git2/pending/delegated").is_file(),
        "a refused rollback left no pending record to retry"
    );

    assert!(
        main.join(".git/worktrees").join(&other_admin).is_dir(),
        "rollback deleted the admin directory of an unrelated linked worktree"
    );
    let status = git_raw(&other, &["status", "--porcelain"]);
    assert!(
        status.status.success(),
        "the unrelated worktree is broken after rollback: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}

/// HIGH: the same missing provenance check destroys a worktree (and its branch) that the user
/// created at the recorded path after the crash, although the record only proves the path was
/// absent before the *original* command.
#[cfg(all(unix, debug_assertions))]
#[test]
fn rollback_does_not_delete_a_worktree_created_after_the_crash() {
    let dir = tempfile::tempdir().unwrap();
    let main = dir.path().join("main");
    fs::create_dir(&main).unwrap();
    git(
        &main,
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    git(&main, &["config", "user.name", "zz review"]);
    git(&main, &["config", "user.email", "zz@example.invalid"]);
    fs::write(main.join("base.txt"), b"base\n").unwrap();
    git(&main, &["add", "base.txt"]);
    git(&main, &["commit", "--quiet", "-m", "base"]);
    LocalRepository::discover(&main)
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();

    let target = dir.path().join("reused");
    let crashed = git2(
        &main,
        &["worktree", "add", "-b", "victim", target.to_str().unwrap()],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "failpoint must abort");

    // The user retries the same path with a fresh branch while the crashed record is pending.
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "reused",
            target.to_str().unwrap(),
        ],
    );
    assert!(target.is_dir());
    assert!(
        git_raw(
            &main,
            &["show-ref", "--verify", "--quiet", "refs/heads/reused"]
        )
        .status
        .success()
    );

    let rolled = git2(&main, &["recover", "--rollback"], &[]);
    assert!(
        !rolled.status.success(),
        "rollback accepted a worktree the user created after the crash"
    );
    assert!(
        String::from_utf8_lossy(&rolled.stderr).contains("HEAD does not match"),
        "{}",
        String::from_utf8_lossy(&rolled.stderr)
    );
    assert!(
        main.join(".git/git2/pending/delegated").is_file(),
        "a refused rollback left no pending record to retry"
    );
    assert!(
        target.is_dir(),
        "rollback deleted a worktree the user created after the crash"
    );
    assert!(
        git_raw(
            &main,
            &["show-ref", "--verify", "--quiet", "refs/heads/reused"]
        )
        .status
        .success(),
        "rollback deleted the user's branch created after the crash"
    );
}

/// HIGH: a pre-existing untracked file the user stages and edits while a merge is stopped is
/// overwritten by `--abort`. Git refuses this abort and keeps the edit.
#[test]
fn abort_does_not_overwrite_edits_to_a_staged_untracked_file() {
    let dir = tempfile::tempdir().unwrap();
    let (work, oracle) = merge_pair(dir.path());
    stop_merge(&work);
    let failed = git_raw(&oracle, &["merge", "topic"]);
    assert!(!failed.status.success(), "oracle merge must conflict");

    for directory in [&work, &oracle] {
        git(directory, &["add", "notes"]);
        fs::write(directory.join("notes"), b"edited while stopped\n").unwrap();
    }
    let oracle_abort = git_raw(&oracle, &["merge", "--abort"]);
    assert!(
        !oracle_abort.status.success(),
        "Git 2.56 refuses this abort (entry not up to date)"
    );
    assert_eq!(
        fs::read(oracle.join("notes")).unwrap(),
        b"edited while stopped\n",
        "oracle sanity: Git keeps the user's edit"
    );

    let _ = history::abort(&recovery(&work), HistoryKind::Merge);
    assert_eq!(
        fs::read(work.join("notes")).unwrap(),
        b"edited while stopped\n",
        "abort overwrote a user edit to a pre-existing untracked file that was staged"
    );
}

/// MEDIUM: after the user stages a pre-existing untracked file, abort must remove it like Git
/// (`reset --merge` drops the added index entry); git2 leaves it behind.
#[test]
fn abort_removes_a_staged_untracked_file_like_git() {
    let dir = tempfile::tempdir().unwrap();
    let (work, oracle) = merge_pair(dir.path());
    stop_merge(&work);
    let failed = git_raw(&oracle, &["merge", "topic"]);
    assert!(!failed.status.success(), "oracle merge must conflict");

    for directory in [&work, &oracle] {
        git(directory, &["add", "notes"]);
    }
    assert!(git(&oracle, &["merge", "--abort"]).status.success());
    assert!(
        !oracle.join("notes").exists(),
        "oracle sanity: Git removes the staged untracked file"
    );

    let _ = history::abort(&recovery(&work), HistoryKind::Merge);
    assert!(
        !work.join("notes").exists(),
        "abort left an untracked file that Git removes"
    );
}

/// MEDIUM: if the user stages a pre-existing untracked file and then deletes it, abort must keep
/// the deletion. git2 resurrects the before-view bytes.
#[test]
fn abort_does_not_resurrect_a_deleted_staged_untracked_file() {
    let dir = tempfile::tempdir().unwrap();
    let (work, oracle) = merge_pair(dir.path());
    stop_merge(&work);
    let failed = git_raw(&oracle, &["merge", "topic"]);
    assert!(!failed.status.success(), "oracle merge must conflict");

    for directory in [&work, &oracle] {
        git(directory, &["add", "notes"]);
        fs::remove_file(directory.join("notes")).unwrap();
    }
    assert!(git(&oracle, &["merge", "--abort"]).status.success());
    assert!(
        !oracle.join("notes").exists(),
        "oracle sanity: Git keeps the user's deletion"
    );

    let _ = history::abort(&recovery(&work), HistoryKind::Merge);
    assert!(
        !work.join("notes").exists(),
        "abort resurrected a staged-untracked file the user deleted"
    );
}

/// A skip-worktree file whose copy exists on disk is user data even though `git status` hides it.
#[test]
fn rollback_refuses_a_skip_worktree_file_that_exists_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let main = worktree_main(dir.path());
    let target = dir.path().join("skip");
    crash_worktree_add(&main, &target, "victim");
    create_worktree_at_recorded_path(&main, &target, "victim");

    git(&target, &["update-index", "--skip-worktree", "base.txt"]);
    fs::write(target.join("base.txt"), b"precious\n").unwrap();
    assert!(
        git_raw(&target, &["status", "--porcelain=v1", "-z"])
            .stdout
            .is_empty(),
        "oracle sanity: skip-worktree hides the edit from status"
    );

    assert_rollback_refuses(&main, &target, "local changes or commits");
    assert_eq!(fs::read(target.join("base.txt")).unwrap(), b"precious\n");
}

/// An ignored file is user data even though ordinary status output omits it.
#[test]
fn rollback_refuses_a_worktree_holding_an_ignored_file() {
    let dir = tempfile::tempdir().unwrap();
    let main = worktree_main(dir.path());
    let target = dir.path().join("ignored");
    crash_worktree_add(&main, &target, "victim");
    create_worktree_at_recorded_path(&main, &target, "victim");

    fs::write(main.join(".git/info/exclude"), b"secret-*\n").unwrap();
    fs::write(target.join("secret-notes"), b"user data\n").unwrap();
    assert!(
        git_raw(
            &target,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"]
        )
        .stdout
        .is_empty(),
        "oracle sanity: the ignored file is hidden without --ignored"
    );

    assert_rollback_refuses(&main, &target, "local changes or commits");
    assert_eq!(
        fs::read(target.join("secret-notes")).unwrap(),
        b"user data\n"
    );
}

/// A submodule with `ignore = all` hides dirty content from status unless `--ignore-submodules=none`.
#[test]
fn rollback_refuses_a_worktree_holding_dirty_submodule_content() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    git(&source, &["config", "user.name", "zz review"]);
    git(&source, &["config", "user.email", "zz@example.invalid"]);
    fs::write(source.join("inside.txt"), b"inside\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "inside"]);

    let main = worktree_main(dir.path());
    git(
        &main,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            source.to_str().unwrap(),
            "sub",
        ],
    );
    git(&main, &["commit", "--quiet", "-m", "submodule"]);

    let target = dir.path().join("dirty-submodule");
    crash_worktree_add(&main, &target, "victim");
    create_worktree_at_recorded_path(&main, &target, "victim");
    git(
        &target,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--quiet",
        ],
    );
    fs::write(target.join("sub/inside.txt"), b"dirty submodule content\n").unwrap();
    git(&target, &["config", "submodule.sub.ignore", "all"]);
    assert!(
        git_raw(
            &target,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"]
        )
        .stdout
        .is_empty(),
        "oracle sanity: ignore=all hides dirty submodule content from status"
    );

    assert_rollback_refuses(&main, &target, "local changes or commits");
    assert_eq!(
        fs::read(target.join("sub/inside.txt")).unwrap(),
        b"dirty submodule content\n"
    );
}
