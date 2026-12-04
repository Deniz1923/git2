use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn git2_cmd(
    directory: &Path,
    arguments: &[&OsStr],
    input: &[u8],
    extra_env: &[(&str, &OsStr)],
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
    let mut child = cmd.spawn().unwrap();
    child.stdin.as_mut().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn git2(directory: &Path, arguments: &[&str], input: &[u8]) -> Output {
    let args: Vec<&OsStr> = arguments.iter().map(OsStr::new).collect();
    git2_cmd(directory, &args, input, &[])
}

fn git(directory: &Path, arguments: &[&str], input: &[u8]) -> Output {
    git_env(directory, arguments, input, &[])
}

fn git_env(
    directory: &Path,
    arguments: &[&str],
    input: &[u8],
    extra_env: &[(&str, &OsStr)],
) -> Output {
    let mut command = Command::new("git");
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(key, value) in extra_env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    child.stdin.as_mut().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

fn git_ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git(directory, arguments, b"");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn init_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let a = tempfile::tempdir().unwrap();
    let b = tempfile::tempdir().unwrap();
    for dir in [a.path(), b.path()] {
        git_ok(dir, &["init", "--quiet", "-b", "main"]);
        git_ok(dir, &["config", "user.name", "git2 test"]);
        git_ok(dir, &["config", "user.email", "git2@example.invalid"]);
    }
    (a, b)
}

fn normalize_prompts(mut bytes: Vec<u8>) -> Vec<u8> {
    for needle in [&b",k"[..], b",K", b",j", b",J", b",g", b",/"] {
        let mut out = Vec::with_capacity(bytes.len());
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index..].starts_with(needle) {
                index += needle.len();
            } else {
                out.push(bytes[index]);
                index += 1;
            }
        }
        bytes = out;
    }
    bytes
}

fn prepare_pair() -> (tempfile::TempDir, tempfile::TempDir) {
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
        git_ok(
            dir,
            &["add", "modify.txt", "split.txt", "delete.txt", "mode.sh"],
        );
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(
            dir.join("modify.txt"),
            b"one\ntwo\nthree\nfour\nfive\nSIX\n",
        )
        .unwrap();
        fs::write(dir.join("split.txt"), b"1\n2\nX\n4\n5\n6\n7\nY\n9\n10\n").unwrap();
        fs::remove_file(dir.join("delete.txt")).unwrap();
        fs::set_permissions(dir.join("mode.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(
        adopt.status.success(),
        "{}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    (dir_git, dir_git2)
}

#[test]
fn cli_add_patch_differential_and_undo() {
    let (dir_git, dir_git2) = prepare_pair();
    let before = fs::read(dir_git2.path().join(".git/index")).unwrap();
    let answers = b"y\nn\ny\ns\nn\nq\n";

    let oracle = normalize_prompts(git(dir_git.path(), &["add", "-p"], answers).stdout);
    let ours = git2(dir_git2.path(), &["add", "-p"], answers);
    assert!(
        ours.status.success(),
        "{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(normalize_prompts(ours.stdout), oracle);
    assert_eq!(
        git_ok(dir_git.path(), &["ls-files", "--stage", "-z"]),
        git_ok(dir_git2.path(), &["ls-files", "--stage", "-z"])
    );
    git_ok(dir_git2.path(), &["fsck", "--full", "--strict"]);

    let oplog = git2(dir_git2.path(), &["oplog"], b"");
    let log = String::from_utf8_lossy(&oplog.stdout);
    assert!(log.contains("git2:add -p"), "{log}");

    let undo = git2(dir_git2.path(), &["undo"], b"");
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before
    );
}

#[test]
fn cli_add_patch_editor_edit_and_invalid_reprompt() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"a\nb\nc\n").unwrap();
        git_ok(dir, &["add", "f.txt"]);
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"a\nB\nc\n").unwrap();
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(adopt.status.success());

    let good = tempfile::tempdir().unwrap();
    let good_script = good.path().join("edit.sh");
    crate::write_executable_script(&good_script, b"#!/bin/sh\nsed -i '/^+B$/d' \"$1\"\n");
    let envs = [("GIT_EDITOR", good_script.as_os_str())];
    let args: Vec<&OsStr> = vec![OsStr::new("add"), OsStr::new("-p")];

    let oracle =
        normalize_prompts(git_env(dir_git.path(), &["add", "-p"], b"e\nq\n", &envs).stdout);
    let ours = git2_cmd(dir_git2.path(), &args, b"e\nq\n", &envs);
    assert!(
        ours.status.success(),
        "{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    let normalized = normalize_prompts(ours.stdout);
    assert_eq!(normalized, oracle, "VALID");
    assert_eq!(
        git_ok(dir_git.path(), &["ls-files", "--stage", "-z"]),
        git_ok(dir_git2.path(), &["ls-files", "--stage", "-z"])
    );

    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"a\nB\nc\n").unwrap();
    }
    let bad = tempfile::tempdir().unwrap();
    let bad_script = bad.path().join("edit.sh");
    crate::write_executable_script(&bad_script, b"#!/bin/sh\nsed -i 's/^ a$/ zzz/' \"$1\"\n");
    let envs = [("GIT_EDITOR", bad_script.as_os_str())];

    let before = fs::read(dir_git2.path().join(".git/index")).unwrap();
    let ours = git2_cmd(dir_git2.path(), &args, b"e\nn\nq\n", &envs);
    assert!(ours.status.success());
    let stdout = String::from_utf8_lossy(&ours.stdout);
    assert!(
        stdout.contains(
            "Your edited hunk does not apply. Edit again (saying \"no\" discards!) [y/n]? "
        ),
        "{stdout}"
    );
    let stderr = String::from_utf8_lossy(&ours.stderr);
    assert!(stderr.contains("error: patch failed"), "{stderr}");
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before
    );
}

