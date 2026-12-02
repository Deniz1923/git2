use std::fs;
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
        .env("GIT_AUTHOR_NAME", "CLI Test")
        .env("GIT_AUTHOR_EMAIL", "cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "CLI Test")
        .env("GIT_COMMITTER_EMAIL", "cli@example.invalid")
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
        "git2 failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout.clone()).unwrap()
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(dir.path().join("base.txt"), b"base v1\n").unwrap();
    git(dir.path(), &["add", "base.txt"]);
    git(dir.path(), &["commit", "--quiet", "-m", "initial"]);
    stdout(&git2(dir.path(), &["adopt"], None));
    dir
}

#[test]
fn cli_checkpoint_message_oplog_path_show_and_diff_view() {
    let dir = init_repo();
    let root = dir.path();

    fs::write(root.join("scratch.txt"), b"scratch v1\nline two\n").unwrap();
    let cp_out = stdout(&git2(root, &["checkpoint", "-m", "before rewrite"], None));
    // Extract view ID (token after "as view ").
    let view1 = cp_out
        .split("as view ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    let prefix1 = &view1[..10];

    // Unchanged labeled checkpoint still appends a labeled operation.
    let cp_noop = stdout(&git2(
        root,
        &["checkpoint", "--message", "mark steady"],
        None,
    ));
    assert!(cp_noop.contains(" as operation "), "{cp_noop}");

    // `oplog` displays message in default and `--oneline` modes, and `--path` filters cleanly.
    let oplog_all = stdout(&git2(root, &["oplog"], None));
    assert!(
        oplog_all.contains("  message: before rewrite\n"),
        "{oplog_all}"
    );
    assert!(
        oplog_all.contains("  message: mark steady\n"),
        "{oplog_all}"
    );

    let oplog_oneline = stdout(&git2(root, &["oplog", "--oneline", "-n", "2"], None));
    assert!(
        oplog_oneline.contains(" # mark steady\n"),
        "{oplog_oneline}"
    );

    let oplog_scratch = stdout(&git2(root, &["oplog", "--path", "scratch.txt"], None));
    assert!(oplog_scratch.contains("before rewrite"), "{oplog_scratch}");
    assert!(!oplog_scratch.contains("mark steady"), "{oplog_scratch}");

    // Modify scratch.txt and base.txt.
    fs::write(root.join("scratch.txt"), b"scratch v2\nline two\n").unwrap();
    fs::write(root.join("base.txt"), b"base edited\n").unwrap();
    let cp2 = stdout(&git2(root, &["checkpoint"], None));
    let view2 = cp2.split_whitespace().last().unwrap().to_owned();

    // `show --view <prefix>` and `show --view <prefix> scratch.txt`
    let show_meta = stdout(&git2(root, &["show", "--view", prefix1], None));
    assert!(show_meta.contains(&format!("view {view1}")), "{show_meta}");
    assert!(show_meta.contains("scratch.txt"), "{show_meta}");

    let show_bytes = stdout(&git2(
        root,
        &["show", "--view", prefix1, "scratch.txt"],
        None,
    ));
    assert_eq!(show_bytes, "scratch v1\nline two\n");

    // `diff --view` view-vs-view, `--stat`, `--`, and view-vs-live
    let diff_views = stdout(&git2(
        root,
        &["diff", "--view", prefix1, &view2[..10], "--", "scratch.txt"],
        None,
    ));
    assert!(diff_views.contains("-scratch v1"), "{diff_views}");
    assert!(diff_views.contains("+scratch v2"), "{diff_views}");
    assert!(!diff_views.contains("base.txt"), "{diff_views}");

    fs::write(root.join("scratch.txt"), b"scratch v3 live\n").unwrap();
    let diff_live_stat = stdout(&git2(root, &["diff", "--view", prefix1, "--stat"], None));
    assert!(diff_live_stat.contains("scratch.txt"), "{diff_live_stat}");
}

#[test]
fn cli_surgical_view_restore_verify_and_sidecar() {
    let dir = init_repo();
    let root = dir.path();

    fs::write(root.join("scratch.txt"), b"scratch v1\nline two\n").unwrap();
    let cp_out = stdout(&git2(root, &["checkpoint", "-m", "before rewrite"], None));
    let view1 = cp_out
        .split("as view ")
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .to_owned();
    let prefix1 = &view1[..10];

    fs::write(root.join("scratch.txt"), b"scratch v3 live\n").unwrap();
    fs::write(root.join("base.txt"), b"base edited\n").unwrap();

    // `restore --view <prefix> --dry-run -- scratch.txt`
    let dry = stdout(&git2(
        root,
        &[
            "restore",
            "--view",
            prefix1,
            "--dry-run",
            "--",
            "scratch.txt",
        ],
        None,
    ));
    assert!(dry.contains("worktree scratch.txt"), "{dry}");
    assert_eq!(
        fs::read(root.join("scratch.txt")).unwrap(),
        b"scratch v3 live\n"
    );

    // Surgical `restore --view <prefix> -- scratch.txt` restores scratch.txt without touching base.txt.
    let restored = stdout(&git2(
        root,
        &["restore", "--view", prefix1, "--", "scratch.txt"],
        None,
    ));
    assert!(
        restored.starts_with(&format!("restored 1 path(s) from view {view1}")),
        "{restored}"
    );
    assert_eq!(
        fs::read(root.join("scratch.txt")).unwrap(),
        b"scratch v1\nline two\n"
    );
    assert_eq!(fs::read(root.join("base.txt")).unwrap(), b"base edited\n");

    // `git2 verify` exits 0 on clean store.
    let verified = stdout(&git2(root, &["verify"], None));
    assert!(
        verified.contains("verified recovery store (sha1):"),
        "{verified}"
    );

    // `git2 sidecar export` + remove + `git2 sidecar import` + `git2 verify`
    let archive_dir = tempfile::tempdir().unwrap();
    let archive = archive_dir.path().join("cli-backup.g2s");
    let exported = stdout(&git2(
        root,
        &["sidecar", "export", archive.to_str().unwrap()],
        None,
    ));
    assert!(exported.contains("exported sidecar ("), "{exported}");

    fs::remove_dir_all(root.join(".git/git2")).unwrap();
    let imported = stdout(&git2(
        root,
        &["sidecar", "import", archive.to_str().unwrap()],
        None,
    ));
    assert!(imported.contains("imported sidecar ("), "{imported}");

    let re_verified = stdout(&git2(root, &["verify"], None));
    assert!(
        re_verified.contains("verified recovery store (sha1):"),
        "{re_verified}"
    );

    // Corrupt a view file -> `git2 verify` exits non-zero.
    let views_dir = root.join(".git/git2/views");
    let first_fanout = fs::read_dir(&views_dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let first_view = fs::read_dir(&first_fanout)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::write(&first_view, b"corrupted view").unwrap();
    let failed_verify = git2(root, &["verify"], None);
    assert!(!failed_verify.status.success());
    assert!(
        String::from_utf8_lossy(&failed_verify.stderr).contains("verification failed"),
        "{}",
        String::from_utf8_lossy(&failed_verify.stderr)
    );

    git(root, &["fsck", "--full", "--strict"]);
}

#[cfg(debug_assertions)]
#[test]
fn cli_surgical_view_restore_crash_recovers_and_rolls_back() {
    for (fp, rollback, expected) in [
        ("abort:after_prepare", false, b"live v2\n".as_slice()),
        ("abort:after_action:0", false, b"saved v1\n".as_slice()),
        ("abort:after_action:0", true, b"live v2\n".as_slice()),
        ("abort:before_finalize", false, b"saved v1\n".as_slice()),
        (
            "abort:after_head_selection",
            false,
            b"saved v1\n".as_slice(),
        ),
    ] {
        let dir = init_repo();
        let root = dir.path();
        fs::write(root.join("target.txt"), b"saved v1\n").unwrap();
        let cp = stdout(&git2(root, &["checkpoint"], None));
        let saved_view = cp.split_whitespace().last().unwrap().to_owned();
        fs::write(root.join("target.txt"), b"live v2\n").unwrap();

        let crashed = git2(
            root,
            &["restore", "--view", &saved_view, "--", "target.txt"],
            Some(fp),
        );
        assert!(!crashed.status.success(), "{fp} should have aborted");
        assert!(root.join(".git/git2/pending/active").exists());

        if rollback {
            stdout(&git2(root, &["recover", "--rollback"], None));
        } else {
            stdout(&git2(root, &["recover"], None));
        }
        assert!(!root.join(".git/git2/pending/active").exists());
        assert_eq!(fs::read(root.join("target.txt")).unwrap(), expected);
        stdout(&git2(root, &["verify"], None));
        git(root, &["fsck", "--full", "--strict"]);
    }
}
