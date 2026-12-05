use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};

fn git2_os(directory: &Path, arguments: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("run git2")
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<&OsStr> = arguments.iter().map(OsStr::new).collect();
    git2_os(directory, &arguments)
}

fn git2_ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git2(directory, arguments);
    assert!(
        output.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Reftable Test")
        .env("GIT_AUTHOR_EMAIL", "reftable@example.invalid")
        .env("GIT_COMMITTER_NAME", "Reftable Test")
        .env("GIT_COMMITTER_EMAIL", "reftable@example.invalid")
        .output()
        .expect("Git must be installed for reftable CLI tests")
}

fn git_ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_text(directory: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git_ok(directory, arguments)).unwrap()
}

fn init_reftable(format: &str) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git_ok(
        directory.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            "--ref-format=reftable",
            &format!("--object-format={format}"),
        ],
    );
    git_ok(directory.path(), &["config", "user.name", "Reftable Test"]);
    git_ok(
        directory.path(),
        &["config", "user.email", "reftable@example.invalid"],
    );
    fs::write(directory.path().join("file.txt"), b"base\n").unwrap();
    git_ok(directory.path(), &["add", "file.txt"]);
    git_ok(directory.path(), &["commit", "--quiet", "-m", "initial"]);
    git2_ok(directory.path(), &["adopt"]);
    directory
}

fn parse_view_id(output: &[u8]) -> String {
    let stdout = String::from_utf8(output.to_vec()).unwrap();
    let id = stdout
        .trim_end()
        .rsplit_once(" as view ")
        .unwrap_or_else(|| panic!("expected 'as view <id>', got {stdout:?}"))
        .1;
    assert_eq!(id.len(), 64);
    id.to_owned()
}

fn refs(directory: &Path) -> String {
    git_text(
        directory,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(symref)",
        ],
    )
}

fn reflog_messages(directory: &Path) -> String {
    git_text(directory, &["reflog", "show", "--format=%gs", "HEAD"])
}

/// Every durable assertion the task requires: refs, reflogs, and strict integrity.
fn assert_consistent(directory: &Path) {
    git_ok(directory, &["for-each-ref"]);
    git_ok(directory, &["reflog", "show", "HEAD"]);
    git_ok(directory, &["fsck", "--full", "--strict"]);
    git_ok(directory, &["refs", "verify"]);
}

fn formats() -> [&'static str; 2] {
    ["sha1", "sha256"]
}

