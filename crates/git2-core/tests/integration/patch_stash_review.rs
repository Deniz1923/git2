//! Permanent regressions for the RV3 patch/stash review findings: stash index
//! type changes and dirty-index refusal, interactive patch deletion headers,
//! POSIX search and goto parsing, and restore source orientation.

use std::ffi::OsString;
use std::fs;
use std::io::{Cursor, Write as _};
use std::path::Path;
use std::process::{Command, Output, Stdio};

use git2_core::editor::EditorEnv;
use git2_core::patch;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::stash::{self, StashOptions};
use git2_core::undo;

fn git(dir: &Path, args: &[&str], input: Option<&[u8]>) -> Output {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_EDITOR", "true");
    match input {
        Some(bytes) => {
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = command.spawn().unwrap();
            child.stdin.as_mut().unwrap().write_all(bytes).unwrap();
            child.wait_with_output().unwrap()
        }
        None => command.output().unwrap(),
    }
}

fn git_ok(dir: &Path, args: &[&str]) -> Vec<u8> {
    let output = git(dir, args, None);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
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

fn adopt(dir: &Path) {
    LocalRepository::discover(dir)
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();
}

fn repo(dir: &Path) -> LocalRepository {
    LocalRepository::discover(dir).unwrap()
}

fn editor_env() -> EditorEnv {
    EditorEnv {
        git_editor: Some(OsString::from("true")),
        visual: None,
        editor: None,
        term: Some(OsString::from("xterm")),
    }
}

fn navigation_file(dir: &Path) {
    let mut base = String::new();
    for line in 1..=40 {
        base.push_str(&line.to_string());
        base.push('\n');
    }
    fs::write(dir.join("f.txt"), base).unwrap();
    git_ok(dir, &["add", "f.txt"]);
    git_ok(dir, &["commit", "--quiet", "-m", "base"]);
    fs::write(
        dir.join("f.txt"),
        "1\n2\nTHREE\n4\n5\n6\n7\n8\n9\nTEN\n11\n12\n13\n14\n15\n16\n17\n18\n19\nTWENTY\n21\n22\n23\n24\n25\n26\n27\n28\n29\nTHIRTY\n31\n32\n33\n34\n35\n36\n37\n38\n39\n40\n",
    )
    .unwrap();
}

fn run_add_patch(repo: &LocalRepository, dir: &Path, answers: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let mut input = Cursor::new(answers.to_vec());
    let mut out = Vec::new();
    let mut err = Vec::new();
    patch::add_with_hook(
        repo,
        dir,
        &[],
        &editor_env(),
        &mut input,
        &mut out,
        &mut err,
        |_| Ok(()),
    )
    .unwrap();
    (out, err)
}

fn run_restore_patch(
    repo: &LocalRepository,
    dir: &Path,
    options: &patch::PatchRestoreOptions,
    answers: &[u8],
) -> (Vec<u8>, Vec<u8>) {
    let mut input = Cursor::new(answers.to_vec());
    let mut out = Vec::new();
    let mut err = Vec::new();
    patch::restore_with_hook(
        repo,
        dir,
        options,
        &[],
        &editor_env(),
        &mut input,
        &mut out,
        &mut err,
        |_| Ok(()),
    )
    .unwrap();
    (out, err)
}

/// `restore -p --source=HEAD` is `restore -p` to Git: it prints the worktree
/// change and the "Discard ..." prompt. git2 treats any `--source` as a forward
/// apply and prints the inverted diff and "Apply ..." prompt instead.
#[test]
fn restore_patch_source_head_matches_git() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("a.txt"), b"1\n2\n3\n").unwrap();
        git_ok(dir, &["add", "a.txt"]);
        git_ok(dir, &["commit", "--quiet", "-m", "base"]);
        fs::write(dir.join("a.txt"), b"1\nTWO\n3\n").unwrap();
    }
    adopt(dir_git2.path());

    let answers = b"y\nq\n";
    let oracle = git(
        dir_git.path(),
        &["restore", "-p", "-s", "HEAD"],
        Some(answers),
    )
    .stdout;
    let options = patch::PatchRestoreOptions {
        staged: false,
        worktree: true,
        source: Some("HEAD".to_owned()),
    };
    let (ours, err) = run_restore_patch(&repo(dir_git2.path()), dir_git2.path(), &options, answers);
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(
        ours, oracle,
        "restore -p --source=HEAD printed the inverted diff/prompt"
    );
}

/// `restore --staged -p --source=HEAD` is the same unstage view as
/// `restore --staged -p`: the HEAD tree is the `a/` side.
#[test]
fn restore_patch_source_head_staged_matches_git() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("a.txt"), b"1\n2\n3\n").unwrap();
        git_ok(dir, &["add", "a.txt"]);
        git_ok(dir, &["commit", "--quiet", "-m", "base"]);
        fs::write(dir.join("a.txt"), b"1\nTWO\n3\n").unwrap();
        git_ok(dir, &["add", "a.txt"]);
    }
    adopt(dir_git2.path());

    let answers = b"y\nq\n";
    let oracle = git(
        dir_git.path(),
        &["restore", "--staged", "-p", "-s", "HEAD"],
        Some(answers),
    )
    .stdout;
    let options = patch::PatchRestoreOptions {
        staged: true,
        worktree: false,
        source: Some("HEAD".to_owned()),
    };
    let (ours, err) = run_restore_patch(&repo(dir_git2.path()), dir_git2.path(), &options, answers);
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(
        ours, oracle,
        "restore --staged -p --source=HEAD printed the wrong orientation/prompt"
    );
}

