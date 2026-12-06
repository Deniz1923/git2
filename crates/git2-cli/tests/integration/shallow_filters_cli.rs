use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn git(directory: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "CLI Shallow Test")
        .env("GIT_AUTHOR_EMAIL", "cli-shallow@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Shallow Test")
        .env("GIT_COMMITTER_EMAIL", "cli-shallow@example.invalid")
        .output()
        .expect("run git")
}

fn git_ok(directory: &Path, arguments: &[&str]) -> String {
    let out = git(directory, arguments);
    assert!(
        out.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    git2_with_env(directory, arguments, &[])
}

fn git2_with_env(directory: &Path, arguments: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "CLI Shallow Test")
        .env("GIT_AUTHOR_EMAIL", "cli-shallow@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Shallow Test")
        .env("GIT_COMMITTER_EMAIL", "cli-shallow@example.invalid");
    for &(k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run git2")
}

fn git2_ok(directory: &Path, arguments: &[&str]) -> String {
    let out = git2(directory, arguments);
    assert!(
        out.status.success(),
        "git2 {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn make_shallow_clone(depth: usize) -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    fs::create_dir(&origin).unwrap();
    git_ok(&origin, &["init", "--quiet", "-b", "main"]);
    for i in 1..=5 {
        fs::write(origin.join("file.txt"), format!("rev-{i}\n")).unwrap();
        git_ok(&origin, &["add", "file.txt"]);
        git_ok(&origin, &["commit", "-q", "-m", &format!("c{i}")]);
    }
    let clone = tmp.path().join("clone");
    let origin_url = format!("file://{}", origin.display());
    git_ok(
        tmp.path(),
        &[
            "clone",
            "--quiet",
            &format!("--depth={depth}"),
            &origin_url,
            clone.to_str().unwrap(),
        ],
    );
    tmp
}

#[test]
fn shallow_clone_cli_workflow_show_json_undo_redo_and_mirror_privacy() {
    let tmp = make_shallow_clone(1);
    let clone = tmp.path().join("clone");
    let expected_graft = git_ok(&clone, &["rev-parse", "HEAD"]).trim().to_owned();

    let _adopt_out = git2_ok(&clone, &["adopt"]);
    let oplog_json = git2_ok(&clone, &["oplog", "-n", "1", "--json"]);
    let parsed_oplog = git2_core::json::parse(oplog_json.as_bytes()).unwrap();
    let view_id = parsed_oplog.get("entries").unwrap().as_array().unwrap()[0]
        .get("after_view")
        .unwrap()
        .as_str()
        .unwrap();

    // `show --view <id> --json` exposes `shallow_oids`
    let show_json = git2_ok(&clone, &["show", "--view", view_id, "--json"]);
    let parsed_show = git2_core::json::parse(show_json.as_bytes()).unwrap();
    let shallow_arr = parsed_show.get("shallow_oids").unwrap().as_array().unwrap();
    assert_eq!(shallow_arr.len(), 1);
    assert_eq!(shallow_arr[0].as_str().unwrap(), expected_graft);

    // Local commit, switch, reset, undo, redo, verify, fsck
    git2_ok(&clone, &["switch", "-c", "feat"]);
    fs::write(clone.join("file.txt"), b"local edit\n").unwrap();
    git2_ok(&clone, &["add", "file.txt"]);
    git2_ok(&clone, &["commit", "-m", "feat commit"]);

    let _undone = git2_ok(&clone, &["undo"]);
    let _redone = git2_ok(&clone, &["redo"]);
    git2_ok(&clone, &["verify", "--json"]);
    git_ok(&clone, &["fsck", "--full", "--strict"]);

    // Mirror push privacy check: sidecar/shallow recovery files must never leak into mirror remote
    let mirror = tmp.path().join("mirror.git");
    git_ok(
        tmp.path(),
        &[
            "clone",
            "--bare",
            "--quiet",
            &format!("file://{}", tmp.path().join("origin").display()),
            mirror.to_str().unwrap(),
        ],
    );
    git_ok(&mirror, &["config", "receive.shallowUpdate", "true"]);
    git_ok(
        &clone,
        &["push", "--quiet", "--mirror", mirror.to_str().unwrap()],
    );
    assert!(!mirror.join("git2").exists());
}

#[test]
fn external_filter_cli_flags_and_offline_undo_with_empty_path() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    git_ok(&repo, &["init", "--quiet", "-b", "main"]);
    fs::write(repo.join("base.txt"), b"base\n").unwrap();
    git_ok(&repo, &["add", "base.txt"]);
    git_ok(&repo, &["commit", "-q", "-m", "init"]);

    let sentinel = tmp.path().join("local_ran");
    let clean_script = tmp.path().join("clean_driver.sh");
    crate::write_executable_script(
        &clean_script,
        format!("#!/bin/sh\ntouch {}\ntr a-z A-Z\n", sentinel.display()).as_bytes(),
    );
    git_ok(
        &repo,
        &["config", "filter.up.clean", clean_script.to_str().unwrap()],
    );
    git_ok(&repo, &["config", "filter.up.smudge", "tr A-Z a-z"]);
    git_ok(&repo, &["config", "filter.up.required", "true"]);
    fs::write(repo.join(".gitattributes"), b"*.up filter=up\n").unwrap();
    fs::write(repo.join("msg.up"), b"hello cli filter\n").unwrap();

    git2_ok(&repo, &["adopt"]);
    git2_ok(&repo, &["add", ".gitattributes"]);

    // Default Auto policy refuses repo-local filter without running script
    let blocked = git2(&repo, &["add", "msg.up"]);
    assert!(!blocked.status.success());
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("--run-filters"),
        "expected --run-filters hint, got: {}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert!(!sentinel.exists());

    // `--no-filters` refuses required filter
    let denied = git2(&repo, &["add", "--no-filters", "msg.up"]);
    assert!(!denied.status.success());

    // `--run-filters` allows repo-local filter execution and stages cleaned content
    git2_ok(&repo, &["add", "--run-filters", "msg.up"]);
    assert!(sentinel.exists());
    git2_ok(&repo, &["commit", "-m", "filtered"]);
    assert_eq!(
        git_ok(&repo, &["show", "HEAD:msg.up"]),
        "HELLO CLI FILTER\n"
    );

    // Subcommand-trailing `--run-filters` works on `git2 stash push/pop --run-filters`
    fs::write(repo.join("msg.up"), b"stashed change\n").unwrap();
    git2_ok(&repo, &["stash", "push", "--run-filters"]);
    git2_ok(&repo, &["stash", "pop", "--run-filters"]);
    assert_eq!(fs::read(repo.join("msg.up")).unwrap(), b"stashed change\n");

    // Smudge via `reset --hard --run-filters` after clobbering worktree
    fs::write(repo.join("msg.up"), b"dirty\n").unwrap();
    git2_ok(&repo, &["reset", "--hard", "--run-filters", "HEAD"]);
    assert_eq!(
        fs::read(repo.join("msg.up")).unwrap(),
        b"hello cli filter\n"
    );

    // Delete filter binary AND run `git2 undo` with PATH="" -> offline recovery succeeds!
    fs::remove_file(&clean_script).unwrap();
    let offline = git2_with_env(&repo, &["undo"], &[("PATH", "")]);
    assert!(
        offline.status.success(),
        "offline undo with PATH=\"\" failed:\n{}",
        String::from_utf8_lossy(&offline.stderr)
    );
    assert_eq!(fs::read(repo.join("msg.up")).unwrap(), b"dirty\n");

    // And redo restores back offline too!
    let offline_redo = git2_with_env(&repo, &["redo"], &[("PATH", "")]);
    assert!(
        offline_redo.status.success(),
        "offline redo failed:\n{}",
        String::from_utf8_lossy(&offline_redo.stderr)
    );
    assert_eq!(
        fs::read(repo.join("msg.up")).unwrap(),
        b"hello cli filter\n"
    );
}
