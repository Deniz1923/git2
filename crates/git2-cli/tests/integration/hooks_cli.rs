use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

fn git2_isolated(directory: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for &(key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output().expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    git2_isolated(
        directory,
        arguments,
        &[
            ("GIT_AUTHOR_NAME", "CLI Hook Test"),
            ("GIT_AUTHOR_EMAIL", "cli-hooks@example.invalid"),
            ("GIT_COMMITTER_NAME", "CLI Hook Test"),
            ("GIT_COMMITTER_EMAIL", "cli-hooks@example.invalid"),
        ],
    )
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "CLI Hook Test")
        .env("GIT_AUTHOR_EMAIL", "cli-hooks@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Hook Test")
        .env("GIT_COMMITTER_EMAIL", "cli-hooks@example.invalid")
        .output()
        .expect("Git must be installed for CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_adopted() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "CLI Hook Test"]);
    git(
        dir.path(),
        &["config", "user.email", "cli-hooks@example.invalid"],
    );
    assert!(git2(dir.path(), &["adopt"]).status.success());
    dir
}

fn write_hook(dir: &Path, name: &str, script: &str) {
    let path = dir.join(".git/hooks").join(name);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn head(dir: &Path) -> String {
    String::from_utf8(git(dir, &["rev-parse", "HEAD"]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn cli_commit_hook_flags_config_and_output() {
    let help = git2(Path::new("."), &["commit", "--help"]);
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(help_text.contains("--run-hooks"));
    assert!(help_text.contains("--no-verify"));

    let dir = init_adopted();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    write_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 1\n");

    let refused = git2(dir.path(), &["commit", "-m", "refused"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("pre-commit"), "{stderr}");
    assert!(stderr.contains("run-hooks"), "{stderr}");

    let no_verify = git2(dir.path(), &["commit", "--no-verify", "-m", "skipped"]);
    assert!(
        no_verify.status.success(),
        "{}",
        String::from_utf8_lossy(&no_verify.stderr)
    );
    assert!(String::from_utf8_lossy(&no_verify.stdout).contains("committed "));

    fs::write(dir.path().join("f.txt"), b"v2\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    git(dir.path(), &["config", "git2.runHooks", "true"]);
    let configured = git2(dir.path(), &["commit", "-m", "configured"]);
    assert!(!configured.status.success());
    assert!(String::from_utf8_lossy(&configured.stderr).contains("hook failed"));

    fs::write(dir.path().join("f.txt"), b"v3\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    write_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 0\n");
    let opted_in = git2(dir.path(), &["commit", "--run-hooks", "-m", "opted in"]);
    assert!(
        opted_in.status.success(),
        "{}",
        String::from_utf8_lossy(&opted_in.stderr)
    );
    assert!(String::from_utf8_lossy(&opted_in.stdout).contains("committed "));

    fs::write(dir.path().join("f.txt"), b"v4\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    write_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 1\n");
    let both = git2(
        dir.path(),
        &["commit", "--run-hooks", "--no-verify", "-m", "both flags"],
    );
    assert!(
        both.status.success(),
        "{}",
        String::from_utf8_lossy(&both.stderr)
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_post_commit_failure_warns_on_stderr_without_failing() {
    let dir = init_adopted();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    write_hook(dir.path(), "post-commit", "#!/bin/sh\nexit 9\n");

    let outcome = git2(dir.path(), &["commit", "--run-hooks", "-m", "warn only"]);
    assert!(
        outcome.status.success(),
        "{}",
        String::from_utf8_lossy(&outcome.stderr)
    );
    assert!(String::from_utf8_lossy(&outcome.stdout).contains("committed "));
    let stderr = String::from_utf8_lossy(&outcome.stderr);
    assert!(stderr.contains("warning:"), "{stderr}");
    assert!(stderr.contains("post-commit"), "{stderr}");
    assert!(stderr.contains('9'), "{stderr}");
    assert!(String::from_utf8_lossy(&outcome.stdout).contains(&head(dir.path())));
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_post_commit_hook_mutations_are_journaled_and_undoable() {
    let dir = init_adopted();
    fs::write(dir.path().join("a.txt"), b"v0\n").unwrap();
    assert!(git2(dir.path(), &["add", "a.txt"]).status.success());
    assert!(git2(dir.path(), &["commit", "-m", "seed"]).status.success());
    write_hook(
        dir.path(),
        "post-commit",
        "#!/bin/sh\nprintf 'hook-touched\\n' > a.txt\nprintf 'hook-created\\n' > hook-created.txt\n",
    );

    fs::write(dir.path().join("a.txt"), b"v1\n").unwrap();
    assert!(git2(dir.path(), &["add", "a.txt"]).status.success());
    let committed = git2(
        dir.path(),
        &["commit", "--run-hooks", "-m", "hooked commit"],
    );
    assert!(
        committed.status.success(),
        "{}",
        String::from_utf8_lossy(&committed.stderr)
    );
    assert_eq!(
        fs::read(dir.path().join("a.txt")).unwrap(),
        b"hook-touched\n"
    );
    assert!(dir.path().join("hook-created.txt").exists());

    let oplog = git2(dir.path(), &["oplog", "--kind", "hooks"]);
    assert!(oplog.status.success());
    let log = String::from_utf8_lossy(&oplog.stdout);
    assert!(log.contains("git2:hooks"), "{log}");

    // Before the fix undo refused with `external-git`; now the hook changes are a durable
    // operation that undo removes first.
    let undone = git2(dir.path(), &["undo"]);
    assert!(
        undone.status.success(),
        "undo refused: {}",
        String::from_utf8_lossy(&undone.stderr)
    );
    let status = git(dir.path(), &["status", "--porcelain=v1", "-z"]).stdout;
    assert!(
        !status
            .windows(b"hook-created.txt".len())
            .any(|w| w == b"hook-created.txt"),
        "hook-created.txt was not removed by undo"
    );
    assert_eq!(fs::read(dir.path().join("a.txt")).unwrap(), b"v1\n");
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_switch_run_hooks_logs_git_compatible_post_checkout_arguments() {
    let dir = init_adopted();
    fs::write(dir.path().join("f.txt"), b"first\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    assert!(
        git2(dir.path(), &["commit", "-m", "first commit"])
            .status
            .success()
    );
    git(dir.path(), &["branch", "base"]);
    fs::write(dir.path().join("f.txt"), b"second\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    assert!(
        git2(dir.path(), &["commit", "-m", "second commit"])
            .status
            .success()
    );
    write_hook(
        dir.path(),
        "post-checkout",
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> hookargs\nexit 0\n",
    );

    let old = head(dir.path());
    let new = String::from_utf8(git(dir.path(), &["rev-parse", "base"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    let switched = git2(dir.path(), &["switch", "--run-hooks", "base"]);
    assert!(
        switched.status.success(),
        "{}",
        String::from_utf8_lossy(&switched.stderr)
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("hookargs")).unwrap(),
        format!("{old} {new} 1\n")
    );
    assert!(!String::from_utf8_lossy(&switched.stdout).contains("warning:"));
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_amend_respects_run_hooks_and_no_verify() {
    let dir = init_adopted();
    fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    assert!(git2(dir.path(), &["commit", "-m", "root"]).status.success());

    fs::write(dir.path().join("f.txt"), b"v2\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    write_hook(
        dir.path(),
        "commit-msg",
        "#!/bin/sh\nprintf 'rewritten by CLI hook\\n' > \"$1\"\nexit 0\n",
    );
    let amended = git2(
        dir.path(),
        &["commit", "--amend", "--run-hooks", "--no-edit"],
    );
    assert!(
        amended.status.success(),
        "{}",
        String::from_utf8_lossy(&amended.stderr)
    );
    let message = String::from_utf8(git(dir.path(), &["log", "-1", "--format=%B"]).stdout).unwrap();
    assert!(message.contains("rewritten by CLI hook"), "{message}");

    fs::write(dir.path().join("f.txt"), b"v3\n").unwrap();
    assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
    write_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 1\n");
    let before = head(dir.path());
    let skipped = git2(
        dir.path(),
        &["commit", "--amend", "--no-verify", "-m", "skipped amend"],
    );
    assert!(
        skipped.status.success(),
        "{}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    assert_ne!(head(dir.path()), before);
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn cli_hooks_with_child_abort_failpoint_recover_cleanly() {
    for failpoint in ["abort:after_prepare", "abort:before_action:0"] {
        let dir = init_adopted();
        fs::write(dir.path().join("f.txt"), b"v1\n").unwrap();
        assert!(git2(dir.path(), &["add", "f.txt"]).status.success());
        write_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 0\n");

        let killed = git2_isolated(
            dir.path(),
            &["commit", "--run-hooks", "-m", "crash with hook"],
            &[
                ("GIT_AUTHOR_NAME", "Crash Hook"),
                ("GIT_AUTHOR_EMAIL", "crash@example.invalid"),
                ("GIT_COMMITTER_NAME", "Crash Hook"),
                ("GIT_COMMITTER_EMAIL", "crash@example.invalid"),
                ("GIT2_TEST_FAILPOINT", failpoint),
            ],
        );
        assert!(
            !killed.status.success(),
            "{failpoint} should abort the child"
        );
        assert!(!git2(dir.path(), &["log"]).status.success());
        let status = git2(dir.path(), &["recover", "--status"]);
        assert!(status.status.success());
        assert!(String::from_utf8_lossy(&status.stdout).contains("command: commit"));
        let recovered = git2(dir.path(), &["recover"]);
        assert!(
            recovered.status.success(),
            "{failpoint}: {}",
            String::from_utf8_lossy(&recovered.stderr)
        );
        if failpoint == "abort:after_prepare" {
            assert!(!dir.path().join(".git/refs/heads/main").exists());
        } else {
            assert!(dir.path().join(".git/refs/heads/main").exists());
        }
        git(dir.path(), &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn cli_non_utf8_path_is_committed_verbatim_with_hooks() {
    let dir = init_adopted();
    let name = OsString::from_vec(vec![b'w', b'e', b'i', b'r', b'd', 0xff]);
    fs::write(dir.path().join(&name), b"bytes\n").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.arg("add")
        .arg("--")
        .arg(&name)
        .current_dir(dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    let added = cmd.output().unwrap();
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );

    write_hook(dir.path(), "pre-commit", "#!/bin/sh\nexit 0\n");
    let outcome = git2(dir.path(), &["commit", "--run-hooks", "-m", "byte path"]);
    assert!(
        outcome.status.success(),
        "{}",
        String::from_utf8_lossy(&outcome.stderr)
    );

    let ls_files = git(dir.path(), &["ls-files", "--stage", "-z"]).stdout;
    assert!(
        ls_files
            .windows(name.len())
            .any(|window| window == name.as_encoded_bytes()),
        "raw path bytes missing from NUL-delimited ls-files output"
    );
    git(dir.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn hooks_receive_git_prefix_from_the_invoking_directory() {
    let dir = init_adopted();
    fs::create_dir(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub/g.txt"), b"g\n").unwrap();
    git(dir.path(), &["add", "sub/g.txt"]);

    let observed = dir.path().join("prefix.txt");
    let script = format!(
        "#!/bin/sh\nprintf '%s' \"$GIT_PREFIX\" > '{}'\n",
        observed.display()
    );
    write_hook(dir.path(), "pre-commit", &script);

    let output = git2(
        &dir.path().join("sub"),
        &["commit", "--run-hooks", "-m", "hook prefix"],
    );
    assert!(
        output.status.success(),
        "commit from a subdirectory failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fs::read_to_string(observed).unwrap(), "sub/");
}

#[test]
fn hooks_resolve_a_relative_git_dir_from_the_worktree_root() {
    let dir = init_adopted();
    fs::write(dir.path().join("h.txt"), b"h\n").unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    git(dir.path(), &["add", "h.txt"]);

    let observed = dir.path().join("hook-git-dir.txt");
    let script = format!(
        "#!/bin/sh\nprintf '%s' \"$GIT_DIR\" > '{}'\n",
        observed.display()
    );
    write_hook(dir.path(), "pre-commit", &script);

    let output = git2_isolated(
        &dir.path().join("sub"),
        &["commit", "--run-hooks", "-m", "relative git dir"],
        &[
            ("GIT_DIR", "../.git"),
            ("GIT_AUTHOR_NAME", "CLI Hook Test"),
            ("GIT_AUTHOR_EMAIL", "cli-hooks@example.invalid"),
            ("GIT_COMMITTER_NAME", "CLI Hook Test"),
            ("GIT_COMMITTER_EMAIL", "cli-hooks@example.invalid"),
        ],
    );
    assert!(
        output.status.success(),
        "commit with a relative GIT_DIR failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let observed = fs::read_to_string(observed).unwrap();
    assert!(
        std::path::Path::new(&observed).is_absolute(),
        "hook GIT_DIR must be anchored to an absolute path, got {observed:?}"
    );
}