/// A stash that turns a tracked file into a gitlink is applied by Git with
/// `--index`, but git2 refuses it.
#[test]
fn stash_apply_index_file_to_gitlink_matches_git() {
    const LINK: &str = "1111111111111111111111111111111111111111";
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("a"), b"a\n").unwrap();
        fs::write(dir.join("b"), b"b\n").unwrap();
        git_ok(dir, &["add", "a", "b"]);
        git_ok(dir, &["commit", "--quiet", "-m", "base"]);
        git_ok(dir, &["rm", "--cached", "-q", "b"]);
        fs::remove_file(dir.join("b")).unwrap();
        git_ok(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{LINK},b"),
            ],
        );
        git_ok(dir, &["stash", "push", "-q"]);
    }
    adopt(dir_git2.path());
    let before_index = fs::read(dir_git2.path().join(".git/index")).unwrap();

    let oracle = git(dir_git.path(), &["stash", "apply", "--index"], None);
    assert!(
        oracle.status.success(),
        "Git failed to apply its own stash: {}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    if let Err(error) =
        stash::apply_with_hook(&repo(dir_git2.path()), None, false, true, |_| Ok(()))
    {
        panic!("git2 refused a file-to-gitlink stash apply --index that Git applies: {error}");
    }
    let index = String::from_utf8(git_ok(dir_git2.path(), &["ls-files", "--stage"])).unwrap();
    assert!(index.contains(&format!("160000 {LINK} 0\tb")), "{index}");

    undo::apply(&repo(dir_git2.path())).unwrap();
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before_index,
        "undo did not restore the pre-apply index bytes"
    );
}

/// The reverse type change: a stash that turns a gitlink into a tracked file is
/// applied by Git with `--index`; git2 must replace the index entry and leave a
/// regular file in the worktree.
#[test]
fn stash_apply_index_gitlink_to_file_matches_git() {
    const LINK: &str = "2222222222222222222222222222222222222222";
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("a"), b"a\n").unwrap();
        git_ok(dir, &["add", "a"]);
        git_ok(dir, &["commit", "--quiet", "-m", "base"]);
        git_ok(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{LINK},b"),
            ],
        );
        git_ok(dir, &["commit", "--quiet", "-m", "gitlink"]);
        fs::write(dir.join("b"), b"b\n").unwrap();
        git_ok(dir, &["add", "b"]);
        git_ok(dir, &["stash", "push", "-q"]);
    }
    adopt(dir_git2.path());
    let before_index = fs::read(dir_git2.path().join(".git/index")).unwrap();

    let oracle = git(dir_git.path(), &["stash", "apply", "--index"], None);
    assert!(
        oracle.status.success(),
        "Git failed to apply its own stash: {}",
        String::from_utf8_lossy(&oracle.stderr)
    );
    if let Err(error) =
        stash::apply_with_hook(&repo(dir_git2.path()), None, false, true, |_| Ok(()))
    {
        panic!("git2 refused a gitlink-to-file stash apply --index that Git applies: {error}");
    }
    let index = String::from_utf8(git_ok(dir_git2.path(), &["ls-files", "--stage"])).unwrap();
    assert!(index.contains(" 0\tb"), "{index}");
    assert!(index.contains("100644 "), "{index}");
    assert_eq!(
        fs::read(dir_git2.path().join("b")).unwrap(),
        b"b\n",
        "worktree file was not restored"
    );

    undo::apply(&repo(dir_git2.path())).unwrap();
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before_index,
        "undo did not restore the pre-apply index bytes"
    );
    assert!(
        !dir_git2.path().join("b").is_file(),
        "undo left the regular file that replaced the gitlink"
    );
}

/// Git refuses `stash apply --index` when the index already has an unrelated
/// staged change. git2 applies it and rewrites the index instead.
#[test]
fn stash_apply_index_refuses_dirty_index_like_git() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("a"), b"1\n2\n3\n4\n5\n").unwrap();
        fs::write(dir.join("b"), b"1\n2\n3\n4\n5\n").unwrap();
        git_ok(dir, &["add", "a", "b"]);
        git_ok(dir, &["commit", "--quiet", "-m", "base"]);
        fs::write(dir.join("a"), b"stash1\n2\n3\n4\n5\n").unwrap();
        git_ok(dir, &["add", "a"]);
        git_ok(dir, &["stash", "push", "-q"]);
        fs::write(dir.join("b"), b"1\n2\n3\n4\nlocal5\n").unwrap();
        git_ok(dir, &["add", "b"]);
    }
    adopt(dir_git2.path());
    let before_index = fs::read(dir_git2.path().join(".git/index")).unwrap();
    let before_log = fs::read(dir_git2.path().join(".git/logs/refs/stash")).unwrap();

    let oracle = git(dir_git.path(), &["stash", "apply", "--index"], None);
    assert!(
        !oracle.status.success(),
        "Git unexpectedly applied a stash over a dirty index"
    );
    let result = stash::apply_with_hook(&repo(dir_git2.path()), None, false, true, |_| Ok(()));
    assert!(
        result.is_err(),
        "git2 applied the stash over a dirty index although Git refuses"
    );
    assert_eq!(
        fs::read(dir_git2.path().join(".git/index")).unwrap(),
        before_index,
        "a refused apply changed the index"
    );
    assert_eq!(
        fs::read(dir_git2.path().join(".git/logs/refs/stash")).unwrap(),
        before_log,
        "a refused apply changed the stash reflog"
    );
}

