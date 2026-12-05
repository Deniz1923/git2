//! Differential CLI coverage for `show` pathspecs, colored `branch` listings, and gitlinks.
//!
//! Every comparison uses the installed Git binary as the oracle. Repositories carry a local
//! identity so the tests never depend on the developer's global configuration.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git2_os(directory: &Path, arguments: &[OsString]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    git2_os(directory, &arguments)
}

fn git_output(directory: &Path, arguments: &[OsString]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git")
}

fn git_os(directory: &Path, arguments: &[OsString]) -> Vec<u8> {
    let output = git_output(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?}:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    git_os(directory, &arguments)
}

fn init(directory: &Path, extra: &[&str]) {
    let mut args = vec![
        "init".to_owned(),
        "--quiet".to_owned(),
        "-b".to_owned(),
        "main".to_owned(),
    ];
    args.extend(extra.iter().map(|arg| (*arg).to_owned()));
    let args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
    git_os(directory, &args);
    git(directory, &["config", "user.name", "git2 test"]);
    git(directory, &["config", "user.email", "git2@example.invalid"]);
}

fn write(directory: &Path, name: &OsStr, bytes: &[u8]) {
    let path = directory.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn assert_same(repo: &Path, args: &[&str]) -> Vec<u8> {
    let ours = git2(repo, args);
    assert!(
        ours.status.success(),
        "git2 {args:?} failed:\n{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    let arguments: Vec<OsString> = args.iter().map(OsString::from).collect();
    let theirs = git_output(repo, &arguments);
    assert!(
        theirs.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&theirs.stderr)
    );
    assert_eq!(
        ours.stdout,
        theirs.stdout,
        "git2 and git disagree for {args:?}\ngit2:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout)
    );
    ours.stdout
}

fn assert_same_os(repo: &Path, args: &[OsString]) -> Vec<u8> {
    let ours = git2_os(repo, args);
    assert!(
        ours.status.success(),
        "git2 {args:?} failed:\n{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    let theirs = git_output(repo, args);
    assert!(
        theirs.status.success(),
        "git {args:?} failed:\n{}",
        String::from_utf8_lossy(&theirs.stderr)
    );
    assert_eq!(
        ours.stdout, theirs.stdout,
        "git2 and git disagree for {args:?}"
    );
    ours.stdout
}

/// One linear repository with a directory, a space path, and a non-UTF-8 path.
fn show_fixture() -> tempfile::TempDir {
    show_fixture_with(&[])
}

fn show_fixture_with(extra: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, extra);
    write(root, OsStr::new("a.txt"), b"a\n");
    write(root, OsStr::new("b.txt"), b"b\n");
    write(root, OsStr::new("dir/nested.txt"), b"nested\n");
    write(root, OsStr::new("dir space/space name.txt"), b"space\n");
    write(root, OsStr::from_bytes(b"weird_\xff name"), b"weird\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);

    write(root, OsStr::new("a.txt"), b"a changed\n");
    write(root, OsStr::new("b.txt"), b"b changed\n");
    write(root, OsStr::new("dir/nested.txt"), b"nested changed\n");
    write(
        root,
        OsStr::new("dir space/space name.txt"),
        b"space changed\n",
    );
    write(
        root,
        OsStr::from_bytes(b"weird_\xff name"),
        b"weird changed\n",
    );
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "change"]);
    dir
}

