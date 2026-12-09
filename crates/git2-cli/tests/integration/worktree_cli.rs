//! End-to-end proof for `git2 worktree` delegation and sidecar-safe removal.
//!
//! Git is the oracle for list output, refs, status, and `git fsck --full --strict`.
//! The recovery sidecar is checked with git2's own read-only `verify` and `oplog`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git2_os(directory: &Path, arguments: &[&OsStr], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "CLI Test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid");
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let owned: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    git2_os(directory, &refs, extra_env)
}

fn git_allow(directory: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "CLI Test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid")
        .output()
        .expect("git must be installed for CLI fixtures")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = git_allow(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn fsck(directory: &Path) {
    let output = git_allow(directory, &["fsck", "--full", "--strict"]);
    assert!(
        output.status.success(),
        "git fsck failed in {}: {}",
        directory.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("human output is UTF-8")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct MainRepo {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

fn main_repo() -> MainRepo {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    git(&path, &["init", "--quiet", "-b", "main"]);
    git(&path, &["config", "user.name", "CLI Test"]);
    git(&path, &["config", "user.email", "cli@example.invalid"]);
    fs::write(path.join("base.txt"), b"base\n").unwrap();
    git(&path, &["add", "base.txt"]);
    git(&path, &["commit", "--quiet", "-m", "base"]);
    let adopt = git2(&path, &["adopt"], &[]);
    assert!(adopt.status.success(), "{}", stderr(&adopt));
    MainRepo { _dir: dir, path }
}

/// Find the `<common>/worktrees/<id>` name whose `gitdir` points at `worktree`.
fn admin_id(main: &Path, worktree: &Path) -> OsString {
    let target = fs::canonicalize(worktree).unwrap();
    for entry in fs::read_dir(main.join(".git/worktrees")).unwrap() {
        let entry = entry.unwrap();
        if !entry.file_type().unwrap().is_dir() {
            continue;
        }
        let bytes = fs::read(entry.path().join("gitdir")).unwrap();
        let bytes = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        let dot_git = PathBuf::from(OsStr::from_bytes(bytes));
        let candidate = dot_git.parent().unwrap();
        if fs::canonicalize(candidate).ok().as_deref() == Some(target.as_path()) {
            return entry.file_name();
        }
    }
    panic!("no admin directory for {}", worktree.display());
}

fn archives(main: &Path) -> Vec<PathBuf> {
    let dir = main.join(".git/git2-archives");
    match fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "git2a"))
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn branch_exists(main: &Path, branch: &str) -> bool {
    git_allow(
        main,
        &["show-ref", "--verify", &format!("refs/heads/{branch}")],
    )
    .status
    .success()
}

#[test]
fn add_adopts_and_undo_removes_the_created_branch_after_removal() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("wt");
    let worktree_arg = worktree.to_str().unwrap();

    let added = git2(
        &main.path,
        &["worktree", "add", "-b", "topic", worktree_arg],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    let out = stdout(&added);
    assert!(out.contains("adopted worktree"), "{out}");
    assert!(branch_exists(&main.path, "topic"));

    let id = admin_id(&main.path, &worktree);
    let sidecar = main.path.join(".git/worktrees").join(&id).join("git2");
    assert!(sidecar.is_dir());

    let verified = git2(&worktree, &["verify"], &[("PATH", "")]);
    assert!(verified.status.success(), "{}", stderr(&verified));

    let listed = git2(&main.path, &["worktree", "list"], &[]);
    assert!(listed.status.success());
    assert!(stdout(&listed).contains(worktree_arg));

    let removed = git2(&main.path, &["worktree", "remove", worktree_arg], &[]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!worktree.exists());
    assert!(!sidecar.exists());
    let out = stdout(&removed);
    assert!(out.contains("archived recovery sidecar to"), "{out}");
    assert!(out.contains("restore with: git2 sidecar import"), "{out}");
    let archives = archives(&main.path);
    assert_eq!(archives.len(), 1, "{archives:?}");
    let name = archives[0].file_name().unwrap().to_string_lossy();
    assert!(name.starts_with("worktree-wt-"), "{name}");
    assert!(name.ends_with(".git2a"), "{name}");

    // The created branch is now undoable because no worktree checks it out.
    let undone = git2(&main.path, &["undo"], &[]);
    assert!(undone.status.success(), "{}", stderr(&undone));
    assert!(!branch_exists(&main.path, "topic"));
    fsck(&main.path);
}

#[test]
fn add_no_adopt_leaves_the_new_worktree_unadopted() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("plain");

    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "--no-adopt",
            "-b",
            "plain",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    assert!(stdout(&added).contains("without adoption"));
    assert!(branch_exists(&main.path, "plain"));

    let id = admin_id(&main.path, &worktree);
    assert!(
        !main
            .path
            .join(".git/worktrees")
            .join(id)
            .join("git2")
            .exists()
    );
    fsck(&main.path);
}

#[test]
fn list_output_matches_git_exactly() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("listed");
    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "listed",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));

    for arguments in [
        &["worktree", "list"][..],
        &["worktree", "list", "--porcelain"][..],
        &["worktree", "list", "--porcelain", "-z"][..],
    ] {
        let ours = git2(&main.path, arguments, &[]);
        assert!(ours.status.success(), "{}", stderr(&ours));
        let theirs = git(&main.path, arguments);
        assert_eq!(ours.stdout, theirs.stdout, "{arguments:?}");
    }

    // `lock`/`unlock` are admin-only passthroughs.
    let locked = git2(
        &main.path,
        &[
            "worktree",
            "lock",
            "--reason",
            "held",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(locked.status.success(), "{}", stderr(&locked));
    let listing =
        String::from_utf8_lossy(&git(&main.path, &["worktree", "list", "--porcelain"]).stdout)
            .into_owned();
    assert!(listing.contains("locked held"), "{listing}");
    let unlocked = git2(
        &main.path,
        &["worktree", "unlock", worktree.to_str().unwrap()],
        &[],
    );
    assert!(unlocked.status.success(), "{}", stderr(&unlocked));
    let listing =
        String::from_utf8_lossy(&git(&main.path, &["worktree", "list", "--porcelain"]).stdout)
            .into_owned();
    assert!(!listing.contains("locked"), "{listing}");
    fsck(&main.path);
}

#[test]
fn remove_discard_recovery_skips_archiving() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("discard");
    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "discard",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    let id = admin_id(&main.path, &worktree);
    assert!(
        main.path
            .join(".git/worktrees")
            .join(id)
            .join("git2")
            .is_dir()
    );

    let removed = git2(
        &main.path,
        &[
            "worktree",
            "remove",
            "--discard-recovery",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(!stdout(&removed).contains("archived recovery sidecar"));
    assert!(archives(&main.path).is_empty());
    assert!(!worktree.exists());
    fsck(&main.path);
}

#[test]
fn prune_works_offline_regardless_of_locale() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("locale-pruned");
    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "locale-pruned",
            worktree.to_str().unwrap(),
        ],
        &[("PATH", "")],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    fs::remove_dir_all(&worktree).unwrap();

    let pruned = git2(
        &main.path,
        &["worktree", "prune"],
        &[("PATH", ""), ("LC_ALL", "tr_TR.UTF-8"), ("LANGUAGE", "tr")],
    );
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    assert_eq!(archives(&main.path).len(), 1);
    fsck(&main.path);
}

