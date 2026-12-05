//! Regression tests for inspecting a stopped merge through `diff` and `status`.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn git2(directory: &Path, arguments: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Review")
        .env("GIT_AUTHOR_EMAIL", "review@example.invalid")
        .env("GIT_COMMITTER_NAME", "Review")
        .env("GIT_COMMITTER_EMAIL", "review@example.invalid");
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
    cmd.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Review")
        .env("GIT_AUTHOR_EMAIL", "review@example.invalid")
        .env("GIT_COMMITTER_NAME", "Review")
        .env("GIT_COMMITTER_EMAIL", "review@example.invalid")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Review"]);
    git(&work, &["config", "user.email", "review@example.invalid"]);
    work
}

fn commit_files(work: &Path, files: &[(&str, &[u8])], message: &str) {
    for (name, content) in files {
        let path = work.join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }
    git(work, &["add", "-A"]);
    git(work, &["commit", "--quiet", "-m", message]);
}

fn hash_blob(work: &Path, content: &[u8]) -> String {
    let mut child = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(content).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn update_index_info(work: &Path, lines: &[String]) {
    let mut child = Command::new("git")
        .args(["update-index", "--index-info"])
        .current_dir(work)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = lines.join("\n");
    input.push('\n');
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
}

fn add_three_stages(work: &Path, mode: u32, path: &str, base: &str, ours: &str, theirs: &str) {
    update_index_info(
        work,
        &[
            format!("{mode:06o} {base} 1\t{path}"),
            format!("{mode:06o} {ours} 2\t{path}"),
            format!("{mode:06o} {theirs} 3\t{path}"),
        ],
    );
}

fn assert_success(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_parity(work: &Path, arguments: &[&str]) {
    let ours = git2(work, arguments, &[]);
    let theirs = git(work, arguments);
    assert_success(&ours, &format!("git2 {arguments:?}"));
    assert_eq!(
        ours.stdout,
        theirs.stdout,
        "git2 {arguments:?} output differs from Git:\ngit2:\n{}\ngit:\n{}",
        String::from_utf8_lossy(&ours.stdout),
        String::from_utf8_lossy(&theirs.stdout)
    );
}

/// A submodule conflict (gitlink stages 1/2/3) makes `diff` fail instead of rendering the
/// combined `Subproject commit` patch Git prints.
#[test]
fn submodule_conflict_diff_succeeds_like_git() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "gitlink");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    // Gitlink object IDs are opaque; they do not have to exist in this object store.
    add_three_stages(
        &work,
        0o160_000,
        "sub",
        "3333333333333333333333333333333333333333",
        "1111111111111111111111111111111111111111",
        "2222222222222222222222222222222222222222",
    );
    fs::create_dir(work.join("sub")).unwrap();
    fs::write(work.join("sub/file.txt"), b"x\n").unwrap();

    assert_parity(&work, &["diff", "--no-color"]);
}

/// A conflicted *regular* path whose worktree entry is a directory (a file/directory conflict)
/// also makes `diff` fail instead of rendering Git's `deleted file mode` combined patch.
#[test]
fn directory_worktree_conflict_diff_succeeds_like_git() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "dirworktree");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    let base = hash_blob(&work, b"base\n");
    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    add_three_stages(&work, 0o100_644, "x", &base, &ours, &theirs);
    fs::create_dir(work.join("x")).unwrap();
    fs::write(work.join("x/inner"), b"inner\n").unwrap();

    assert_parity(&work, &["diff", "--no-color"]);
}

/// Binary conflicts must use Git's `Binary files differ` notice instead of emitting a text
/// `---`/`+++` patch over the binary payload.
#[test]
fn binary_conflict_diff_matches_git() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "binary");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    let base = hash_blob(&work, b"x\0base\n");
    let ours = hash_blob(&work, b"a\0ours\n");
    let theirs = hash_blob(&work, b"b\0theirs\n");
    add_three_stages(&work, 0o100_644, "bin", &base, &ours, &theirs);
    fs::write(work.join("bin"), b"a\0worktree\n").unwrap();

    assert_parity(&work, &["diff", "--no-color"]);
}