#[test]
fn show_pathspecs_match_git_and_disambiguate_revisions() {
    let dir = show_fixture();
    let root = dir.path();
    git(root, &["tag", "-a", "-m", "tag message", "vtag"]);
    for args in [
        vec!["show"],
        vec!["show", "HEAD"],
        vec!["show", "vtag", "--", "a.txt"],
        vec!["show", "vtag", "--", "nonexistent"],
        vec!["show", "--stat"],
        vec!["show", "HEAD", "--", "a.txt"],
        vec!["show", "--stat", "HEAD", "--", "a.txt"],
        vec!["show", "--name-only", "HEAD", "--", "a.txt", "b.txt"],
        vec!["show", "--name-status", "HEAD", "--", "dir"],
        vec!["show", "HEAD", "--", "dir space"],
        vec!["show", "HEAD", "--", "dir space/space name.txt"],
        vec!["show", "HEAD", "--", "nonexistent"],
        vec!["show", "-s", "HEAD", "--", "a.txt"],
        vec!["show", "--format=%s", "HEAD", "--", "a.txt"],
        vec!["show", "--", "a.txt"],
        vec!["show", "HEAD~1", "--", "a.txt", "nonexistent"],
        vec!["show", "--oneline", "HEAD", "--", "dir"],
    ] {
        assert_same(root, &args);
    }
    assert_same_os(
        root,
        &[
            OsString::from("show"),
            OsString::from("HEAD"),
            OsString::from("--"),
            OsString::from_vec(b"weird_\xff name".to_vec()),
        ],
    );
    assert_same_os(
        root,
        &[
            OsString::from("show"),
            OsString::from("HEAD"),
            OsString::from("--"),
            OsString::from_vec(b"weird_\xff*".to_vec()),
        ],
    );
}

#[test]
fn show_pathspecs_match_git_for_sha256() {
    let dir = show_fixture_with(&["--object-format=sha256"]);
    let root = dir.path();
    for args in [
        vec!["show", "HEAD"],
        vec!["show", "--stat", "HEAD", "--", "a.txt"],
        vec!["show", "--name-status", "HEAD", "--", "dir"],
        vec!["show", "HEAD", "--", "nonexistent"],
    ] {
        assert_same(root, &args);
    }
}

#[test]
fn show_combined_merge_diff_pathspecs_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, &[]);
    write(root, OsStr::new("both.txt"), b"base\n");
    write(root, OsStr::new("only.txt"), b"base\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    git(root, &["checkout", "--quiet", "-b", "side"]);
    write(root, OsStr::new("both.txt"), b"side\n");
    git(root, &["commit", "--quiet", "-am", "side"]);
    git(root, &["checkout", "--quiet", "main"]);
    write(root, OsStr::new("both.txt"), b"main\n");
    git(root, &["commit", "--quiet", "-am", "main"]);
    let _ = git_output(root, &[OsString::from("merge"), OsString::from("side")]);
    write(root, OsStr::new("both.txt"), b"resolved\n");
    git(root, &["add", "both.txt"]);
    git(root, &["commit", "--quiet", "-m", "merge"]);

    for args in [
        vec!["show", "HEAD"],
        vec!["show", "HEAD", "--", "both.txt"],
        vec!["show", "HEAD", "--", "only.txt"],
        vec!["show", "HEAD", "--", "both.txt", "only.txt"],
        vec!["show", "--stat", "HEAD", "--", "both.txt"],
        vec!["show", "--name-status", "HEAD", "--", "both.txt"],
        vec!["show", "--cc", "HEAD", "--", "both.txt"],
        vec!["show", "-m", "--stat", "HEAD", "--", "both.txt"],
        vec!["show", "--first-parent", "--stat", "HEAD", "--", "both.txt"],
    ] {
        assert_same(root, &args);
    }
}

fn branch_fixture() -> tempfile::TempDir {
    branch_fixture_with(&[])
}

