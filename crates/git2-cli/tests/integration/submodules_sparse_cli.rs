//! End-to-end CLI coverage for opaque gitlinks and sparse checkouts with a regular index.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("run git2")
}

fn git2_isolated(directory: &Path, arguments: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid");
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git2(directory, arguments);
    assert!(
        output.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn stderr(directory: &Path, arguments: &[&str]) -> String {
    let output = git2(directory, arguments);
    assert!(
        !output.status.success(),
        "git2 {arguments:?} unexpectedly succeeded"
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn submodule_fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    fs::write(source.join("inside.txt"), b"first\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    git(&superproject, &["init", "--quiet", "-b", "main"]);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    let source_path = source.to_string_lossy();
    git(
        &superproject,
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
    git(&superproject, &["commit", "--quiet", "-m", "add submodule"]);
    fs::write(source.join("inside.txt"), b"second\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "second"]);
    let sub = superproject.join("sub");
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
    let second = String::from_utf8(git(&source, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    git(&sub, &["checkout", "--quiet", second.as_str()]);
    (dir, sub)
}

fn digest(path: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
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
                out.insert(
                    path.strip_prefix(root)
                        .unwrap()
                        .as_os_str()
                        .as_bytes()
                        .to_vec(),
                    fs::read(&path).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(path, path, &mut out);
    out
}

#[test]
fn checkout_of_an_unrelated_path_ignores_unselected_submodule_gitlinks() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    ok(superproject, &["adopt"]);
    fs::write(superproject.join("root.txt"), b"changed\n").unwrap();

    let output = git2(superproject, &["checkout", "HEAD", "--", "root.txt"]);
    assert!(
        output.status.success(),
        "checkout of root.txt failed because an unselected submodule exists: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read(superproject.join("root.txt")).unwrap(), b"root\n");
    git(superproject, &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_gitlink_status_add_commit_diff_show_reset_undo() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    let before = digest(&sub);

    ok(superproject, &["adopt"]);
    assert_eq!(
        ok(superproject, &["status", "-z"]),
        git(superproject, &["status", "--porcelain=v1", "-z"])
    );
    assert_eq!(ok(superproject, &["status", "-z"]), b" M sub\0");
    ok(superproject, &["add", "sub"]);
    assert_eq!(ok(superproject, &["status", "-z"]), b"M  sub\0");
    assert_eq!(
        digest(&sub),
        before,
        "CLI add must not touch the submodule worktree"
    );

    ok(superproject, &["commit", "-m", "bump"]);
    let head = String::from_utf8(git(superproject, &["rev-parse", "HEAD"])).unwrap();
    let tree = String::from_utf8(git(superproject, &["cat-file", "-p", "HEAD^{tree}"])).unwrap();
    assert!(tree.contains("160000 commit "));

    let diff = ok(superproject, &["diff", "HEAD~1", "HEAD"]);
    assert!(String::from_utf8_lossy(&diff).contains("Subproject commit "));
    let shown = ok(superproject, &["show", head.trim()]);
    assert!(String::from_utf8_lossy(&shown).contains("Subproject commit "));

    ok(superproject, &["reset", "--hard", "HEAD~1"]);
    assert_eq!(
        ok(superproject, &["status", "-z"]),
        git(superproject, &["status", "--porcelain=v1", "-z"])
    );
    assert_eq!(digest(&sub), before);
    ok(superproject, &["undo"]);
    assert_eq!(
        ok(superproject, &["status", "-z"]),
        git(superproject, &["status", "--porcelain=v1", "-z"])
    );
    assert_eq!(digest(&sub), before);
    git(superproject, &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_gitlink_crash_recover_keeps_submodule_bytes() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    let before = digest(&sub);
    ok(superproject, &["adopt"]);
    let killed = git2_isolated(
        superproject,
        &["add", "sub"],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!killed.status.success());
    assert_eq!(digest(&sub), before);
    let status = ok(superproject, &["recover", "--status"]);
    assert!(String::from_utf8_lossy(&status).contains("command: add sub"));
    ok(superproject, &["recover", "--rollback"]);
    assert_eq!(ok(superproject, &["status", "-z"]), b" M sub\0");
    assert_eq!(digest(&sub), before);
    git(superproject, &["fsck", "--full", "--strict"]);
}

fn sparse_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::create_dir(dir.path().join("kept")).unwrap();
    fs::create_dir(dir.path().join("pruned")).unwrap();
    fs::write(dir.path().join("kept/file.txt"), b"kept\n").unwrap();
    fs::write(dir.path().join("pruned/file.txt"), b"pruned\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "base"]);
    git(
        dir.path(),
        &[
            "sparse-checkout",
            "set",
            "--cone",
            "--no-sparse-index",
            "kept",
        ],
    );
    dir
}

fn flags(directory: &Path) -> Vec<u8> {
    git(directory, &["ls-files", "-v"])
}

#[test]
fn cli_sparse_status_add_refusal_commit_reset_undo() {
    let dir = sparse_fixture();
    ok(dir.path(), &["adopt"]);
    assert_eq!(
        ok(dir.path(), &["status", "-z"]),
        git(dir.path(), &["status", "--porcelain=v1", "-z"])
    );
    assert_eq!(ok(dir.path(), &["status", "-z"]), Vec::<u8>::new());

    let before = flags(dir.path());
    let error = stderr(dir.path(), &["add", "pruned/file.txt"]);
    assert!(
        error.contains("outside the sparse checkout cone"),
        "{error}"
    );
    assert_eq!(
        flags(dir.path()),
        before,
        "refusal must not mutate the index"
    );

    fs::write(dir.path().join("kept/file.txt"), b"edited\n").unwrap();
    ok(dir.path(), &["add", "kept/file.txt"]);
    ok(dir.path(), &["commit", "-m", "edit"]);
    assert_eq!(flags(dir.path()), before);
    assert!(!dir.path().join("pruned/file.txt").exists());

    ok(dir.path(), &["reset", "--hard", "HEAD~1"]);
    assert_eq!(flags(dir.path()), before);
    assert!(!dir.path().join("pruned/file.txt").exists());
    ok(dir.path(), &["undo"]);
    assert_eq!(flags(dir.path()), before);
    assert_eq!(
        ok(dir.path(), &["status", "-z"]),
        git(dir.path(), &["status", "--porcelain=v1", "-z"])
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

fn gitlink_replacement_fixture(kind: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let (dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap().to_path_buf();
    git(&superproject, &["branch", "base"]);
    fs::remove_dir_all(&sub).unwrap();
    git(&superproject, &["rm", "--cached", "--quiet", "sub"]);
    if kind == "file" {
        fs::write(superproject.join("sub"), b"now a file\n").unwrap();
    } else {
        fs::create_dir(superproject.join("sub")).unwrap();
        fs::write(
            superproject.join("sub/inside.txt"),
            b"superproject version\n",
        )
        .unwrap();
    }
    git(&superproject, &["add", "sub"]);
    git(
        &superproject,
        &["commit", "--quiet", "-m", "gitlink becomes target"],
    );
    git(&superproject, &["checkout", "--quiet", "base"]);
    if superproject.join("sub").is_file() {
        fs::remove_file(superproject.join("sub")).unwrap();
    } else if superproject.join("sub").is_dir() && !superproject.join("sub/.git").exists() {
        fs::remove_dir_all(superproject.join("sub")).unwrap();
    }
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--quiet",
            "sub",
        ],
    );
    assert!(superproject.join("sub/.git").exists());
    (dir, superproject)
}

#[test]
fn cli_reset_hard_gitlink_to_file_refuses_without_sticking_pending() {
    let (_dir, superproject) = gitlink_replacement_fixture("file");
    ok(&superproject, &["adopt"]);
    let before = flags_or_stage(&superproject);
    for mode in ["--hard", "--mixed"] {
        let error = stderr(&superproject, &["reset", mode, "main"]);
        assert!(error.contains("file/directory conflict"), "{mode}: {error}");
        assert_eq!(flags_or_stage(&superproject), before, "{mode}");
        assert_eq!(
            fs::read(superproject.join("sub/inside.txt")).unwrap(),
            b"first\n"
        );
        assert!(superproject.join("sub/.git").exists());
    }
    let status = ok(&superproject, &["recover", "--status"]);
    assert!(
        String::from_utf8_lossy(&status).contains("no pending transaction"),
        "{:?}",
        String::from_utf8_lossy(&status)
    );
    ok(&superproject, &["recover"]);
    git(&superproject, &["fsck", "--full", "--strict"]);
}

fn flags_or_stage(directory: &Path) -> Vec<u8> {
    git(directory, &["ls-files", "--stage", "-z"])
}

fn sparse_new_path_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::create_dir(dir.path().join("kept")).unwrap();
    fs::create_dir(dir.path().join("pruned")).unwrap();
    fs::write(dir.path().join("kept/file.txt"), b"kept\n").unwrap();
    fs::write(dir.path().join("pruned/file.txt"), b"pruned\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "files"]);
    git(dir.path(), &["checkout", "--quiet", "-b", "topic"]);
    fs::write(dir.path().join("pruned/new.txt"), b"new outside cone\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "add outside cone"]);
    git(dir.path(), &["checkout", "--quiet", "main"]);
    git(
        dir.path(),
        &[
            "sparse-checkout",
            "set",
            "--cone",
            "--no-sparse-index",
            "kept",
        ],
    );
    dir
}

#[test]
fn cli_restore_refuses_skip_worktree_paths() {
    let dir = sparse_fixture();
    ok(dir.path(), &["adopt"]);
    let before = flags(dir.path());
    for args in [
        vec!["restore", "--staged", "pruned/file.txt"],
        vec!["restore", "--worktree", "pruned/file.txt"],
        vec!["restore", "--staged", "--worktree", "pruned/file.txt"],
    ] {
        let error = stderr(dir.path(), &args);
        assert!(error.contains("skip-worktree"), "{args:?}: {error}");
        assert_eq!(flags(dir.path()), before, "{args:?}");
        assert!(!dir.path().join("pruned/file.txt").exists(), "{args:?}");
    }
    let status = ok(dir.path(), &["recover", "--status"]);
    assert!(String::from_utf8_lossy(&status).contains("no pending transaction"));
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_switch_and_reset_keep_new_outside_cone_path_absent() {
    let dir = sparse_new_path_fixture();
    ok(dir.path(), &["adopt"]);
    let main_oid = String::from_utf8(git(dir.path(), &["rev-parse", "main"]))
        .unwrap()
        .trim()
        .to_owned();
    let topic_oid = String::from_utf8(git(dir.path(), &["rev-parse", "topic"]))
        .unwrap()
        .trim()
        .to_owned();

    ok(dir.path(), &["switch", "topic"]);
    let flags_after = String::from_utf8(flags(dir.path())).unwrap();
    assert!(
        flags_after
            .lines()
            .any(|line| line.starts_with("S pruned/new.txt")),
        "{flags_after}"
    );
    assert!(!dir.path().join("pruned/new.txt").exists());
    assert_eq!(
        ok(dir.path(), &["status", "-z"]),
        git(dir.path(), &["status", "--porcelain=v1", "-z"])
    );

    ok(dir.path(), &["reset", "--hard", &main_oid]);
    ok(dir.path(), &["reset", "--hard", &topic_oid]);
    let flags_after = String::from_utf8(flags(dir.path())).unwrap();
    assert!(
        flags_after
            .lines()
            .any(|line| line.starts_with("S pruned/new.txt")),
        "hard reset: {flags_after}"
    );
    assert!(!dir.path().join("pruned/new.txt").exists());

    ok(dir.path(), &["reset", "--mixed", &main_oid]);
    ok(dir.path(), &["reset", "--mixed", &topic_oid]);
    let flags_after = String::from_utf8(flags(dir.path())).unwrap();
    assert!(
        flags_after
            .lines()
            .any(|line| line.starts_with("S pruned/new.txt")),
        "mixed reset: {flags_after}"
    );
    assert!(!dir.path().join("pruned/new.txt").exists());
    assert_eq!(
        ok(dir.path(), &["status", "-z"]),
        git(dir.path(), &["status", "--porcelain=v1", "-z"])
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_sparse_index_is_supported_and_partial_clone_refusal_is_explicit() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::create_dir(dir.path().join("kept")).unwrap();
    fs::create_dir(dir.path().join("pruned")).unwrap();
    fs::write(dir.path().join("kept/file.txt"), b"kept\n").unwrap();
    fs::write(dir.path().join("pruned/file.txt"), b"pruned\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "base"]);
    git(
        dir.path(),
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
    ok(dir.path(), &["adopt"]);
    assert!(dir.path().join(".git/git2").exists());
    assert_eq!(
        ok(dir.path(), &["status", "-z"]),
        git(dir.path(), &["status", "--porcelain=v1", "-z"])
    );
    assert!(
        git(dir.path(), &["ls-files", "--sparse", "--stage", "-z"])
            .windows(7)
            .any(|window| window == b"pruned/")
    );

    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    fs::write(source.join("a.txt"), b"a\n").unwrap();
    git(&source, &["add", "a.txt"]);
    git(&source, &["commit", "--quiet", "-m", "base"]);
    git(&source, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", source.to_string_lossy());
    git(
        dir.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "clone",
            "--quiet",
            "--filter=blob:none",
            "--no-checkout",
            &url,
            "clone",
        ],
    );
    let error = stderr(&dir.path().join("clone"), &["adopt"]);
    assert!(
        error.contains("partial clones are not supported"),
        "{error}"
    );
    assert!(error.contains("every reachable Git object"), "{error}");
}
