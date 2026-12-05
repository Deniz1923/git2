//! Differential regressions for status formats, branch listing, and submodule diffs.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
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

fn git_os(directory: &Path, arguments: &[OsString]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 review")
        .env("GIT_AUTHOR_EMAIL", "review@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "git2 review")
        .env("GIT_COMMITTER_EMAIL", "review@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    let output = git_os(directory, &arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_text(directory: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git(directory, arguments).stdout).unwrap()
}

fn init(directory: &Path) {
    fs::create_dir_all(directory).unwrap();
    git(directory, &["init", "--quiet", "-b", "main"]);
    git(directory, &["config", "user.name", "git2 review"]);
    git(
        directory,
        &["config", "user.email", "review@example.invalid"],
    );
}

fn write(directory: &Path, name: &str, bytes: &[u8]) {
    let path = directory.join(name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, bytes).unwrap();
}

fn assert_parity(directory: &Path, arguments: &[&str]) {
    let ours = git2(directory, arguments);
    assert!(
        ours.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&ours.stderr)
    );
    let theirs = git(directory, arguments);
    assert_eq!(
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout),
        "git2 and git disagree for {arguments:?}"
    );
}

/// A superproject whose submodule gitlink points at an object the submodule does not have.
fn fake_gitlink_repo() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    init(&source);
    write(&source, "f", b"one\n");
    git(&source, &["add", "f"]);
    git(&source, &["commit", "--quiet", "-m", "one"]);
    write(&source, "f", b"two\n");
    git(&source, &["commit", "--quiet", "-am", "two"]);

    let superproject = directory.path().join("super");
    init(&superproject);
    write(&superproject, "root.txt", b"root\n");
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "root"]);
    let source_path = source.to_str().unwrap().to_owned();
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
    git(&superproject, &["commit", "--quiet", "-m", "submodule"]);

    let fake = "1111111111111111111111111111111111111111";
    let cacheinfo = format!("160000,{fake},sub");
    git(
        &superproject,
        &["update-index", "--add", "--cacheinfo", &cacheinfo],
    );
    git(&superproject, &["commit", "--quiet", "-m", "fake gitlink"]);
    directory
}

#[test]
fn submodule_log_missing_commit_matches_git() {
    let directory = fake_gitlink_repo();
    // Git: "Submodule sub 1b098cc...1111111 (commits not present)".
    // git2: aborts with "An object with id 1111... could not be found".
    assert_parity(
        &directory.path().join("super"),
        &["show", "--submodule=log", "HEAD"],
    );
}

#[test]
fn submodule_log_deinitialized_submodule_matches_git() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    init(&source);
    write(&source, "f", b"one\n");
    git(&source, &["add", "f"]);
    git(&source, &["commit", "--quiet", "-m", "one"]);
    write(&source, "f", b"two\n");
    git(&source, &["commit", "--quiet", "-am", "two"]);

    let superproject = directory.path().join("super");
    init(&superproject);
    write(&superproject, "root.txt", b"root\n");
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "root"]);
    let source_path = source.to_str().unwrap().to_owned();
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
    git(&superproject, &["commit", "--quiet", "-m", "submodule"]);
    git(
        &superproject.join("sub"),
        &["checkout", "--quiet", "HEAD~1"],
    );
    git(&superproject, &["add", "sub"]);
    git(
        &superproject,
        &["commit", "--quiet", "-m", "move submodule back"],
    );
    git(&superproject, &["submodule", "deinit", "--force", "sub"]);

    // Git resolves the module store at `.git/modules/sub` and lists the rewound commit.
    assert_parity(&superproject, &["show", "--submodule=log", "HEAD"]);
}