#[test]
fn prune_archives_and_the_archive_imports_into_a_readded_worktree() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("pruned");
    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "pruned",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    let id = admin_id(&main.path, &worktree);
    let sidecar = main.path.join(".git/worktrees").join(&id).join("git2");
    assert!(sidecar.is_dir());

    // Simulate a manual worktree deletion; the admin directory and sidecar remain.
    fs::remove_dir_all(&worktree).unwrap();
    let pruned = git2(&main.path, &["worktree", "prune"], &[]);
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    assert!(stdout(&pruned).contains("archived recovery sidecar to"));
    assert!(!sidecar.exists());
    let archives = archives(&main.path);
    assert_eq!(archives.len(), 1, "{archives:?}");
    let archive = &archives[0];

    // Re-add the branch at a new path without adoption, then restore the archive.
    let restored = parent.path().join("restored");
    let readded = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "--no-adopt",
            restored.to_str().unwrap(),
            "pruned",
        ],
        &[],
    );
    assert!(readded.status.success(), "{}", stderr(&readded));

    let imported = git2(
        &restored,
        &["sidecar", "import", archive.to_str().unwrap()],
        &[("PATH", "")],
    );
    assert!(imported.status.success(), "{}", stderr(&imported));
    assert!(stdout(&imported).contains("imported sidecar"));

    let verified = git2(&restored, &["verify"], &[("PATH", "")]);
    assert!(verified.status.success(), "{}", stderr(&verified));
    let oplog = git2(&restored, &["oplog"], &[("PATH", "")]);
    assert!(oplog.status.success(), "{}", stderr(&oplog));
    assert!(stdout(&oplog).contains("adopt"));
    fsck(&main.path);
    fsck(&restored);
}