/// Git emits all combined (`diff --cc`) conflict entries first, then interleaves the plain
/// `* Unmerged path` lines with ordinary patches in path order.
#[test]
fn mixed_conflict_diff_preserves_git_patch_order() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "ordering");
    commit_files(
        &work,
        &[
            ("00_orig.txt", b"a0\n"),
            ("middle_orig.txt", b"b0\n"),
            ("zz_orig.txt", b"z0\n"),
        ],
        "base",
    );
    fs::write(work.join("00_orig.txt"), b"a1\n").unwrap();
    fs::write(work.join("middle_orig.txt"), b"b1\n").unwrap();
    fs::write(work.join("zz_orig.txt"), b"z1\n").unwrap();

    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    update_index_info(
        &work,
        &[
            format!("100644 {ours} 2\taa.txt"),
            format!("100644 {theirs} 3\taa.txt"),
            format!("100644 {ours} 2\tau.txt"),
        ],
    );
    fs::write(
        work.join("aa.txt"),
        b"<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n",
    )
    .unwrap();
    fs::write(work.join("au.txt"), b"ours\n").unwrap();

    assert_parity(&work, &["diff", "--no-color"]);
}

/// `--color=always` colors combined conflict patches in Git, but the new combined renderer
/// emits them as plain text.
#[test]
fn conflict_diff_color_matches_git() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "color");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    let base = hash_blob(&work, b"base\n");
    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    add_three_stages(&work, 0o100_644, "f.txt", &base, &ours, &theirs);
    fs::write(
        work.join("f.txt"),
        b"<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n",
    )
    .unwrap();

    let ours = git2(&work, &["diff", "--color=always"], &[]);
    let theirs = git(&work, &["diff", "--color=always"]);
    assert_success(&ours, "git2 diff --color=always");
    assert!(
        ours.stdout.contains(&0x1b),
        "git2 combined conflict diff has no ANSI color: {}",
        String::from_utf8_lossy(&ours.stdout)
    );
    assert_eq!(ours.stdout, theirs.stdout, "colored diff differs from Git");
}

/// Git C-quotes the entire `a/<path>` label; the combined renderer puts the prefix outside the
/// quotes (`a/"<path>"`), which is not a valid Git path label.
#[test]
fn combined_conflict_header_quotes_whole_path() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "headerquote");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    let base = hash_blob(&work, b"base\n");
    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    let name = "ünïcode.txt";
    add_three_stages(&work, 0o100_644, name, &base, &ours, &theirs);
    fs::write(
        work.join(name),
        b"<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n",
    )
    .unwrap();

    assert_parity(&work, &["diff", "--no-color"]);
}

/// `* Unmerged path` lines are raw bytes in Git; the new code C-quotes them.
#[test]
fn unmerged_path_line_keeps_raw_bytes() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "rawpath");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    let ours = hash_blob(&work, b"ours\n");
    let name = "ünïcode.txt";
    update_index_info(&work, &[format!("100644 {ours} 2\t{name}")]);
    fs::write(work.join(name), b"ours\n").unwrap();

    let ours_out = git2(&work, &["diff", "--staged", "--no-color"], &[]);
    let theirs_out = Command::new("git")
        .args(["diff", "--staged", "--no-color"])
        .current_dir(&work)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert_success(&ours_out, "git2 diff --staged");
    assert_eq!(
        ours_out.stdout, theirs_out.stdout,
        "* Unmerged path must preserve raw path bytes"
    );
}

/// Git accepts `diff --cc`; `git2 diff` rejects the flag outright.
#[test]
fn diff_accepts_cc_like_git() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "cc");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    let base = hash_blob(&work, b"base\n");
    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    add_three_stages(&work, 0o100_644, "f.txt", &base, &ours, &theirs);
    fs::write(
        work.join("f.txt"),
        b"<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n",
    )
    .unwrap();

    assert_parity(&work, &["diff", "--cc", "--no-color"]);
}

/// A conflicted file replaced by a directory must stay opaque; Git does not list its children as
/// untracked files.
#[test]
fn status_ignores_untracked_below_conflicted_path() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "statusdir");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    let base = hash_blob(&work, b"base\n");
    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    add_three_stages(&work, 0o100_644, "x", &base, &ours, &theirs);
    fs::create_dir(work.join("x")).unwrap();
    fs::write(work.join("x/inner"), b"inner\n").unwrap();

    assert_parity(&work, &["status", "--porcelain"]);
}

