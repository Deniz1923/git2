use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git2")
}

fn git2_bytes(directory: &Path, arguments: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0300")
        .env("GIT_COMMITTER_DATE", "1700000000 +0300")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn setup() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(dir.path().join("file.txt"), b"one\ntwo\nthree\n").unwrap();
    fs::write(dir.path().join("bin.dat"), b"\x00one").unwrap();
    fs::write(
        dir.path().join(OsStr::from_bytes(b"weird_\xff name")),
        b"weird\n",
    )
    .unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "base"]);
    fs::write(dir.path().join("file.txt"), b"one\nTWO\nthree\n").unwrap();
    fs::write(dir.path().join("bin.dat"), b"\x00two").unwrap();
    fs::write(
        dir.path().join(OsStr::from_bytes(b"weird_\xff name")),
        b"weird2\n",
    )
    .unwrap();
    dir
}

#[test]
fn cli_diff_matches_git_in_an_unadopted_repository() {
    let dir = setup();
    for args in [
        vec!["diff"],
        vec!["diff", "--stat"],
        vec!["diff", "--cached"],
        vec!["diff", "--cached", "--stat"],
        vec!["diff", "HEAD"],
        vec!["diff", "HEAD", "HEAD"],
        vec!["diff", "--stat", "HEAD", "HEAD"],
        vec!["diff", "--", "file.txt"],
    ] {
        let mut git_args = vec!["-c", "core.quotePath=true"];
        git_args.extend_from_slice(&args);
        let expected = git(dir.path(), &git_args);
        let actual = git2(dir.path(), &args);
        assert!(
            actual.status.success(),
            "git2 {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert!(actual.stderr.is_empty(), "unexpected stderr for {args:?}");
        assert_eq!(actual.stdout, expected, "git2 {args:?}");
    }
    assert!(!dir.path().join(".git/git2").exists());
}

#[test]
fn cli_diff_accepts_byte_unsafe_literal_pathspecs() {
    let dir = setup();
    let raw = OsStr::from_bytes(b"weird_\xff name");
    let args: [&OsStr; 3] = [OsStr::new("diff"), OsStr::new("--"), raw];
    let actual = git2_bytes(dir.path(), &args);
    assert!(
        actual.status.success(),
        "{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    let git_args: [&OsStr; 4] = [
        OsStr::new("-c"),
        OsStr::new("core.quotePath=true"),
        OsStr::new("diff"),
        raw,
    ];
    let expected = Command::new("git")
        .args(git_args)
        .current_dir(dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git");
    assert!(expected.status.success());
    assert_eq!(actual.stdout, expected.stdout);
    assert!(
        String::from_utf8_lossy(&actual.stdout).contains("\\377"),
        "path must be C-quoted like git: {}",
        String::from_utf8_lossy(&actual.stdout)
    );
}

#[test]
fn cli_diff_rich_flags_match_git() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(
        dir.path().join("old.txt"),
        b"The quick brown fox\njumps over the lazy dog\nsecond line here\n",
    )
    .unwrap();
    fs::write(dir.path().join("copy.txt"), b"alpha\nbeta\ngamma\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "base"]);
    git(dir.path(), &["mv", "old.txt", "new.txt"]);
    fs::write(
        dir.path().join("new.txt"),
        b"The slow brown fox\njumps over the lazy cat\nsecond line here\nnew line\n",
    )
    .unwrap();
    fs::write(dir.path().join("copied.txt"), b"alpha\nbeta\ngamma\n").unwrap();
    git(dir.path(), &["add", "-A"]);

    for args in [
        vec!["diff", "--cached", "-M"],
        vec!["diff", "--cached", "-M", "--name-status"],
        vec!["diff", "--cached", "-M", "--numstat"],
        vec!["diff", "--cached", "-M", "--raw"],
        vec!["diff", "--cached", "-M", "--stat"],
        vec!["diff", "--cached", "-M", "--word-diff=plain"],
        vec!["diff", "--cached", "-C", "--find-copies-harder"],
        vec!["diff", "--cached", "--no-renames"],
        vec!["diff", "--word-diff=porcelain"],
        vec!["diff", "-U0"],
    ] {
        let expected = git(dir.path(), &args);
        let actual = git2(dir.path(), &args);
        assert!(
            actual.status.success(),
            "git2 {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, expected, "git2 {args:?}");
    }
}

#[test]
fn cli_show_matches_git_for_objects_and_revisions() {
    let dir = setup();
    let tree = String::from_utf8(git(dir.path(), &["rev-parse", "HEAD^{tree}"])).unwrap();
    let blob = String::from_utf8(git(dir.path(), &["rev-parse", "HEAD:file.txt"])).unwrap();
    let head = String::from_utf8(git(dir.path(), &["rev-parse", "HEAD"])).unwrap();
    git(dir.path(), &["tag", "-a", "-m", "tag message", "v1"]);
    for args in [
        vec!["show"],
        vec!["show", "HEAD"],
        vec!["show", "v1"],
        vec!["show", tree.trim()],
        vec!["show", "HEAD^{tree}"],
        vec!["show", blob.trim()],
        vec!["show", "HEAD:file.txt"],
        vec!["show", &head.trim()[..7]],
    ] {
        let expected = git(dir.path(), &args);
        let actual = git2(dir.path(), &args);
        assert!(
            actual.status.success(),
            "git2 {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, expected, "git2 {args:?}");
    }
    assert!(!dir.path().join(".git/git2").exists());
}

#[test]
fn cli_diff_and_show_argument_errors() {
    let dir = setup();

    let staged_two = git2(dir.path(), &["diff", "--staged", "HEAD", "HEAD"]);
    assert!(!staged_two.status.success());
    assert!(
        String::from_utf8_lossy(&staged_two.stderr).contains("--staged accepts at most one commit")
    );

    let cached_alias = git2(dir.path(), &["diff", "--cached"]);
    assert!(cached_alias.status.success());

    let too_many = git2(dir.path(), &["diff", "a", "b", "c"]);
    assert!(!too_many.status.success());
    assert!(String::from_utf8_lossy(&too_many.stderr).contains("ambiguous argument 'a'"));

    let unknown_flag = git2(dir.path(), &["diff", "--nope"]);
    assert!(!unknown_flag.status.success());
    assert!(String::from_utf8_lossy(&unknown_flag.stderr).contains("--nope"));

    let unknown_revision = git2(dir.path(), &["diff", "does-not-exist"]);
    assert!(!unknown_revision.status.success());
    assert!(String::from_utf8_lossy(&unknown_revision.stderr).contains("unknown revision"));

    let outside = git2(dir.path(), &["diff", "--", "../outside"]);
    assert!(!outside.status.success());
    assert!(String::from_utf8_lossy(&outside.stderr).contains("escapes repository worktree"));

    let unborn = tempfile::tempdir().unwrap();
    git(unborn.path(), &["init", "--quiet", "-b", "main"]);
    let show_unborn = git2(unborn.path(), &["show"]);
    assert!(!show_unborn.status.success());
    assert!(String::from_utf8_lossy(&show_unborn.stderr).contains("does not have any commits yet"));
}

#[test]
fn cli_diff_refuses_more_than_two_commits_at_the_core_boundary() {
    let dir = setup();
    let args: Vec<OsString> = [
        OsStr::new("diff"),
        OsStr::new("HEAD"),
        OsStr::new("HEAD"),
        OsStr::new("HEAD"),
    ]
    .iter()
    .map(|value| value.to_os_string())
    .collect();
    let refs: Vec<&OsStr> = args.iter().map(OsString::as_os_str).collect();
    let output = git2_bytes(dir.path(), &refs);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("at most two commits"));
}

#[test]
fn cli_diff_disambiguates_revisions_and_paths_without_separator() {
    let dir = setup();
    for args in [
        vec!["diff", "file.txt"],
        vec!["diff", "HEAD", "file.txt"],
        vec!["diff", "--staged", "file.txt"],
        vec!["diff", "HEAD", "--", "file.txt"],
    ] {
        let mut git_args = vec!["-c", "core.quotePath=true"];
        git_args.extend_from_slice(&args);
        let expected = git(dir.path(), &git_args);
        let actual = git2(dir.path(), &args);
        assert!(
            actual.status.success(),
            "git2 {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, expected, "git2 {args:?}");
    }

    // A name that is both a branch and a file, and a name that is neither, must both fail.
    fs::write(dir.path().join("main"), b"file named like the branch\n").unwrap();
    for arg in ["main", "no-such-thing"] {
        let expected = Command::new("git")
            .args(["diff", arg])
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(!expected.status.success(), "git diff {arg} should fail");
        let actual = git2(dir.path(), &["diff", arg]);
        assert!(
            !actual.status.success(),
            "git2 diff {arg} should fail, got {}",
            String::from_utf8_lossy(&actual.stdout)
        );
        assert!(String::from_utf8_lossy(&actual.stderr).contains("ambiguous argument"));
    }
}

#[test]
#[allow(clippy::format_push_string)]
fn cli_wide_stat_and_merge_show_match_git() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    fs::create_dir_all(dir.path().join("directory-with-a-fairly-long-name")).unwrap();
    let path = dir
        .path()
        .join("directory-with-a-fairly-long-name/file-name.rs");
    let mut contents = String::new();
    for index in 0..700 {
        contents.push_str(&format!("line {index}\n"));
    }
    fs::write(&path, &contents).unwrap();
    fs::write(dir.path().join("short.txt"), b"one\ntwo\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "base"]);
    for index in 0..900 {
        contents.push_str(&format!("added {index}\n"));
    }
    fs::write(&path, &contents).unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "wide"]);

    for args in [
        vec!["log", "--stat", "-1"],
        vec!["show", "--stat", "HEAD"],
        vec!["show", "--numstat", "HEAD"],
    ] {
        let expected = git(dir.path(), &args);
        let actual = git2(dir.path(), &args);
        assert!(
            actual.status.success(),
            "git2 {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, expected, "git2 {args:?}");
    }

    fs::write(dir.path().join("a.txt"), b"one\ntwo\nthree\n").unwrap();
    fs::write(dir.path().join("b.txt"), b"one\ntwo\nthree\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "merge base"]);
    git(dir.path(), &["checkout", "--quiet", "-b", "side"]);
    fs::write(dir.path().join("a.txt"), b"one\nside\nthree\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "side"]);
    git(dir.path(), &["checkout", "--quiet", "main"]);
    fs::write(dir.path().join("b.txt"), b"one\nmain\nthree\n").unwrap();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "main"]);
    git(
        dir.path(),
        &["merge", "--quiet", "--no-ff", "side", "-m", "merge side"],
    );
    for args in [vec!["show", "HEAD"], vec!["show", "--name-status", "HEAD"]] {
        let expected = git(dir.path(), &args);
        let actual = git2(dir.path(), &args);
        assert!(
            actual.status.success(),
            "git2 {args:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, expected, "git2 {args:?}");
    }
}

#[test]
fn hex_named_branch_is_not_shadowed_by_an_object_prefix() {
    let dir = setup();
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "second"]);
    let short = String::from_utf8(git(dir.path(), &["rev-parse", "--short=7", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    assert!(short.len() >= 4 && short.len() < 40);
    git(dir.path(), &["branch", &short, "HEAD~1"]);
    let branch_oid = String::from_utf8(git(
        dir.path(),
        &["rev-parse", &format!("refs/heads/{short}")],
    ))
    .unwrap()
    .trim()
    .to_owned();

    let output = git2(dir.path(), &["show", &short]);
    assert!(
        output.status.success(),
        "git2 show {short}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let first_line = String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    assert_eq!(
        first_line,
        format!("commit {branch_oid}"),
        "a hex-named branch must take precedence over an object prefix"
    );
}

fn init_pair() -> (tempfile::TempDir, tempfile::TempDir) {
    let real = tempfile::tempdir().unwrap();
    let ours = tempfile::tempdir().unwrap();
    for dir in [real.path(), ours.path()] {
        git(dir, &["init", "--quiet", "-b", "main"]);
        git(dir, &["config", "user.name", "git2 test"]);
        git(dir, &["config", "user.email", "git2@example.invalid"]);
    }
    (real, ours)
}

#[test]
fn tree_diff_pathspec_limits_files_present_on_both_sides() {
    let dir = setup();
    fs::create_dir_all(dir.path().join("sub")).unwrap();
    for name in ["top.txt", "sub/in.txt"] {
        fs::write(dir.path().join(name), b"old\n").unwrap();
    }
    git(dir.path(), &["add", "-A"]);
    git(dir.path(), &["commit", "--quiet", "-m", "both"]);
    for name in ["top.txt", "sub/in.txt"] {
        fs::write(dir.path().join(name), b"new\n\nend\n").unwrap();
    }
    git(dir.path(), &["commit", "--quiet", "-am", "change"]);
    for spec in ["sub", "top.txt", "missing", ":(exclude)sub"] {
        let args = ["diff", "--color=always", "HEAD~1", "HEAD", "--", spec];
        let actual = git2(dir.path(), &args);
        assert_eq!(actual.stdout, git(dir.path(), &args), "{spec}");
    }
}

#[test]
fn type_change_diff_is_delete_plus_add_and_applies() {
    let (real, ours) = init_pair();
    for dir in [real.path(), ours.path()] {
        symlink("target", dir.join("l")).unwrap();
        git(dir, &["add", "l"]);
        git(dir, &["commit", "--quiet", "-m", "base"]);
        fs::remove_file(dir.join("l")).unwrap();
        fs::write(dir.join("l"), b"target\n").unwrap();
    }
    let adopt = git2(ours.path(), &["adopt"]);
    assert!(adopt.status.success(), "git2 adopt failed");

    let expected = git(real.path(), &["diff"]);
    let actual = git2(ours.path(), &["diff"]);
    assert!(
        actual.status.success(),
        "git2 diff failed: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, expected, "type-change diff differs from Git");

    git(real.path(), &["restore", "--", "."]);
    let patch_path = real.path().join("ours.diff");
    fs::write(&patch_path, &actual.stdout).unwrap();
    let applied = std::process::Command::new("git")
        .args(["apply", "--check"])
        .arg(&patch_path)
        .current_dir(real.path())
        .output()
        .unwrap();
    assert!(
        applied.status.success(),
        "git apply rejects git2's type-change patch: {}",
        String::from_utf8_lossy(&applied.stderr)
    );
}

#[test]
fn intent_to_add_entries_are_absent_from_diffs() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "git2 test"]);
    git(
        dir.path(),
        &["config", "user.email", "git2@example.invalid"],
    );
    fs::write(dir.path().join("f"), b"base\n").unwrap();
    git(dir.path(), &["add", "f"]);
    git(dir.path(), &["commit", "--quiet", "-m", "base"]);
    fs::write(dir.path().join("n"), b"new\n").unwrap();
    git(dir.path(), &["add", "-N", "n"]);
    fs::write(dir.path().join("f"), b"base\nmod\n").unwrap();
    let adopt = git2(dir.path(), &["adopt"]);
    assert!(adopt.status.success(), "git2 adopt failed");

    for args in [vec!["diff"], vec!["diff", "--staged"]] {
        let actual = git2(dir.path(), &args);
        assert!(
            actual.status.success(),
            "git2 {args:?} failed: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, git(dir.path(), &args), "git2 {args:?}");
    }
}

#[test]
fn show_message_body_expands_tabs_and_drops_trailing_blank_lines() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "git2 test"]);
    git(
        dir.path(),
        &["config", "user.email", "git2@example.invalid"],
    );
    let msgdir = tempfile::tempdir().unwrap();
    let message = msgdir.path().join("msg.txt");
    fs::write(&message, b"subject\n\nbefore\tafter\n\n").unwrap();
    fs::write(dir.path().join("f"), b"x\n").unwrap();
    git(dir.path(), &["add", "f"]);
    git(
        dir.path(),
        &[
            "commit",
            "--quiet",
            "--cleanup=verbatim",
            "-F",
            message.to_str().unwrap(),
        ],
    );
    let adopt = git2(dir.path(), &["adopt"]);
    assert!(adopt.status.success(), "git2 adopt failed");

    let actual = git2(dir.path(), &["show", "--no-patch"]);
    assert!(
        actual.status.success(),
        "git2 show failed: {}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(actual.stdout, git(dir.path(), &["show", "--no-patch"]));
}