#[test]
fn cli_add_patch_non_utf8_path_matches_git() {
    let (dir_git, dir_git2) = init_pair();
    let name = OsStr::from_bytes(b"raw_\xff.txt");
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join(name), b"one\ntwo\nthree\n").unwrap();
        let output = Command::new("git")
            .arg("add")
            .arg(name)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(output.status.success());
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join(name), b"one\nTWO\nthree\n").unwrap();
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(adopt.status.success());

    let oracle = normalize_prompts(git(dir_git.path(), &["add", "-p"], b"y\nq\n").stdout);
    let args: Vec<&OsStr> = vec![OsStr::new("add"), OsStr::new("-p"), OsStr::new("--"), name];
    let ours = git2_cmd(dir_git2.path(), &args, b"y\nq\n", &[]);
    assert!(
        ours.status.success(),
        "{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(normalize_prompts(ours.stdout), oracle);
    assert_eq!(
        git_ok(dir_git.path(), &["ls-files", "--stage", "-z"]),
        git_ok(dir_git2.path(), &["ls-files", "--stage", "-z"])
    );
}

#[test]
fn cli_restore_patch_worktree_staged_and_source() {
    let cases: [(&[&str], &[u8]); 3] = [
        (&[], b"y\nq\n"),
        (&["--staged"], b"y\nq\n"),
        (&["--staged", "-s", "HEAD~1"], b"y\nq\n"),
    ];
    for (args, answers) in cases {
        let (dir_git, dir_git2) = init_pair();
        for dir in [dir_git.path(), dir_git2.path()] {
            fs::write(dir.join("f.txt"), b"1\n2\n3\n").unwrap();
            git_ok(dir, &["add", "f.txt"]);
            git_ok(dir, &["commit", "-q", "-m", "base"]);
            if args.contains(&"-s") {
                fs::write(dir.join("f.txt"), b"1\nB\n3\n").unwrap();
                git_ok(dir, &["add", "f.txt"]);
                git_ok(dir, &["commit", "-q", "-m", "second"]);
            }
            fs::write(dir.join("f.txt"), b"1\nC\n3\n").unwrap();
            if args.contains(&"--staged") {
                git_ok(dir, &["add", "f.txt"]);
            }
        }
        let adopt = git2(dir_git2.path(), &["adopt"], b"");
        assert!(adopt.status.success());

        let mut git_args = vec!["restore", "-p"];
        git_args.extend_from_slice(args);
        let oracle = normalize_prompts(git(dir_git.path(), &git_args, answers).stdout);
        let mut our_args = vec!["restore", "-p"];
        our_args.extend_from_slice(args);
        let ours = git2(dir_git2.path(), &our_args, answers);
        assert!(
            ours.status.success(),
            "args {args:?}: {}",
            String::from_utf8_lossy(&ours.stderr)
        );
        assert_eq!(normalize_prompts(ours.stdout), oracle, "args {args:?}");
        assert_eq!(
            git_ok(dir_git.path(), &["ls-files", "--stage", "-z"]),
            git_ok(dir_git2.path(), &["ls-files", "--stage", "-z"])
        );
        assert_eq!(
            fs::read(dir_git.path().join("f.txt")).unwrap(),
            fs::read(dir_git2.path().join("f.txt")).unwrap()
        );
    }
}