fn branch_fixture_with(extra: &[&str]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    init(root, extra);
    write(root, OsStr::new("f"), b"one\n");
    git(root, &["add", "f"]);
    git(root, &["commit", "--quiet", "-m", "one"]);
    git(root, &["branch", "feature"]);
    git(root, &["branch", "old"]);
    git(root, &["checkout", "--quiet", "-b", "topic"]);
    write(root, OsStr::new("g"), b"two\n");
    git(root, &["add", "g"]);
    git(root, &["commit", "--quiet", "-m", "two"]);
    git(root, &["checkout", "--quiet", "main"]);
    write(root, OsStr::new("f"), b"three\n");
    git(root, &["commit", "--quiet", "-am", "three"]);

    let upstream = git(root, &["rev-parse", "HEAD~1"]);
    let upstream = String::from_utf8(upstream).unwrap();
    git(
        root,
        &["update-ref", "refs/remotes/origin/main", upstream.trim()],
    );
    git(
        root,
        &["update-ref", "refs/remotes/origin/gone", upstream.trim()],
    );
    git(
        root,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git(root, &["config", "remote.origin.url", "."]);
    git(
        root,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    git(root, &["config", "branch.main.remote", "origin"]);
    git(root, &["config", "branch.main.merge", "refs/heads/main"]);
    git(root, &["config", "branch.topic.remote", "origin"]);
    git(root, &["config", "branch.topic.merge", "refs/heads/main"]);
    git(root, &["config", "branch.feature.remote", "origin"]);
    git(root, &["config", "branch.feature.merge", "refs/heads/gone"]);
    dir
}

#[test]
fn colored_branch_listings_match_git() {
    let dir = branch_fixture();
    let root = dir.path();
    for args in [
        vec!["branch", "--color=always"],
        vec!["branch", "-v", "--color=always"],
        vec!["branch", "-vv", "--color=always"],
        vec!["branch", "-a", "--color=always"],
        vec!["branch", "-a", "-vv", "--color=always"],
        vec!["branch", "-r", "--color=always"],
        vec!["branch", "-r", "-v", "--color=always"],
        vec!["branch", "-a", "-vv", "--color=never"],
        vec!["branch"],
    ] {
        assert_same(root, &args);
    }

    let ours = git2(
        root,
        &[
            "-c",
            "color.branch.current=bold red",
            "-c",
            "color.branch.local=blue",
            "-c",
            "color.branch.remote=magenta",
            "-c",
            "color.branch.upstream=cyan",
            "branch",
            "-a",
            "-vv",
            "--color=always",
        ],
    );
    let theirs = git_output(
        root,
        &[
            "-c",
            "color.branch.current=bold red",
            "-c",
            "color.branch.local=blue",
            "-c",
            "color.branch.remote=magenta",
            "-c",
            "color.branch.upstream=cyan",
            "branch",
            "-a",
            "-vv",
            "--color=always",
        ]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>(),
    );
    assert_eq!(ours.stdout, theirs.stdout);

    git(root, &["config", "color.branch", "always"]);
    assert_same(root, &["branch", "-a", "-vv"]);
    git(root, &["config", "--unset", "color.branch"]);

    git(root, &["checkout", "--quiet", "--detach", "HEAD"]);
    for args in [
        vec!["branch", "--color=always"],
        vec!["branch", "-v", "--color=always"],
        vec!["branch", "-a", "-vv", "--color=always"],
    ] {
        assert_same(root, &args);
    }
}

#[test]
fn colored_branch_listings_match_git_for_sha256() {
    let dir = branch_fixture_with(&["--object-format=sha256"]);
    for args in [
        vec!["branch", "-a", "-vv", "--color=always"],
        vec!["branch", "-r", "-v", "--color=never"],
    ] {
        assert_same(dir.path(), &args);
    }
}

struct SubmoduleFixture {
    _dir: tempfile::TempDir,
    superproject: PathBuf,
    submodule: PathBuf,
}

fn submodule_fixture(
    object_format: Option<&str>,
    reftable_submodule: bool,
    reftable_super: bool,
) -> SubmoduleFixture {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    let init_args = |reftable: bool| -> Vec<String> {
        let mut args = Vec::new();
        if let Some(format) = object_format {
            args.push(format!("--object-format={format}"));
        }
        if reftable {
            args.push("--ref-format=reftable".to_owned());
        }
        args
    };
    let source_args = init_args(reftable_submodule);
    let source_refs: Vec<&str> = source_args.iter().map(String::as_str).collect();
    init(&source, &source_refs);
    write(&source, OsStr::new("f"), b"one\n");
    git(&source, &["add", "f"]);
    git(&source, &["commit", "--quiet", "-m", "one"]);
    write(&source, OsStr::new("f"), b"two\n");
    git(&source, &["commit", "--quiet", "-am", "two"]);
    write(&source, OsStr::new("f"), b"three\n");
    git(&source, &["commit", "--quiet", "-am", "three"]);

    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    let super_args = init_args(reftable_super);
    let super_refs: Vec<&str> = super_args.iter().map(String::as_str).collect();
    init(&superproject, &super_refs);
    write(&superproject, OsStr::new("root.txt"), b"root\n");
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "root"]);
    let source_path = source.to_string_lossy();
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            &source_path,
            "sub",
        ],
    );
    let first = String::from_utf8(git(&source, &["rev-parse", "HEAD~2"])).unwrap();
    git(
        &superproject.join("sub"),
        &["checkout", "--quiet", first.trim()],
    );
    git(&superproject, &["add", "sub"]);
    git(&superproject, &["commit", "--quiet", "-m", "pin first"]);
    let submodule = superproject.join("sub");
    SubmoduleFixture {
        _dir: dir,
        superproject,
        submodule,
    }
}

