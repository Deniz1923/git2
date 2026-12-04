use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str], failpoint: Option<&str>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments).current_dir(directory);
    if let Some(fp) = failpoint {
        cmd.env("GIT2_TEST_FAILPOINT", fp);
    }
    cmd.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn stdout(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    fs::write(dir.path().join("base.txt"), b"base\n").unwrap();
    fs::create_dir_all(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub/child.txt"), b"child\n").unwrap();
    git(dir.path(), &["add", "--", "base.txt", "sub/child.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "initial"]);
    let adopt = git2(dir.path(), &["adopt"], None);
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    dir
}

#[test]
fn cli_restore_path_preview_apply_oplog_and_undo() {
    let dir = init_repo();
    fs::write(dir.path().join("base.txt"), b"dirty base\n").unwrap();
    let index_before = fs::read(dir.path().join(".git/index")).unwrap();
    let head_before = fs::read(dir.path().join(".git/git2/HEAD")).unwrap();

    let preview = git2(dir.path(), &["restore", "--dry-run", "base.txt"], None);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let preview_out = String::from_utf8(preview.stdout).unwrap();
    assert!(
        preview_out.contains("worktree base.txt"),
        "unexpected preview: {preview_out}"
    );
    assert_eq!(
        fs::read(dir.path().join("base.txt")).unwrap(),
        b"dirty base\n"
    );
    assert_eq!(
        fs::read(dir.path().join(".git/index")).unwrap(),
        index_before
    );
    assert_eq!(
        fs::read(dir.path().join(".git/git2/HEAD")).unwrap(),
        head_before
    );

    let applied = git2(dir.path(), &["restore", "base.txt"], None);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let applied_out = String::from_utf8(applied.stdout).unwrap();
    assert!(
        applied_out.starts_with("restored 1 path(s) at view ")
            && applied_out.contains(" as operation "),
        "unexpected output: {applied_out}"
    );
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"base\n");
    let oplog = String::from_utf8(git2(dir.path(), &["oplog"], None).stdout).unwrap();
    assert!(
        oplog.lines().any(|line| line.contains("git2:restore")),
        "missing restore operation: {oplog}"
    );

    let undone = git2(dir.path(), &["undo"], None);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(
        fs::read(dir.path().join("base.txt")).unwrap(),
        b"dirty base\n"
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_restore_staged_worktree_source_and_dash_paths() {
    let dir = init_repo();
    fs::write(dir.path().join("-dash.txt"), b"dash\n").unwrap();
    git(dir.path(), &["add", "--", "-dash.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "dash"]);

    fs::write(dir.path().join("-dash.txt"), b"staged dash\n").unwrap();
    git(dir.path(), &["add", "--", "-dash.txt"]);
    let staged = git2(
        dir.path(),
        &["restore", "--staged", "--", "-dash.txt"],
        None,
    );
    assert!(
        staged.status.success(),
        "{}",
        String::from_utf8_lossy(&staged.stderr)
    );
    assert!(git(dir.path(), &["diff", "--cached", "--name-only"]).is_empty());

    fs::write(dir.path().join("base.txt"), b"new base\n").unwrap();
    git(dir.path(), &["add", "--", "base.txt"]);
    fs::write(dir.path().join("base.txt"), b"newer base\n").unwrap();
    let both = git2(
        dir.path(),
        &["restore", "--staged", "--worktree", "--", "base.txt"],
        None,
    );
    assert!(
        both.status.success(),
        "{}",
        String::from_utf8_lossy(&both.stderr)
    );
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"base\n");
    assert!(git(dir.path(), &["diff", "--cached", "--name-only"]).is_empty());

    let from_subdir = Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(["restore", "child.txt"])
        .current_dir(dir.path().join("sub"))
        .output()
        .unwrap();
    assert!(
        from_subdir.status.success(),
        "{}",
        String::from_utf8_lossy(&from_subdir.stderr)
    );

    let source = git2(dir.path(), &["restore", "-s", "HEAD", "base.txt"], None);
    assert!(
        source.status.success(),
        "{}",
        String::from_utf8_lossy(&source.stderr)
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_restore_argument_errors_and_unmatched_path() {
    let dir = init_repo();
    let view = String::from_utf8(git2(dir.path(), &["checkpoint"], None).stdout)
        .unwrap()
        .trim()
        .rsplit_once(" as view ")
        .unwrap()
        .1
        .to_owned();

    let combined = git2(
        dir.path(),
        &["restore", "--view", &view, "--source", "HEAD", "base.txt"],
        None,
    );
    assert!(!combined.status.success());
    let stderr = String::from_utf8_lossy(&combined.stderr);
    assert!(
        stderr.contains("cannot be used with") || stderr.contains("conflict"),
        "unexpected clap error: {stderr}"
    );

    let with_flag = git2(dir.path(), &["restore", "--view", &view, "--staged"], None);
    assert!(!with_flag.status.success());

    let with_worktree = git2(
        dir.path(),
        &["restore", "--view", &view, "--worktree", "base.txt"],
        None,
    );
    assert!(!with_worktree.status.success());

    let no_paths = git2(dir.path(), &["restore"], None);
    assert!(!no_paths.status.success());
    assert!(String::from_utf8_lossy(&no_paths.stderr).contains("usage: git2 restore"));

    let missing = git2(dir.path(), &["restore", "no-such-file"], None);
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("did not match"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"base\n");
}

#[test]
fn cli_restore_refuses_pending_transaction() {
    let dir = init_repo();
    fs::write(dir.path().join("base.txt"), b"dirty\n").unwrap();
    let crashed = git2(
        dir.path(),
        &["restore", "base.txt"],
        Some("abort:after_prepare"),
    );
    assert!(!crashed.status.success());
    assert!(dir.path().join(".git/git2/pending/active").is_file());

    let blocked = git2(dir.path(), &["restore", "base.txt"], None);
    assert!(!blocked.status.success());
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("pending transaction"),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    let rec = git2(dir.path(), &["recover"], None);
    assert!(rec.status.success());
    assert_eq!(fs::read(dir.path().join("base.txt")).unwrap(), b"dirty\n");
}

#[test]
fn cli_restore_executable_from_source_matches_git_mode() {
    let dir = init_repo();
    fs::write(dir.path().join("script.sh"), b"echo one\n").unwrap();
    git(dir.path(), &["add", "--", "script.sh"]);
    git(dir.path(), &["commit", "-q", "-m", "script"]);

    fs::set_permissions(
        dir.path().join("script.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    fs::write(dir.path().join("script.sh"), b"echo two\n").unwrap();
    git(dir.path(), &["add", "--", "script.sh"]);
    git(dir.path(), &["commit", "-q", "-m", "script exec"]);

    fs::set_permissions(
        dir.path().join("script.sh"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    fs::write(dir.path().join("script.sh"), b"echo dirty\n").unwrap();
    let out = git2(
        dir.path(),
        &[
            "restore",
            "--staged",
            "--worktree",
            "-s",
            "HEAD~1",
            "script.sh",
        ],
        None,
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(dir.path().join("script.sh")).unwrap(),
        b"echo one\n"
    );
    assert_eq!(
        fs::symlink_metadata(dir.path().join("script.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_restore_view_noop_keeps_ignored_directories() {
    let dir = init_repo();
    fs::write(dir.path().join(".gitignore"), b"ignored/\nempty-ignored/\n").unwrap();
    git(dir.path(), &["add", ".gitignore"]);
    git(dir.path(), &["commit", "-q", "-m", "ignore dirs"]);
    fs::create_dir_all(dir.path().join("ignored/inner")).unwrap();
    fs::write(dir.path().join("ignored/secret"), b"precious\n").unwrap();
    fs::create_dir(dir.path().join("empty-ignored")).unwrap();

    let checkpoint = stdout(&git2(dir.path(), &["checkpoint"], None));
    let view = checkpoint.split_whitespace().last().unwrap().to_owned();
    assert!(
        view.len() == 64 && view.bytes().all(|b| b.is_ascii_hexdigit()),
        "unexpected checkpoint output: {checkpoint}"
    );
    assert_eq!(
        stdout(&git2(
            dir.path(),
            &["restore", "--view", &view, "--dry-run"],
            None
        )),
        "no changes\n"
    );
    let applied = stdout(&git2(dir.path(), &["restore", "--view", &view], None));
    assert!(
        applied.starts_with("restored view ") && applied.contains(" as operation "),
        "unexpected restore output: {applied}"
    );
    assert_eq!(
        fs::read(dir.path().join("ignored/secret")).unwrap(),
        b"precious\n"
    );
    assert!(dir.path().join("ignored/inner").is_dir());
    assert!(dir.path().join("empty-ignored").is_dir());
    assert!(
        !dir.path().join(".git/git2/pending/active").exists(),
        "restore left a pending transaction"
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn restore_without_adoption_reports_how_to_adopt() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(dir.path().join("a.txt"), b"base\n").unwrap();
    git(dir.path(), &["add", "a.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "base"]);
    fs::write(dir.path().join("a.txt"), b"changed\n").unwrap();

    let output = git2(dir.path(), &["restore", "--", "a.txt"], None);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("git2 adopt"), "{stderr}");
}

fn init_ignore_repo(directory: &Path) {
    git(directory, &["init", "--quiet", "-b", "main"]);
    fs::write(directory.join(".gitignore"), b"*.log\nbuild/\n").unwrap();
    fs::write(directory.join("tracked.log"), b"tracked\n").unwrap();
    fs::write(directory.join("f"), b"f\n").unwrap();
    git(directory, &["add", "-f", ".gitignore", "tracked.log", "f"]);
    git(directory, &["commit", "-q", "-m", "initial"]);
}

fn add_ignore_untracked(directory: &Path) {
    fs::write(directory.join("secret.log"), b"secret\n").unwrap();
    fs::create_dir(directory.join("build")).unwrap();
    fs::write(directory.join("build/o"), b"object\n").unwrap();
    fs::write(directory.join("x.tmp"), b"temporary\n").unwrap();
}

fn status(directory: &Path) -> String {
    git(
        directory,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
}

fn view_id(output: &str) -> String {
    output
        .split("as view ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn cli_restore_gitignore_reconciles_visibility_and_undo_keeps_untracked_files() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        init_ignore_repo(directory);
        add_ignore_untracked(directory);
    }
    let adopt = stdout(&git2(ours.path(), &["adopt"], None));
    let _ = view_id(&adopt);
    for directory in [ours.path(), theirs.path()] {
        fs::write(directory.join(".gitignore"), b"*.tmp\n").unwrap();
    }

    let restored = git2(ours.path(), &["restore", ".gitignore"], None);
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    git(theirs.path(), &["restore", ".gitignore"]);
    assert_eq!(
        fs::read(ours.path().join(".gitignore")).unwrap(),
        b"*.log\nbuild/\n"
    );
    assert_eq!(status(ours.path()), status(theirs.path()));
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(ours.path().join(path).is_file(), "{path}");
    }
    assert!(!ours.path().join(".git/git2/pending/active").exists());

    let undone = git2(ours.path(), &["undo"], None);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(
        fs::read(ours.path().join(".gitignore")).unwrap(),
        b"*.tmp\n"
    );
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(ours.path().join(path).is_file(), "{path}");
    }
    git(ours.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_checkout_path_from_revision_reconciles_gitignore_visibility() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        init_ignore_repo(directory);
        git(directory, &["checkout", "-q", "-b", "other"]);
        fs::write(directory.join(".gitignore"), b"*.tmp\n").unwrap();
        git(directory, &["add", ".gitignore"]);
        git(directory, &["commit", "-q", "-m", "other rules"]);
        git(directory, &["checkout", "-q", "main"]);
        add_ignore_untracked(directory);
    }
    stdout(&git2(ours.path(), &["adopt"], None));

    let checked = git2(
        ours.path(),
        &["checkout", "other", "--", ".gitignore"],
        None,
    );
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    git(theirs.path(), &["checkout", "other", "--", ".gitignore"]);
    assert_eq!(
        fs::read(ours.path().join(".gitignore")).unwrap(),
        b"*.tmp\n"
    );
    assert_eq!(status(ours.path()), status(theirs.path()));
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(ours.path().join(path).is_file(), "{path}");
    }

    let undone = git2(ours.path(), &["undo"], None);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(
        fs::read(ours.path().join(".gitignore")).unwrap(),
        b"*.log\nbuild/\n"
    );
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(ours.path().join(path).is_file(), "{path}");
    }
    git(ours.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_restore_source_staged_and_worktree_reconciles_gitignore_visibility() {
    let ours = tempfile::tempdir().unwrap();
    let theirs = tempfile::tempdir().unwrap();
    for directory in [ours.path(), theirs.path()] {
        init_ignore_repo(directory);
        git(directory, &["checkout", "-q", "-b", "other"]);
        fs::write(directory.join(".gitignore"), b"*.tmp\n").unwrap();
        git(directory, &["add", ".gitignore"]);
        git(directory, &["commit", "-q", "-m", "other rules"]);
        git(directory, &["checkout", "-q", "main"]);
        add_ignore_untracked(directory);
    }
    stdout(&git2(ours.path(), &["adopt"], None));

    let restored = git2(
        ours.path(),
        &[
            "restore",
            "--source",
            "other",
            "--staged",
            "--worktree",
            ".gitignore",
        ],
        None,
    );
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    git(
        theirs.path(),
        &[
            "restore",
            "--source",
            "other",
            "--staged",
            "--worktree",
            ".gitignore",
        ],
    );
    assert_eq!(
        fs::read(ours.path().join(".gitignore")).unwrap(),
        b"*.tmp\n"
    );
    assert_eq!(
        git(ours.path(), &["ls-files", "--stage", "-z"]),
        git(theirs.path(), &["ls-files", "--stage", "-z"])
    );
    assert_eq!(status(ours.path()), status(theirs.path()));
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(ours.path().join(path).is_file(), "{path}");
    }

    let undone = git2(ours.path(), &["undo"], None);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(
        fs::read(ours.path().join(".gitignore")).unwrap(),
        b"*.log\nbuild/\n"
    );
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(ours.path().join(path).is_file(), "{path}");
    }
    git(ours.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_restore_view_path_reconciles_gitignore_visibility_and_redo() {
    let dir = tempfile::tempdir().unwrap();
    init_ignore_repo(dir.path());
    add_ignore_untracked(dir.path());
    let adopt = stdout(&git2(dir.path(), &["adopt"], None));
    let old_view = view_id(&adopt);
    fs::write(dir.path().join(".gitignore"), b"*.tmp\n").unwrap();
    let checkpoint = stdout(&git2(dir.path(), &["checkpoint"], None));
    let new_view = view_id(&checkpoint);
    git(dir.path(), &["checkout", "--", ".gitignore"]);

    let restored = git2(
        dir.path(),
        &["restore", "--view", &new_view, "--", ".gitignore"],
        None,
    );
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );
    assert_eq!(fs::read(dir.path().join(".gitignore")).unwrap(), b"*.tmp\n");
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(dir.path().join(path).is_file(), "{path}");
    }
    assert!(!dir.path().join(".git/git2/pending/active").exists());

    let undone = git2(dir.path(), &["undo"], None);
    assert!(
        undone.status.success(),
        "{}",
        String::from_utf8_lossy(&undone.stderr)
    );
    assert_eq!(
        fs::read(dir.path().join(".gitignore")).unwrap(),
        b"*.log\nbuild/\n"
    );
    let redone = git2(dir.path(), &["redo"], None);
    assert!(
        redone.status.success(),
        "{}",
        String::from_utf8_lossy(&redone.stderr)
    );
    assert_eq!(fs::read(dir.path().join(".gitignore")).unwrap(), b"*.tmp\n");
    for path in ["secret.log", "build/o", "x.tmp"] {
        assert!(dir.path().join(path).is_file(), "{path}");
    }
    let _ = old_view;
    git(dir.path(), &["fsck", "--full", "--strict"]);
}