#[test]
fn remove_refuses_the_current_worktree_before_archiving() {
    let main = main_repo();
    let before_archives = archives(&main.path);

    let removed = git2(&main.path, &["worktree", "remove", "."], &[]);
    assert!(!removed.status.success());
    assert!(
        stderr(&removed).contains("current worktree"),
        "{}",
        stderr(&removed)
    );
    assert!(main.path.join(".git/git2").is_dir());
    assert_eq!(archives(&main.path), before_archives);
    fsck(&main.path);
}

#[test]
fn archive_failure_refuses_removal_and_changes_nothing() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("kept");
    let added = git2(
        &main.path,
        &["worktree", "add", "-b", "kept", worktree.to_str().unwrap()],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    let id = admin_id(&main.path, &worktree);
    let sidecar = main.path.join(".git/worktrees").join(&id).join("git2");
    let archive_dir = main.path.join(".git/git2-archives");
    fs::create_dir(&archive_dir).unwrap();
    fs::set_permissions(&archive_dir, fs::Permissions::from_mode(0o500)).unwrap();

    let removed = git2(
        &main.path,
        &["worktree", "remove", worktree.to_str().unwrap()],
        &[],
    );
    assert!(!removed.status.success());
    assert!(worktree.exists());
    assert!(sidecar.is_dir());
    assert!(archives(&main.path).is_empty());
    let listed = git(&main.path, &["worktree", "list"]);
    assert!(String::from_utf8_lossy(&listed.stdout).contains("kept"));

    fs::set_permissions(&archive_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fsck(&main.path);
}

#[test]
fn move_keeps_the_sidecar_valid() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("before-move");
    let moved = parent.path().join("after-move");
    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "moving",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    let id = admin_id(&main.path, &worktree);
    let sidecar = main.path.join(".git/worktrees").join(&id).join("git2");
    assert!(sidecar.is_dir());

    let outcome = git2(
        &main.path,
        &[
            "worktree",
            "move",
            worktree.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
        &[],
    );
    assert!(outcome.status.success(), "{}", stderr(&outcome));
    assert!(!worktree.exists());
    assert!(moved.exists());
    assert!(sidecar.is_dir(), "admin directory must not move");
    assert_eq!(admin_id(&main.path, &moved), id);

    let verified = git2(&moved, &["verify"], &[("PATH", "")]);
    assert!(verified.status.success(), "{}", stderr(&verified));
    let oplog = git2(&moved, &["oplog"], &[("PATH", "")]);
    assert!(oplog.status.success(), "{}", stderr(&oplog));
    assert!(stdout(&oplog).contains("adopt"));
    fsck(&main.path);
    fsck(&moved);
}

#[test]
fn non_utf8_worktree_path_is_added_adopted_and_listed_byte_exactly() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let name = OsStr::from_bytes(b"raw-\xff\t name");
    let worktree = parent.path().join(name);

    let added = git2_os(
        &main.path,
        &[
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--no-adopt"),
            OsStr::new("-b"),
            OsStr::new("raw"),
            worktree.as_os_str(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));

    let adopted = git2_os(&worktree, &[OsStr::new("adopt")], &[]);
    assert!(adopted.status.success(), "{}", stderr(&adopted));
    let verified = git2(&worktree, &["verify"], &[("PATH", "")]);
    assert!(verified.status.success(), "{}", stderr(&verified));

    let ours = git2_os(
        &main.path,
        &[
            OsStr::new("worktree"),
            OsStr::new("list"),
            OsStr::new("--porcelain"),
            OsStr::new("-z"),
        ],
        &[],
    );
    assert!(ours.status.success(), "{}", stderr(&ours));
    let theirs = git(&main.path, &["worktree", "list", "--porcelain", "-z"]);
    assert_eq!(ours.stdout, theirs.stdout);
    fsck(&main.path);
}

#[cfg(debug_assertions)]
#[test]
fn add_and_remove_recover_after_a_pending_failpoint() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("failpoint");
    let pending = main.path.join(".git/git2/pending/delegated");

    let crashed_add = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "failpoint",
            worktree.to_str().unwrap(),
        ],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed_add.status.success(), "child should abort");
    assert!(pending.is_file());
    assert!(!worktree.exists());
    assert!(!branch_exists(&main.path, "failpoint"));

    let recovered = git2(&main.path, &["recover"], &[]);
    assert!(recovered.status.success(), "{}", stderr(&recovered));
    assert!(!pending.exists());
    assert!(!branch_exists(&main.path, "failpoint"));
    assert!(!worktree.exists());

    // A crash after the remove preparation leaves the target and its archive intact.
    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "failpoint",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    let crashed_remove = git2(
        &main.path,
        &["worktree", "remove", worktree.to_str().unwrap()],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed_remove.status.success(), "child should abort");
    assert!(pending.is_file());
    assert!(worktree.exists());
    assert_eq!(archives(&main.path).len(), 1);

    let recovered = git2(&main.path, &["recover"], &[]);
    assert!(recovered.status.success(), "{}", stderr(&recovered));
    assert!(!pending.exists());
    assert!(worktree.exists());
    fsck(&main.path);
}