fn submodule_diff_cases(fixture: &SubmoduleFixture) {
    let root = &fixture.superproject;
    let third = String::from_utf8(git(&fixture.submodule, &["rev-parse", "main"])).unwrap();
    git(&fixture.submodule, &["checkout", "--quiet", third.trim()]);
    for args in [
        vec!["diff"],
        vec!["diff", "--stat"],
        vec!["diff", "--name-only"],
        vec!["diff", "--name-status"],
        vec!["diff", "--numstat"],
        vec!["diff", "--raw"],
        vec!["diff", "HEAD"],
        vec!["diff", "--staged"],
        vec!["diff", "--submodule=short"],
        vec!["diff", "--submodule=log"],
        vec!["diff", "--submodule=log", "--stat"],
        vec!["show", "--submodule=short", "HEAD"],
        vec!["show", "--submodule=log", "HEAD"],
    ] {
        assert_same(root, &args);
    }

    write(&fixture.submodule, OsStr::new("f"), b"dirty\n");
    for args in [
        vec!["diff"],
        vec!["diff", "--stat"],
        vec!["diff", "--name-status"],
        vec!["diff", "--submodule=log"],
        vec!["diff", "HEAD"],
    ] {
        assert_same(root, &args);
    }

    git(root, &["add", "sub"]);
    for args in [
        vec!["diff", "--staged"],
        vec!["diff", "--staged", "--stat"],
        vec!["diff", "--cached", "--submodule=log"],
    ] {
        assert_same(root, &args);
    }
    git(root, &["reset", "--hard", "HEAD"]);
}

#[test]
fn submodule_short_and_log_diffs_match_git_for_files_and_reftable() {
    submodule_diff_cases(&submodule_fixture(None, false, false));
    submodule_diff_cases(&submodule_fixture(Some("sha256"), false, false));
    submodule_diff_cases(&submodule_fixture(None, true, false));
    submodule_diff_cases(&submodule_fixture(None, false, true));
}

#[test]
fn submodule_diff_refuses_reformatting_without_touching_state() {
    let fixture = submodule_fixture(None, false, false);
    let root = &fixture.superproject;
    let third = String::from_utf8(git(&fixture.submodule, &["rev-parse", "main"])).unwrap();
    git(&fixture.submodule, &["checkout", "--quiet", third.trim()]);
    let before = git_os(
        root,
        &[
            OsString::from("status"),
            OsString::from("--porcelain=v1"),
            OsString::from("-z"),
        ],
    );
    let output = git2(root, &["diff", "--submodule=diff"]);
    assert!(!output.status.success(), "git2 accepted --submodule=diff");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--submodule=diff"),
        "refusal should name the option: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let after = git_os(
        root,
        &[
            OsString::from("status"),
            OsString::from("--porcelain=v1"),
            OsString::from("-z"),
        ],
    );
    assert_eq!(before, after);
}

#[test]
fn diff_submodule_config_selects_log() {
    let fixture = submodule_fixture(None, false, false);
    let root = &fixture.superproject;
    let third = String::from_utf8(git(&fixture.submodule, &["rev-parse", "main"])).unwrap();
    git(&fixture.submodule, &["checkout", "--quiet", third.trim()]);
    git(root, &["config", "diff.submodule", "log"]);
    assert_same(root, &["diff"]);
    git(root, &["config", "diff.submodule", "short"]);
    assert_same(root, &["diff"]);
    git(root, &["config", "diff.submodule", "diff"]);
    let output = git2(root, &["diff"]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--submodule=diff"));
}