/// `p`/`P` on a deleted file must redraw the whole deletion hunk, including the
/// `deleted file mode`/`index`/`---`/`+++` lines that Git prints.
#[test]
fn add_patch_print_deleted_file_matches_git() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        fs::write(dir.join("del.txt"), b"d1\nd2\n").unwrap();
        fs::write(dir.join("keep.txt"), b"k\n").unwrap();
        git_ok(dir, &["add", "del.txt", "keep.txt"]);
        git_ok(dir, &["commit", "--quiet", "-m", "base"]);
        fs::remove_file(dir.join("del.txt")).unwrap();
    }
    adopt(dir_git2.path());

    let answers = b"p\nq\n";
    let oracle = git(dir_git.path(), &["add", "-p"], Some(answers)).stdout;
    let (ours, err) = run_add_patch(&repo(dir_git2.path()), dir_git2.path(), answers);
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(
        ours, oracle,
        "`p` on a deleted file did not print Git's deletion header"
    );
}

/// Git compiles `/` patterns as POSIX extended regexes. The Rust regex engine
/// treats `\d` as a digit class, so git2 finds a hunk Git does not.
#[test]
fn add_patch_search_posix_regex_matches_git() {
    let (dir_git, dir_git2) = init_pair();
    for dir in [dir_git.path(), dir_git2.path()] {
        navigation_file(dir);
    }
    adopt(dir_git2.path());

    let answers = b"J\nJ\n/\\d\nq\n";
    let oracle = git(dir_git.path(), &["add", "-p"], Some(answers)).stdout;
    let (ours, err) = run_add_patch(&repo(dir_git2.path()), dir_git2.path(), answers);
    assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
    assert_eq!(
        ours, oracle,
        "`/\\d` selected a hunk with the Rust regex engine that POSIX rejects"
    );
}

/// Git's `g` parses with `strtoul`; negative and overflowing numbers are out of
/// range and report "Sorry, only N hunks available." git2 calls them invalid.
#[test]
fn add_patch_goto_out_of_range_matches_git() {
    for argument in ["-1", "-0", "999999999999999999999999"] {
        let (dir_git, dir_git2) = init_pair();
        for dir in [dir_git.path(), dir_git2.path()] {
            navigation_file(dir);
        }
        adopt(dir_git2.path());

        let answers = format!("g\n{argument}\nq\n").into_bytes();
        let oracle = git(dir_git.path(), &["add", "-p"], Some(&answers)).stdout;
        let (ours, err) = run_add_patch(&repo(dir_git2.path()), dir_git2.path(), &answers);
        assert!(err.is_empty(), "{}", String::from_utf8_lossy(&err));
        assert_eq!(
            ours, oracle,
            "`g {argument}` did not match Git's out-of-range handling"
        );
    }
}

/// Diagnostic for the reported known failure: undo must restore the exact raw
/// pre-apply index bytes, not a semantically equal index. This currently
/// passes; the reviewed test expectation is correct.
#[test]
fn known_stash_apply_index_undo_restores_exact_index_bytes() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("repo");
    fs::create_dir_all(&dir).unwrap();
    git_ok(&dir, &["init", "--quiet", "-b", "main"]);
    git_ok(&dir, &["config", "user.name", "git2 test"]);
    git_ok(&dir, &["config", "user.email", "git2@example.invalid"]);
    fs::write(dir.join("a.txt"), b"base\n").unwrap();
    git_ok(&dir, &["add", "a.txt"]);
    git_ok(&dir, &["commit", "--quiet", "-m", "base"]);
    adopt(&dir);
    fs::write(dir.join("a.txt"), b"staged\n").unwrap();
    git_ok(&dir, &["add", "a.txt"]);
    fs::write(dir.join("a.txt"), b"worktree\n").unwrap();
    stash::push(&repo(&dir), &StashOptions::default())
        .unwrap()
        .unwrap();
    let before = fs::read(dir.join(".git/index")).unwrap();
    stash::apply_with_hook(&repo(&dir), None, false, true, |_| Ok(())).unwrap();
    undo::apply(&repo(&dir)).unwrap();
    assert_eq!(
        fs::read(dir.join(".git/index")).unwrap(),
        before,
        "undo did not restore the exact raw pre-apply index bytes"
    );
}