#[cfg(debug_assertions)]
#[test]
fn remove_refuses_a_target_with_a_pending_transaction() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("pending");
    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "pending",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));

    // Abort after the pending record is durable but before any action runs.
    fs::write(worktree.join("staged.txt"), b"staged\n").unwrap();
    let crashed = git2(
        &worktree,
        &["add", "staged.txt"],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "child should abort");
    let id = admin_id(&main.path, &worktree);
    let pending = main
        .path
        .join(".git/worktrees")
        .join(id)
        .join("git2/pending/active");
    assert!(pending.is_file());

    let removed = git2(
        &main.path,
        &["worktree", "remove", worktree.to_str().unwrap()],
        &[],
    );
    assert!(!removed.status.success());
    assert!(
        stderr(&removed).contains("pending transaction"),
        "{}",
        stderr(&removed)
    );
    assert!(worktree.exists());
    assert!(pending.is_file());
    assert!(archives(&main.path).is_empty());
    fsck(&main.path);
}

#[test]
fn remove_from_a_subdirectory_uses_the_callers_relative_path() {
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("a/b");
    fs::create_dir_all(&base).unwrap();
    let repo = base.join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    git(&repo, &["config", "user.name", "CLI Test"]);
    git(&repo, &["config", "user.email", "cli@example.invalid"]);
    fs::write(repo.join("root.txt"), b"root\n").unwrap();
    git(&repo, &["add", "root.txt"]);
    git(&repo, &["commit", "--quiet", "-m", "base"]);
    let adopt = git2(&repo, &["adopt"], &[]);
    assert!(adopt.status.success(), "{}", stderr(&adopt));
    git(&repo, &["branch", "t"]);

    let intended = base.join("t");
    let other = base.parent().unwrap().join("t");
    let added = git2(
        &repo,
        &["worktree", "add", intended.to_str().unwrap(), "t"],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    let added = git2(
        &repo,
        &["worktree", "add", other.to_str().unwrap(), "-b", "other"],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));

    fs::create_dir(repo.join("sub")).unwrap();
    let removed = git2(&repo.join("sub"), &["worktree", "remove", "../../t"], &[]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert!(
        !intended.exists(),
        "the caller-relative worktree was not removed"
    );
    assert!(
        other.exists(),
        "the repository-root-relative worktree was removed"
    );
}

#[test]
fn remove_with_relative_paths_still_archives_the_sidecar() {
    let root = tempfile::tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    git(&repo, &["config", "user.name", "CLI Test"]);
    git(&repo, &["config", "user.email", "cli@example.invalid"]);
    fs::write(repo.join("root.txt"), b"root\n").unwrap();
    git(&repo, &["add", "root.txt"]);
    git(&repo, &["commit", "--quiet", "-m", "base"]);
    git(&repo, &["config", "worktree.useRelativePaths", "true"]);
    git(&repo, &["branch", "side"]);
    let adopt = git2(&repo, &["adopt"], &[]);
    assert!(adopt.status.success(), "{}", stderr(&adopt));

    let worktree = root.path().join("wt-side");
    let added = git2(&repo, &["worktree", "add", "../wt-side", "side"], &[]);
    assert!(added.status.success(), "{}", stderr(&added));
    let admin = fs::read_dir(repo.join(".git/worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(admin.join("git2").is_dir(), "worktree was not adopted");

    let removed = git2(
        &repo,
        &["worktree", "remove", worktree.to_str().unwrap()],
        &[],
    );
    assert!(removed.status.success(), "{}", stderr(&removed));
    assert_eq!(
        archives(&repo).len(),
        1,
        "relative gitdir paths skipped sidecar archiving"
    );
}

#[cfg(debug_assertions)]
#[test]
fn rollback_after_a_killed_add_removes_an_empty_target_directory() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("early");
    let crashed = git2(
        &main.path,
        &["worktree", "add", "-b", "early", worktree.to_str().unwrap()],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "failpoint should abort");
    assert!(main.path.join(".git/git2/pending/delegated").exists());
    // Git creates the target directory before it writes the admin entry.
    fs::create_dir(&worktree).unwrap();

    let rolled = git2(&main.path, &["recover", "--rollback"], &[]);
    assert!(rolled.status.success(), "{}", stderr(&rolled));
    assert!(!main.path.join(".git/git2/pending/delegated").exists());
    assert!(
        !worktree.exists(),
        "empty created directory survived rollback"
    );
    assert!(!branch_exists(&main.path, "early"));
    fsck(&main.path);
}

#[cfg(debug_assertions)]
#[test]
fn rollback_refuses_an_unproven_nonempty_created_directory() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("unproven");
    let crashed = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "unproven",
            worktree.to_str().unwrap(),
        ],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "failpoint should abort");
    fs::create_dir(&worktree).unwrap();
    fs::write(worktree.join("user.txt"), b"user data\n").unwrap();

    let refused = git2(&main.path, &["recover", "--rollback"], &[]);
    assert!(!refused.status.success());
    assert!(
        stderr(&refused).contains("not a linked worktree created by this command"),
        "{}",
        stderr(&refused)
    );
    assert_eq!(fs::read(worktree.join("user.txt")).unwrap(), b"user data\n");
    assert!(main.path.join(".git/git2/pending/delegated").exists());
}