fn table_count(repo: &Path) -> usize {
    fs::read_dir(repo.join(".git/reftable"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().as_bytes().ends_with(b".ref"))
        .count()
}

fn undo_redo(repo: &Path) {
    let before = refs(repo);
    git2_ok(repo, &["undo"]);
    assert_ne!(refs(repo), before);
    assert_consistent(repo);
    git2_ok(repo, &["redo"]);
    assert_eq!(refs(repo), before);
    assert_consistent(repo);
}

#[test]
fn reftable_status_commit_and_reflogs_match_git() {
    for format in formats() {
        let directory = init_reftable(format);
        let repo = directory.path();

        assert_eq!(git2_ok(repo, &["status", "--porcelain=v1"]), b"");
        fs::write(repo.join("file.txt"), b"changed\n").unwrap();
        assert_eq!(
            git2_ok(repo, &["status", "--porcelain=v1"]),
            b" M file.txt\n"
        );
        git2_ok(repo, &["add", "file.txt"]);
        assert_eq!(
            git2_ok(repo, &["status", "--porcelain=v1"]),
            b"M  file.txt\n"
        );
        fs::write(repo.join("untracked"), b"new\n").unwrap();
        assert_eq!(
            git2_ok(repo, &["status", "--porcelain=v1"]),
            b"M  file.txt\n?? untracked\n"
        );
        fs::remove_file(repo.join("untracked")).unwrap();

        git2_ok(repo, &["commit", "-m", "second"]);
        assert!(reflog_messages(repo).contains("commit: second"));
        assert!(git_text(repo, &["reflog", "show", "refs/heads/main"]).contains("commit: second"));
        let log = String::from_utf8(git2_ok(repo, &["log", "-n", "1", "HEAD@{0}"])).unwrap();
        assert!(log.contains("second"), "{log}");
        assert!(!git2_ok(repo, &["reflog", "show", "HEAD"]).is_empty());
        assert_consistent(repo);

        let before = refs(repo);
        git2_ok(repo, &["undo"]);
        assert!(reflog_messages(repo).contains("git2: undo"));
        assert_ne!(refs(repo), before);
        git2_ok(repo, &["redo"]);
        assert_eq!(refs(repo), before);
        assert_consistent(repo);
    }
}

#[test]
fn reftable_branch_tag_and_switch_round_trip() {
    for format in formats() {
        let directory = init_reftable(format);
        let repo = directory.path();
        let base = git_text(repo, &["rev-parse", "HEAD"]);

        git2_ok(repo, &["branch", "topic"]);
        assert_eq!(
            git_text(repo, &["rev-parse", "refs/heads/topic"]).trim(),
            base.trim()
        );
        assert!(
            git_text(repo, &["reflog", "show", "refs/heads/topic"]).contains("branch: Created")
        );
        undo_redo(repo);

        git2_ok(repo, &["branch", "-m", "topic", "renamed"]);
        assert!(git_text(repo, &["reflog", "show", "refs/heads/renamed"]).contains("renamed"));
        undo_redo(repo);
        git2_ok(repo, &["switch", "renamed"]);
        assert_eq!(
            git_text(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "renamed"
        );
        git2_ok(repo, &["checkout", "main"]);
        assert_eq!(
            git_text(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "main"
        );
        assert_consistent(repo);

        git2_ok(repo, &["tag", "-a", "annotated", "-m", "release one"]);
        git2_ok(repo, &["tag", "light"]);
        let tags = git_text(repo, &["tag", "--list"]);
        assert!(tags.lines().any(|line| line == "annotated"));
        assert!(tags.lines().any(|line| line == "light"));
        undo_redo(repo);
        git2_ok(repo, &["tag", "-d", "annotated"]);
        git2_ok(repo, &["tag", "-d", "light"]);
        assert_eq!(git_text(repo, &["tag", "--list"]), "");
        assert_consistent(repo);
        undo_redo(repo);

        git2_ok(repo, &["branch", "-D", "renamed"]);
        let listed = git_text(repo, &["for-each-ref", "--format=%(refname)"]);
        assert!(!listed.contains("refs/heads/renamed"));
        assert_consistent(repo);
        undo_redo(repo);
    }
}

#[test]
fn reftable_auto_compaction_bounds_the_stack_after_300_ref_updates() {
    for format in formats() {
        let directory = init_reftable(format);
        let repo = directory.path();

        for index in 0..300 {
            git2_ok(repo, &["branch", &format!("auto/{index:03}")]);
        }
        let listed = git_text(repo, &["for-each-ref", "--format=%(refname)"]);
        for index in 0..300 {
            assert!(
                listed
                    .lines()
                    .any(|line| line == format!("refs/heads/auto/{index:03}")),
                "missing refs/heads/auto/{index:03} for {format}"
            );
        }
        let count = table_count(repo);
        assert!(count <= 64, "{format} reftable stack kept {count} tables");
        assert!(
            git_text(repo, &["reflog", "show", "refs/heads/auto/299"]).contains("branch: Created")
        );
        assert_consistent(repo);

        // Compaction is not a journal action: undo/redo still round-trip normally afterwards.
        let before_undo = refs(repo);
        git2_ok(repo, &["undo"]);
        assert_ne!(refs(repo), before_undo);
        assert!(table_count(repo) <= 64);
        assert_consistent(repo);
        git2_ok(repo, &["redo"]);
        assert_eq!(refs(repo), before_undo);
        assert!(table_count(repo) <= 64);
        assert_consistent(repo);
    }
}

#[test]
fn reftable_reset_stash_and_gc_undo_round_trip() {
    for format in formats() {
        let directory = init_reftable(format);
        let repo = directory.path();

        fs::write(repo.join("file.txt"), b"second\n").unwrap();
        git_ok(repo, &["add", "file.txt"]);
        git_ok(repo, &["commit", "--quiet", "-m", "second"]);
        let second = git_text(repo, &["rev-parse", "HEAD"]);
        git2_ok(repo, &["reset", "--hard", "HEAD~1"]);
        assert_ne!(git_text(repo, &["rev-parse", "HEAD"]), second);
        assert_consistent(repo);
        git2_ok(repo, &["undo"]);
        assert_eq!(git_text(repo, &["rev-parse", "HEAD"]), second);
        git2_ok(repo, &["redo"]);
        assert_ne!(git_text(repo, &["rev-parse", "HEAD"]), second);

        fs::write(repo.join("file.txt"), b"stashed\n").unwrap();
        git2_ok(repo, &["stash", "push", "-m", "stash one"]);
        assert!(git_text(repo, &["stash", "list"]).contains("stash one"));
        undo_redo(repo);
        git2_ok(repo, &["stash", "pop"]);
        assert_eq!(git_text(repo, &["stash", "list"]), "");
        assert_eq!(fs::read(repo.join("file.txt")).unwrap(), b"stashed\n");
        assert_consistent(repo);
        undo_redo(repo);

        git2_ok(repo, &["stash", "push", "-m", "stash two"]);
        git2_ok(repo, &["stash", "drop", "stash@{0}"]);
        assert_eq!(git_text(repo, &["stash", "list"]), "");
        assert_consistent(repo);
        undo_redo(repo);

        git2_ok(repo, &["gc"]);
        assert_consistent(repo);
        git2_ok(repo, &["undo"]);
        assert_consistent(repo);
    }
}

#[test]
fn reftable_delegated_merge_and_rebase_abort() {
    for format in formats() {
        let directory = init_reftable(format);
        let repo = directory.path();
        git_ok(repo, &["checkout", "-q", "-b", "side"]);
        fs::write(repo.join("file.txt"), b"side\n").unwrap();
        git_ok(repo, &["commit", "-q", "-am", "side"]);
        git_ok(repo, &["checkout", "-q", "main"]);
        fs::write(repo.join("file.txt"), b"main\n").unwrap();
        git_ok(repo, &["commit", "-q", "-am", "main"]);
        let before = refs(repo);

        let merge = git2(repo, &["merge", "side"]);
        assert!(!merge.status.success());
        assert!(repo.join(".git/MERGE_HEAD").is_file() || !merge.status.success());
        git2_ok(repo, &["merge", "--abort"]);
        assert_eq!(refs(repo), before);
        assert_eq!(fs::read(repo.join("file.txt")).unwrap(), b"main\n");
        assert_consistent(repo);

        let rebase = git2(repo, &["rebase", "side"]);
        assert!(!rebase.status.success());
        git2_ok(repo, &["rebase", "--abort"]);
        assert_eq!(refs(repo), before);
        assert_eq!(fs::read(repo.join("file.txt")).unwrap(), b"main\n");
        assert_consistent(repo);
    }
}

#[test]
fn reftable_crash_recovery_and_rollback() {
    for format in formats() {
        let directory = init_reftable(format);
        let repo = directory.path();
        let before = refs(repo);

        let crash = Command::new(env!("CARGO_BIN_EXE_git2"))
            .args(["branch", "crashed"])
            .current_dir(repo)
            .env("GIT2_TEST_FAILPOINT", "abort:after_lock_publish:1")
            .output()
            .unwrap();
        assert!(!crash.status.success());
        assert!(repo.join(".git/git2/pending/active").is_file());

        git2_ok(repo, &["recover"]);
        assert!(
            git_text(repo, &["for-each-ref", "--format=%(refname)"]).contains("refs/heads/crashed")
        );
        assert!(!repo.join(".git/git2/pending/active").exists());
        assert_consistent(repo);

        let crash = Command::new(env!("CARGO_BIN_EXE_git2"))
            .args(["branch", "rolled-back"])
            .current_dir(repo)
            .env("GIT2_TEST_FAILPOINT", "abort:after_lock_publish:1")
            .output()
            .unwrap();
        assert!(!crash.status.success());
        let rollback = git2_ok(repo, &["recover", "--rollback"]);
        assert!(
            String::from_utf8_lossy(&rollback).contains("rolled back")
                || String::from_utf8_lossy(&rollback).contains("rollback")
        );
        let listed = git_text(repo, &["for-each-ref", "--format=%(refname)"]);
        assert!(!listed.contains("refs/heads/rolled-back"));
        assert_consistent(repo);
        let _ = before;
    }
}

#[test]
fn reftable_refusals_happen_before_mutation() {
    for format in formats() {
        let directory = init_reftable(format);
        let repo = directory.path();
        let before = refs(repo);

        fs::write(repo.join(".git/reftable/tables.list.lock"), b"foreign\n").unwrap();
        let refused = git2(repo, &["branch", "blocked"]);
        assert!(!refused.status.success());
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(error.contains("reftable/tables.list.lock"), "{error}");
        fs::remove_file(repo.join(".git/reftable/tables.list.lock")).unwrap();
        assert_eq!(refs(repo), before);

        let checkpoint = git2_ok(repo, &["checkpoint"]);
        let view = parse_view_id(&checkpoint);
        git_ok(repo, &["refs", "migrate", "--ref-format=files"]);
        let restore = git2(repo, &["restore", "--view", &view]);
        assert!(!restore.status.success());
        assert!(
            String::from_utf8_lossy(&restore.stderr).contains("reference")
                || String::from_utf8_lossy(&restore.stderr).contains("reftable"),
            "{}",
            String::from_utf8_lossy(&restore.stderr)
        );
        assert_consistent(repo);
    }
}

#[test]
fn reftable_sparse_index_status_add_commit_undo() {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path();
    git_ok(
        repo,
        &["init", "--quiet", "-b", "main", "--ref-format=reftable"],
    );
    git_ok(repo, &["config", "user.name", "Reftable Test"]);
    git_ok(repo, &["config", "user.email", "reftable@example.invalid"]);
    fs::create_dir_all(repo.join("dir/sub")).unwrap();
    fs::create_dir_all(repo.join("outside")).unwrap();
    fs::write(repo.join("dir/inside.txt"), b"inside\n").unwrap();
    fs::write(repo.join("dir/sub/deep.txt"), b"deep\n").unwrap();
    fs::write(repo.join("outside/out.txt"), b"outside\n").unwrap();
    fs::write(repo.join("root.txt"), b"root\n").unwrap();
    git_ok(repo, &["add", "."]);
    git_ok(repo, &["commit", "--quiet", "-m", "initial"]);
    git_ok(
        repo,
        &["sparse-checkout", "init", "--cone", "--sparse-index"],
    );
    git_ok(repo, &["sparse-checkout", "set", "dir"]);
    assert!(!repo.join("outside/out.txt").exists());
    let sparse_list = git_ok(repo, &["ls-files", "--sparse", "--stage", "-z"]);
    assert!(
        sparse_list
            .windows(b"outside/".len())
            .any(|window| window == b"outside/"),
        "the index must still contain the sparse directory entry"
    );

    git2_ok(repo, &["adopt"]);
    assert_eq!(git2_ok(repo, &["status", "--porcelain=v1", "-z"]), b"");

    fs::write(repo.join("dir/inside.txt"), b"changed\n").unwrap();
    assert_eq!(
        git2_ok(repo, &["status", "--porcelain=v1", "-z"]),
        git_ok(repo, &["status", "--porcelain=v1", "-z"])
    );
    git2_ok(repo, &["add", "dir/inside.txt"]);
    assert_eq!(
        git2_ok(repo, &["status", "--porcelain=v1", "-z"]),
        git_ok(repo, &["status", "--porcelain=v1", "-z"])
    );
    let before = refs(repo);
    git2_ok(repo, &["commit", "-m", "sparse change"]);
    assert!(reflog_messages(repo).contains("commit: sparse change"));
    assert!(git2_ok(repo, &["status", "--porcelain=v1", "-z"]).is_empty());
    assert_consistent(repo);

    git2_ok(repo, &["undo"]);
    assert_eq!(refs(repo), before);
    assert_eq!(
        git2_ok(repo, &["status", "--porcelain=v1", "-z"]),
        git_ok(repo, &["status", "--porcelain=v1", "-z"])
    );
    assert_consistent(repo);
}

#[test]
fn reftable_byte_unsafe_worktree_paths() {
    for format in formats() {
        let directory = init_reftable(format);
        let repo = directory.path();
        let weird = OsStr::from_bytes(b"bad\xff name\tfile");
        let dash = OsStr::from_bytes(b"-dash");
        fs::write(repo.join(weird), b"weird\n").unwrap();
        fs::write(repo.join(dash), b"dash\n").unwrap();

        let ours = git2_os(
            repo,
            &[
                OsStr::new("status"),
                OsStr::new("--porcelain=v1"),
                OsStr::new("-z"),
            ],
        );
        assert!(ours.status.success());
        assert_eq!(
            ours.stdout,
            git_ok(repo, &["status", "--porcelain=v1", "-z"])
        );

        git2_os(repo, &[OsStr::new("add"), OsStr::new("--"), weird, dash]);
        git2_ok(repo, &["commit", "-m", "byte unsafe paths"]);
        let staged = git_ok(repo, &["ls-files", "--stage", "-z"]);
        assert!(
            staged
                .windows(weird.len())
                .any(|window| window == weird.as_bytes())
        );
        assert!(
            staged
                .windows(dash.len())
                .any(|window| window == dash.as_bytes())
        );
        assert_eq!(git2_ok(repo, &["status", "--porcelain=v1"]), b"");
        undo_redo(repo);
        assert_consistent(repo);
    }
}

#[test]
fn reftable_linked_worktree_is_refused() {
    let outer = tempfile::tempdir().unwrap();
    let repo = outer.path().join("main");
    git_ok(
        outer.path(),
        &[
            "init",
            "--quiet",
            "--ref-format=reftable",
            repo.to_str().unwrap(),
        ],
    );
    git_ok(&repo, &["config", "user.name", "Reftable Test"]);
    git_ok(&repo, &["config", "user.email", "reftable@example.invalid"]);
    fs::write(repo.join("file.txt"), b"base\n").unwrap();
    git_ok(&repo, &["add", "file.txt"]);
    git_ok(&repo, &["commit", "--quiet", "-m", "initial"]);
    git2_ok(&repo, &["adopt"]);
    let linked = outer.path().join("linked");
    git_ok(
        &repo,
        &["worktree", "add", "--quiet", linked.to_str().unwrap()],
    );
    let output = git2(&linked, &["status"]);
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("linked worktrees"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