#[test]
fn cli_restore_patch_unignores_untracked_files_after_rewriting_gitignore() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join(".gitignore"), b"").unwrap();
        git_ok(dir, &["add", ".gitignore"]);
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("secret.log"), b"ignored\n").unwrap();
        fs::write(dir.join(".gitignore"), b"*.log\n").unwrap();
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(adopt.status.success());

    let oracle = git(dir_git.path(), &["restore", "-p"], b"y\nq\n");
    assert!(oracle.status.success());
    let ours = git2(dir_git2.path(), &["restore", "-p"], b"y\nq\n");
    assert!(
        ours.status.success(),
        "{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(fs::read(dir_git2.path().join(".gitignore")).unwrap(), b"");
    assert_eq!(
        git_ok(
            dir_git.path(),
            &["status", "--porcelain=v1", "-z", "--untracked-files=all",]
        ),
        git_ok(
            dir_git2.path(),
            &["status", "--porcelain=v1", "-z", "--untracked-files=all",]
        )
    );
}

#[test]
fn cli_add_patch_edited_crlf_hunk_matches_git_and_undoes() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"a\r\nb\r\nc\r\n").unwrap();
        git_ok(dir, &["add", "f.txt"]);
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"a\r\nB\r\nc\r\n").unwrap();
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(adopt.status.success());
    let before = fs::read(dir_git2.path().join(".git/index")).unwrap();

    let envs = [("GIT_EDITOR", OsStr::new("true"))];
    let oracle = git_env(dir_git.path(), &["add", "-p"], b"e\nn\nq\n", &envs);
    assert!(oracle.status.success());
    let args: Vec<&OsStr> = vec![OsStr::new("add"), OsStr::new("-p")];
    let ours = git2_cmd(dir_git2.path(), &args, b"e\nn\nq\n", &envs);
    assert!(
        ours.status.success(),
        "{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(
        git_ok(dir_git.path(), &["ls-files", "--stage", "-z"]),
        git_ok(dir_git2.path(), &["ls-files", "--stage", "-z"]),
        "editing a CRLF hunk staged a different blob"
    );
    git_ok(dir_git2.path(), &["fsck", "--full", "--strict"]);

    let undo = git2(dir_git2.path(), &["undo"], b"");
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before
    );
}

#[test]
fn cli_add_patch_ignores_unrelated_submodule_entry() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f"), b"base\n").unwrap();
        git_ok(dir, &["add", "f"]);
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f"), b"base\nmod\n").unwrap();
        git_ok(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                "160000,1111111111111111111111111111111111111111,sub",
            ],
        );
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(adopt.status.success());
    let before = fs::read(dir_git2.path().join(".git/index")).unwrap();

    let oracle = git(dir_git.path(), &["add", "-p"], b"y\nq\n");
    assert!(oracle.status.success());
    let ours = git2(dir_git2.path(), &["add", "-p"], b"y\nq\n");
    assert!(
        ours.status.success(),
        "git2 refused add -p because an unrelated submodule entry exists: {}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(
        git_ok(dir_git.path(), &["ls-files", "--stage", "-z"]),
        git_ok(dir_git2.path(), &["ls-files", "--stage", "-z"]),
        "the unrelated gitlink was rewritten"
    );
    git_ok(dir_git2.path(), &["fsck", "--full", "--strict"]);

    let undo = git2(dir_git2.path(), &["undo"], b"");
    assert!(undo.status.success());
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before
    );
}

#[test]
fn cli_add_patch_untracked_path_is_noop() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f"), b"base\n").unwrap();
        git_ok(dir, &["add", "f"]);
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("n"), b"new\n").unwrap();
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(adopt.status.success());
    let before = fs::read(dir_git2.path().join(".git/index")).unwrap();

    let oracle = git(dir_git.path(), &["add", "-p", "n"], b"y\n");
    assert!(oracle.status.success());
    let ours = git2(dir_git2.path(), &["add", "-p", "n"], b"y\n");
    assert!(
        ours.status.success(),
        "git2 add -p treats an untracked pathspec as an error: {}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(
        normalize_prompts(ours.stdout),
        normalize_prompts(oracle.stdout),
        "untracked-path output differs from Git"
    );
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before
    );
}