/// A stage-0 entry beside unmerged stages is a malformed but legal index. Git still reports the
/// worktree column from the stage-0 entry, so the result is `UM`/`UU`/`UD` instead of `DU`/`UU`.
#[test]
fn stage_zero_beside_unmerged_stages_status_matches_git() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "stagezero");
    commit_files(&work, &[("f", b"base\n"), ("keep.txt", b"keep\n")], "base");

    let base = hash_blob(&work, b"base\n");
    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    update_index_info(
        &work,
        &[
            format!("100644 {base} 0\tf"),
            format!("100644 {ours} 2\tf"),
            format!("100644 {theirs} 3\tf"),
        ],
    );
    for worktree in [Some(&b"worktree\n"[..]), Some(&b"base\n"[..]), None] {
        match worktree {
            Some(bytes) => fs::write(work.join("f"), bytes).unwrap(),
            None => {
                fs::remove_file(work.join("f")).unwrap();
            }
        }
        assert_parity(&work, &["status", "--porcelain"]);
    }
}

/// Diff on a stage-0-plus-unmerged index keeps the ordinary stage-0 entries alongside the
/// combined conflict view, like Git.
#[test]
fn stage_zero_beside_unmerged_stages_diff_matches_git() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "stagezerodiff");
    commit_files(&work, &[("f", b"base\n"), ("keep.txt", b"keep\n")], "base");

    let base = hash_blob(&work, b"base\n");
    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    update_index_info(
        &work,
        &[
            format!("100644 {base} 0\tf"),
            format!("100644 {ours} 2\tf"),
            format!("100644 {theirs} 3\tf"),
        ],
    );
    fs::write(work.join("f"), b"worktree\n").unwrap();

    for arguments in [
        vec!["diff", "--no-color"],
        vec!["diff", "--staged", "--no-color"],
        vec!["diff", "--name-only"],
        vec!["diff", "--name-status"],
        vec!["diff", "--numstat"],
        vec!["diff", "--stat"],
        vec!["diff", "--raw"],
    ] {
        assert_parity(&work, &arguments);
    }
}

/// `core.quotePath=false` keeps non-ASCII path bytes raw in an ordinary diff.
#[test]
fn normal_diff_honors_quote_path_false() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "quotepath");
    let name = "ünïcode.txt";
    commit_files(&work, &[(name, b"base\n")], "base");
    fs::write(work.join(name), b"changed\n").unwrap();

    assert_parity(&work, &["-c", "core.quotePath=false", "diff", "--no-color"]);
    assert_parity(
        &work,
        &["-c", "core.quotePath=false", "diff", "--stat", "--no-color"],
    );
}

/// `core.quotePath=false` also applies to combined conflict patches.
#[test]
fn conflict_diff_honors_quote_path_false() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "conflictquotepath");
    commit_files(&work, &[("base.txt", b"base\n")], "base");

    let base = hash_blob(&work, b"base\n");
    let ours = hash_blob(&work, b"ours\n");
    let theirs = hash_blob(&work, b"theirs\n");
    let name = "ünïcode.txt";
    add_three_stages(&work, 0o100_644, name, &base, &ours, &theirs);
    fs::write(
        work.join(name),
        b"<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n",
    )
    .unwrap();

    assert_parity(&work, &["-c", "core.quotePath=false", "diff", "--no-color"]);
}

/// A native journal in `Prepared` is refused by `status`/`log` but `diff` and `show` still run.
#[cfg(debug_assertions)]
#[test]
fn native_pending_journal_blocks_read_only_inspection() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "nativepending");
    commit_files(&work, &[("f.txt", b"base\n")], "base");
    git(&work, &["config", "user.name", "Review"]);
    assert_success(&git2(&work, &["adopt"], &[]), "git2 adopt");
    fs::write(work.join("f.txt"), b"changed\n").unwrap();

    let aborted = git2(
        &work,
        &["add", "f.txt"],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(
        !aborted.status.success(),
        "failpoint did not abort git2 add"
    );

    let status = git2(&work, &["status", "--porcelain"], &[]);
    assert_eq!(
        status.status.code(),
        Some(3),
        "status should refuse a native pending transaction"
    );
    let diff = git2(&work, &["diff", "--no-color"], &[]);
    assert_eq!(
        diff.status.code(),
        Some(3),
        "diff should refuse a native pending transaction like status/log/branch/tag"
    );
}