#[cfg(debug_assertions)]
#[test]
fn rollback_after_a_killed_add_removes_the_created_worktree() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("topic");
    let crashed = git2(
        &main.path,
        &["worktree", "add", "-b", "topic", worktree.to_str().unwrap()],
        &[("GIT2_TEST_FAILPOINT", "abort:after_operation_write")],
    );
    assert!(!crashed.status.success(), "failpoint should abort");
    assert!(main.path.join(".git/git2/pending/delegated").exists());
    assert!(worktree.exists());
    assert!(branch_exists(&main.path, "topic"));

    let rolled = git2(&main.path, &["recover", "--rollback"], &[]);
    assert!(rolled.status.success(), "{}", stderr(&rolled));
    assert!(!main.path.join(".git/git2/pending/delegated").exists());
    assert!(!worktree.exists(), "created worktree survived rollback");
    assert!(!branch_exists(&main.path, "topic"));
    fsck(&main.path);
}

#[test]
fn prune_dry_run_writes_no_archive() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("dry-run");
    let added = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "dry-run",
            worktree.to_str().unwrap(),
        ],
        &[],
    );
    assert!(added.status.success(), "{}", stderr(&added));
    fs::remove_dir_all(&worktree).unwrap();
    let before = archives(&main.path).len();

    let preview = git2(&main.path, &["worktree", "prune", "--dry-run"], &[]);
    assert!(preview.status.success(), "{}", stderr(&preview));
    assert_eq!(
        archives(&main.path).len(),
        before,
        "prune --dry-run exported a sidecar archive"
    );
    assert!(!main.path.join(".git/git2/pending/delegated").exists());
}