#[test]
fn status_from_subdirectory_uses_cwd_relative_paths() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "root.txt", b"root\n");
    write(root, "sub/inner.txt", b"inner\n");
    git(root, &["add", "-A"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(root, "root.txt", b"changed root\n");
    write(root, "sub/inner.txt", b"changed inner\n");
    let subdirectory = root.join("sub");

    // Git prints `../root.txt` and `inner.txt` from the `sub/` directory.
    assert_parity(&subdirectory, &["status"]);
    assert_parity(&subdirectory, &["status", "-s"]);
}

#[test]
fn status_reports_gone_upstream_like_git() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "a.txt", b"a\n");
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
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
    git(root, &["update-ref", "-d", "refs/remotes/origin/main"]);

    // Git prints "based on 'origin/main', but the upstream is gone".
    assert_parity(root, &["status"]);
    // Git prints `## main...origin/main [gone]`.
    assert_parity(root, &["status", "-sb"]);
}

#[test]
fn status_show_untracked_files_all_config_matches_git() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "base.txt", b"base\n");
    git(root, &["add", "base.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(root, "untracked_dir/first.txt", b"first\n");
    write(root, "untracked_dir/second.txt", b"second\n");
    git(root, &["config", "status.showUntrackedFiles", "all"]);

    // Git expands `untracked_dir/` because status.showUntrackedFiles=all.
    assert_parity(root, &["status"]);
}

#[test]
fn short_status_default_untracked_mode_matches_git() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "base.txt", b"base\n");
    git(root, &["add", "base.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(root, "untracked_dir/first.txt", b"first\n");

    // Git's short/porcelain-v1 default is `normal` (`?? untracked_dir/`); git2
    // defaults to `all` and prints `?? untracked_dir/first.txt`.
    assert_parity(root, &["status", "-s"]);
    assert_parity(root, &["status", "--porcelain=v1"]);
}

#[test]
fn status_short_and_branch_config_match_git() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "a.txt", b"a\n");
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(root, "a.txt", b"changed\n");

    git(root, &["config", "status.short", "true"]);
    let short_ours = git2(root, &["status"]);
    let short_theirs = git(root, &["status"]);
    git(root, &["config", "--unset", "status.short"]);

    git(root, &["config", "status.branch", "true"]);
    let branch_ours = git2(root, &["status", "-s"]);
    let branch_theirs = git(root, &["status", "-s"]);

    let mut failures = Vec::new();
    if short_ours.stdout != short_theirs.stdout {
        failures.push(format!(
            "status.short=true: git2:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&short_ours.stdout),
            String::from_utf8_lossy(&short_theirs.stdout)
        ));
    }
    if branch_ours.stdout != branch_theirs.stdout {
        failures.push(format!(
            "status.branch=true: git2:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&branch_ours.stdout),
            String::from_utf8_lossy(&branch_theirs.stdout)
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

#[test]
fn status_renames_config_matches_git() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "a.txt", b"one\ntwo\nthree\n");
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    git(root, &["mv", "a.txt", "b.txt"]);
    git(root, &["config", "status.renames", "false"]);

    // Git shows a delete plus a new file because status.renames=false.
    assert_parity(root, &["status"]);
}

#[test]
fn detached_head_at_full_oid_is_abbreviated() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "a.txt", b"a\n");
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    let oid = git_text(root, &["rev-parse", "HEAD"]);
    git(root, &["checkout", "--quiet", "--detach", oid.trim()]);

    // Git prints "HEAD detached at <7 chars>".
    assert_parity(root, &["status"]);
}

#[test]
fn long_status_submodule_new_commits_omits_dirty_hint() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source");
    init(&source);
    write(&source, "f", b"one\n");
    git(&source, &["add", "f"]);
    git(&source, &["commit", "--quiet", "-m", "one"]);
    write(&source, "f", b"two\n");
    git(&source, &["commit", "--quiet", "-am", "two"]);
    write(&source, "f", b"three\n");
    git(&source, &["commit", "--quiet", "-am", "three"]);

    let superproject = directory.path().join("super");
    init(&superproject);
    write(&superproject, "root.txt", b"root\n");
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "root"]);
    let source_path = source.to_str().unwrap().to_owned();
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
    git(&superproject, &["commit", "--quiet", "-m", "submodule"]);
    git(
        &superproject.join("sub"),
        &["checkout", "--quiet", "HEAD~2"],
    );
    git(&superproject, &["add", "sub"]);
    git(&superproject, &["commit", "--quiet", "-m", "pin first"]);
    let third = git_text(&superproject.join("sub"), &["rev-parse", "main"]);
    git(
        &superproject.join("sub"),
        &["checkout", "--quiet", third.trim()],
    );

    // Only the submodule's checked-out commit changed. Git prints "(new commits)" without the
    // "commit or discard ... in submodules" hint; Git omits the hint for new commits only.
    assert_parity(&superproject, &["status"]);
}