#[test]
fn cli_restore_patch_unmatched_pathspec_is_noop() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f"), b"base\n").unwrap();
        git_ok(dir, &["add", "f"]);
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f"), b"base\nmod\n").unwrap();
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(adopt.status.success());
    let before = fs::read(dir_git2.path().join(".git/index")).unwrap();

    let oracle = git(dir_git.path(), &["restore", "-p", "missing"], b"y\n");
    assert!(oracle.status.success());
    let ours = git2(dir_git2.path(), &["restore", "-p", "missing"], b"y\n");
    assert!(
        ours.status.success(),
        "{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    assert_eq!(
        normalize_prompts(ours.stdout),
        normalize_prompts(oracle.stdout)
    );
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before
    );
    assert_eq!(fs::read(dir_git2.path().join("f")).unwrap(), b"base\nmod\n");
}

#[test]
fn cli_add_patch_failpoint_during_index_write_recovers() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("f.txt"), b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n").unwrap();
        git_ok(dir, &["add", "f.txt"]);
        git_ok(dir, &["commit", "-q", "-m", "base"]);
        fs::write(dir.join("f.txt"), b"1\n2\nX\n4\n5\n6\n7\nY\n9\n10\n").unwrap();
    }
    let adopt = git2(dir_git2.path(), &["adopt"], b"");
    assert!(adopt.status.success());
    let answers = b"s\ny\nn\n";
    let oracle = git(dir_git.path(), &["add", "-p"], answers);
    assert!(oracle.status.success());

    let envs = [(
        "GIT2_TEST_FAILPOINT",
        OsStr::new("abort:before_lock_publish:1"),
    )];
    let args: Vec<&OsStr> = vec![OsStr::new("add"), OsStr::new("-p")];
    let crashed = git2_cmd(dir_git2.path(), &args, answers, &envs);
    assert!(!crashed.status.success(), "failpoint must abort");
    assert!(dir_git2.path().join(".git/git2/pending/active").is_file());

    let recovered = git2(dir_git2.path(), &["recover"], b"");
    assert!(
        recovered.status.success(),
        "recover: {}",
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert!(!dir_git2.path().join(".git/git2/pending/active").exists());
    assert_eq!(
        git_ok(dir_git.path(), &["ls-files", "--stage", "-z"]),
        git_ok(dir_git2.path(), &["ls-files", "--stage", "-z"])
    );
    git_ok(dir_git2.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_add_patch_type_change_matches_git_and_undoes() {
    for answers in [&b"n\ny\n"[..], b"y\ny\n"] {
        let (dir_git, dir_git2) = init_pair();
        for dir in [dir_git.path(), dir_git2.path()] {
            std::os::unix::fs::symlink("target", dir.join("l")).unwrap();
            git_ok(dir, &["add", "l"]);
            git_ok(dir, &["commit", "-q", "-m", "base"]);
            fs::remove_file(dir.join("l")).unwrap();
            fs::write(dir.join("l"), b"target\n").unwrap();
        }
        let adopt = git2(dir_git2.path(), &["adopt"], b"");
        assert!(
            adopt.status.success(),
            "{}",
            String::from_utf8_lossy(&adopt.stderr)
        );
        let before = fs::read(dir_git2.path().join(".git/index")).unwrap();

        let oracle = git(dir_git.path(), &["add", "-p"], answers);
        assert!(
            oracle.status.success(),
            "git add -p failed: {}",
            String::from_utf8_lossy(&oracle.stderr)
        );
        let ours = git2(dir_git2.path(), &["add", "-p"], answers);
        assert!(
            ours.status.success(),
            "git2 add -p failed: {}",
            String::from_utf8_lossy(&ours.stderr)
        );
        assert_eq!(
            git_ok(dir_git2.path(), &["ls-files", "--stage", "-z"]),
            git_ok(dir_git.path(), &["ls-files", "--stage", "-z"]),
            "type-change add -p wrote a different index for {answers:?}"
        );

        if answers == b"y\ny\n" {
            let undo = git2(dir_git2.path(), &["undo"], b"");
            assert!(
                undo.status.success(),
                "git2 undo failed: {}",
                String::from_utf8_lossy(&undo.stderr)
            );
            assert_eq!(
                fs::read(dir_git2.path().join(".git/index")).unwrap(),
                before,
                "undo did not restore the pre-add index"
            );
        }
    }
}