#[cfg(debug_assertions)]
#[test]
fn rollback_uses_the_recorded_path_and_refuses_user_edits() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let target = parent.path().join("my dir");
    let sibling = parent.path().join("my");
    fs::create_dir(&sibling).unwrap();
    git(&sibling, &["init", "--quiet", "-b", "main"]);
    git(&sibling, &["config", "user.name", "CLI Test"]);
    git(&sibling, &["config", "user.email", "cli@example.invalid"]);
    fs::write(sibling.join("keep.txt"), b"keep\n").unwrap();
    git(&sibling, &["add", "keep.txt"]);
    git(&sibling, &["commit", "--quiet", "-m", "sibling"]);

    let crashed = git2(
        &main.path,
        &["worktree", "add", "-b", "topic", target.to_str().unwrap()],
        &[("GIT2_TEST_FAILPOINT", "abort:after_operation_write")],
    );
    assert!(!crashed.status.success());
    assert!(target.exists());

    fs::write(target.join("base.txt"), b"user edit\n").unwrap();
    let refused = git2(&main.path, &["recover", "--rollback"], &[]);
    assert!(!refused.status.success(), "user edit must refuse rollback");
    assert!(target.exists());
    assert!(main.path.join(".git/git2/pending/delegated").exists());

    fs::write(target.join("base.txt"), b"base\n").unwrap();
    fs::create_dir(main.path.join("sub")).unwrap();
    let rolled = git2(&main.path.join("sub"), &["recover", "--rollback"], &[]);
    assert!(rolled.status.success(), "{}", stderr(&rolled));
    assert!(!target.exists(), "recorded target was not removed");
    assert!(
        sibling.join("keep.txt").exists(),
        "sibling repository was deleted"
    );
    assert!(!main.path.join(".git/git2/pending/delegated").exists());
}