#[test]
fn branch_list_pattern_is_supported() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "a.txt", b"a\n");
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    git(root, &["branch", "feature"]);
    git(root, &["branch", "fixup"]);

    // `--list` filters the branch listing by wildmatch patterns.
    assert_parity(root, &["branch", "--list", "f*"]);
}

#[test]
fn ignored_matching_and_ignored_pathspecs_match_git() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "tracked.txt", b"tracked\n");
    git(root, &["add", "tracked.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(root, ".gitignore", b"*.o\n");
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "--quiet", "-m", "ignore"]);
    write(root, "a.o", b"a\n");
    write(root, "b/c.o", b"c\n");
    write(root, "d/e.o", b"e\n");

    let ignored_dir = git2(
        root,
        &["status", "--porcelain=v1", "--ignored=matching", "--", "b"],
    );
    let ignored_dir_theirs = git(
        root,
        &["status", "--porcelain=v1", "--ignored=matching", "--", "b"],
    );
    let ignored_file = git2(
        root,
        &[
            "status",
            "--porcelain=v1",
            "--ignored=matching",
            "--",
            "b/c.o",
        ],
    );
    let ignored_file_theirs = git(
        root,
        &[
            "status",
            "--porcelain=v1",
            "--ignored=matching",
            "--",
            "b/c.o",
        ],
    );

    let mut failures = Vec::new();
    if ignored_dir.stdout != ignored_dir_theirs.stdout {
        failures.push(format!(
            "--ignored=matching -- b: git2:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&ignored_dir.stdout),
            String::from_utf8_lossy(&ignored_dir_theirs.stdout)
        ));
    }
    if ignored_file.stdout != ignored_file_theirs.stdout {
        failures.push(format!(
            "--ignored=matching -- b/c.o: git2:\n{}\ngit:\n{}",
            String::from_utf8_lossy(&ignored_file.stdout),
            String::from_utf8_lossy(&ignored_file_theirs.stdout)
        ));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n---\n"));
}

#[test]
fn branch_marks_branch_checked_out_in_another_worktree() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "a.txt", b"a\n");
    git(root, &["add", "a.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    git(root, &["branch", "other"]);
    let worktree = directory.path().join("linked");
    git(
        root,
        &[
            "worktree",
            "add",
            "--quiet",
            worktree.to_str().unwrap(),
            "other",
        ],
    );

    // Git prefixes a `+` for a branch checked out in another linked worktree.
    assert_parity(root, &["branch"]);
    assert_parity(root, &["branch", "--list", "*"]);
}

#[test]
fn status_ignored_matching_with_uno_is_refused_like_git() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    init(root);
    write(root, "base.txt", b"base\n");
    git(root, &["add", "base.txt"]);
    git(root, &["commit", "--quiet", "-m", "base"]);
    write(root, ".gitignore", b"*.o\n");
    write(root, "a.o", b"a\n");

    let arguments = ["status", "--ignored=matching", "-uno"];
    let ours = git2(root, &arguments);
    let theirs = git_os(
        root,
        &arguments.iter().map(OsString::from).collect::<Vec<_>>(),
    );
    assert_eq!(ours.status.code(), theirs.status.code());
    assert_eq!(
        String::from_utf8_lossy(&ours.stderr),
        String::from_utf8_lossy(&theirs.stderr)
    );
    assert!(ours.stdout.is_empty());
}