#[cfg(debug_assertions)]
#[test]
fn crash_rollback_saves_a_gc_protected_rescue_view() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let worktree = parent.path().join("rescue");
    let crashed = git2(
        &main.path,
        &[
            "worktree",
            "add",
            "-b",
            "rescue",
            worktree.to_str().unwrap(),
        ],
        &[("GIT2_TEST_FAILPOINT", "abort:after_operation_write")],
    );
    assert!(!crashed.status.success());
    fs::write(main.path.join("keep.txt"), b"only copy\n").unwrap();

    let rolled = git2(&main.path, &["recover", "--rollback"], &[]);
    assert!(rolled.status.success(), "{}", stderr(&rolled));
    assert!(!main.path.join("keep.txt").exists());
    let text = stdout(&rolled);
    let rescue = text
        .lines()
        .find(|line| line.contains("saved the pre-rollback live state"))
        .expect("rollback did not print a rescue view")
        .split_whitespace()
        .skip_while(|word| *word != "view")
        .nth(1)
        .expect("rescue line has no view id")
        .trim_end_matches(';')
        .to_owned();

    let gc = git2(&main.path, &["gc"], &[]);
    assert!(gc.status.success(), "{}", stderr(&gc));
    let restored = git2(&main.path, &["restore", "--view", &rescue], &[]);
    assert!(restored.status.success(), "{}", stderr(&restored));
    assert_eq!(
        fs::read(main.path.join("keep.txt")).unwrap(),
        b"only copy\n"
    );
}

#[test]
fn all_worktree_subcommands_run_offline_with_empty_path() {
    let main = main_repo();
    let parent = tempfile::tempdir().unwrap();
    let wt = parent.path().join("offline-wt");
    let moved = parent.path().join("offline-wt-moved");
    let no_path = [("PATH", "")];

    let added = git2(
        &main.path,
        &["worktree", "add", "-b", "offline-wt", wt.to_str().unwrap()],
        &no_path,
    );
    assert!(added.status.success(), "{}", stderr(&added));
    assert!(wt.join("base.txt").exists());

    // Refuse checking out a branch already active in another worktree.
    let wt_dup = parent.path().join("dup");
    let dup = git2(
        &main.path,
        &["worktree", "add", wt_dup.to_str().unwrap(), "offline-wt"],
        &no_path,
    );
    assert!(!dup.status.success());

    let listed = git2(&main.path, &["worktree", "list", "--porcelain"], &no_path);
    assert!(listed.status.success(), "{}", stderr(&listed));
    assert!(stdout(&listed).contains("branch refs/heads/offline-wt"));

    let locked = git2(
        &main.path,
        &["worktree", "lock", "--reason", "pin", wt.to_str().unwrap()],
        &no_path,
    );
    assert!(locked.status.success(), "{}", stderr(&locked));

    // Removing locked worktree requires `-f -f`.
    let refused_rm = git2(
        &main.path,
        &["worktree", "remove", "-f", wt.to_str().unwrap()],
        &no_path,
    );
    assert!(!refused_rm.status.success());

    let unlocked = git2(
        &main.path,
        &["worktree", "unlock", wt.to_str().unwrap()],
        &no_path,
    );
    assert!(unlocked.status.success(), "{}", stderr(&unlocked));

    let moved_out = git2(
        &main.path,
        &[
            "worktree",
            "move",
            wt.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
        &no_path,
    );
    assert!(moved_out.status.success(), "{}", stderr(&moved_out));
    assert!(!wt.exists());
    assert!(moved.join("base.txt").exists());

    // Re-lock and remove with `-f -f`.
    assert!(
        git2(
            &main.path,
            &["worktree", "lock", moved.to_str().unwrap()],
            &no_path,
        )
        .status
        .success()
    );
    let forced_rm = git2(
        &main.path,
        &["worktree", "remove", "-f", "-f", moved.to_str().unwrap()],
        &no_path,
    );
    assert!(forced_rm.status.success(), "{}", stderr(&forced_rm));
    assert!(!moved.exists());
    assert_eq!(archives(&main.path).len(), 1);
    fsck(&main.path);
}
