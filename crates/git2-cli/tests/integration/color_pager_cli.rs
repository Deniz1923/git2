//! Color, pager, broken-pipe, and terminal-width end-to-end coverage.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("COLUMNS")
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
        .env_remove("COLUMNS")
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
    let path = dir.path();
    git(path, &["init", "--quiet", "-b", "main"]);
    git(path, &["config", "user.name", "git2 test"]);
    git(path, &["config", "user.email", "git2@example.invalid"]);
    fs::write(path.join("file.txt"), b"one\ntwo\nthree\n").unwrap();
    git(path, &["add", "-A"]);
    git(path, &["commit", "--quiet", "-m", "base"]);
    git(path, &["tag", "v1"]);
    git(path, &["checkout", "--quiet", "-b", "feature"]);
    fs::write(path.join("file.txt"), b"one\nFEATURE\nthree\n").unwrap();
    git(path, &["commit", "--quiet", "-am", "feature work"]);
    git(path, &["checkout", "--quiet", "main"]);
    fs::write(path.join("other.txt"), b"main\n").unwrap();
    git(path, &["add", "other.txt"]);
    git(path, &["commit", "--quiet", "-m", "main work"]);
    git(
        path,
        &[
            "merge",
            "--quiet",
            "--no-ff",
            "feature",
            "-m",
            "merge feature",
        ],
    );
    git(path, &["checkout", "--quiet", "-b", "side", "HEAD~1"]);
    fs::write(path.join("side.txt"), b"side\n").unwrap();
    git(path, &["add", "side.txt"]);
    git(path, &["commit", "--quiet", "-m", "side work"]);
    git(path, &["checkout", "--quiet", "main"]);
    git(
        path,
        &["merge", "--quiet", "--no-ff", "side", "-m", "merge side"],
    );
    fs::write(path.join("file.txt"), b"one\nTWO\nthree\nfour\n").unwrap();
    fs::write(path.join("untracked.txt"), b"new\n").unwrap();
    dir
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty(), "{label} wrote stderr");
}

#[test]
fn colored_diff_matches_git_byte_for_byte() {
    let dir = setup();
    for arguments in [
        &["diff", "--color=always"][..],
        &["diff", "--stat", "--color=always"][..],
        &["diff", "--word-diff=color", "--color=always"][..],
        &["show", "--stat", "HEAD~1", "--color=always"][..],
    ] {
        let actual = git2(dir.path(), arguments);
        assert_success(&actual, &format!("git2 {arguments:?}"));
        assert_eq!(actual.stdout, git(dir.path(), arguments), "{arguments:?}");
    }
}

#[test]
fn colored_log_and_status_match_git_byte_for_byte() {
    let dir = setup();
    let graph = [
        "log",
        "--oneline",
        "--decorate",
        "--graph",
        "--all",
        "--color=always",
    ];
    let actual = git2(dir.path(), &graph);
    assert_success(&actual, "colored graph");
    assert_eq!(actual.stdout, git(dir.path(), &graph));

    let stat = ["log", "--stat", "-3", "--color=always"];
    let actual = git2(dir.path(), &stat);
    assert_success(&actual, "colored log stat");
    assert_eq!(actual.stdout, git(dir.path(), &stat));

    let actual = git2(dir.path(), &["status", "-s", "--color=always"]);
    assert_success(&actual, "colored status");
    let expected = git(dir.path(), &["-c", "color.status=always", "status", "-s"]);
    assert_eq!(actual.stdout, expected);

    let actual = git2(dir.path(), &["status", "--color=always"]);
    assert_success(&actual, "colored long status");
    let expected = git(dir.path(), &["-c", "color.status=always", "status"]);
    assert_eq!(actual.stdout, expected);
}

#[test]
fn color_never_and_auto_non_tty_emit_no_escape_bytes() {
    let dir = setup();
    for arguments in [
        &["diff", "--color=never"][..],
        &["diff", "--color=auto"][..],
        &["diff"][..],
        &["log", "--oneline", "--color=never"][..],
        &["log", "--oneline"][..],
        &["show", "--stat", "--color=never"][..],
        &["status", "--color=never"][..],
        &["status"][..],
    ] {
        let actual = git2(dir.path(), arguments);
        assert_success(&actual, &format!("git2 {arguments:?}"));
        assert!(
            !actual.stdout.contains(&0x1b),
            "unexpected ESC in {arguments:?}"
        );
    }
}

#[test]
fn structured_output_is_never_colored() {
    let dir = setup();
    for arguments in [
        &["status", "-z", "--color=always"][..],
        &["status", "--json", "--color=always"][..],
        &["diff", "--stat", "--json", "--color=always"][..],
    ] {
        let actual = git2(dir.path(), arguments);
        assert_success(&actual, &format!("git2 {arguments:?}"));
        assert!(
            !actual.stdout.contains(&0x1b),
            "structured output was colored for {arguments:?}"
        );
    }
    let nul = git2(dir.path(), &["status", "-z", "--color=always"]);
    let expected = git(dir.path(), &["status", "--porcelain=v1", "-z"]);
    assert_eq!(nul.stdout, expected, "status -z must stay byte-identical");
}

#[test]
fn stat_width_honors_columns_graph_prefix_and_explicit_width() {
    let dir = setup();
    for columns in ["50", "120"] {
        let run = |arguments: &[&str]| {
            let output = Command::new(env!("CARGO_BIN_EXE_git2"))
                .args(arguments)
                .current_dir(dir.path())
                .env("COLUMNS", columns)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("run git2");
            assert_success(&output, arguments[0]);
            output.stdout
        };
        let expected = |arguments: &[&str]| {
            Command::new("git")
                .args(arguments)
                .current_dir(dir.path())
                .env("COLUMNS", columns)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .expect("run git")
                .stdout
        };
        for arguments in [
            &["log", "--graph", "--stat", "-3"][..],
            &["log", "--stat", "-3"][..],
            &["diff", "--stat", "HEAD~2", "HEAD~1"][..],
        ] {
            assert_eq!(
                run(arguments),
                expected(arguments),
                "COLUMNS={columns} {arguments:?}"
            );
        }
        let explicit = ["diff", "--stat=40", "HEAD~2", "HEAD~1"];
        assert_eq!(run(&explicit), expected(&explicit), "explicit --stat=40");
    }
}

fn pager_run(directory: &Path, arguments: &[&str], pager: &OsStr, extra: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command.args(extra).args(arguments).current_dir(directory);
    command
        .env("GIT_PAGER", pager)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("COLUMNS");
    command.output().expect("run git2 with pager")
}

#[test]
fn paginate_pipes_through_git_pager_and_no_pager_disables_it() {
    let dir = setup();
    let file = dir.path().join("pager.out");
    let script = format!("cat > {}", file.display());
    let pager_command = OsStr::new(&script);

    let actual = pager_run(
        dir.path(),
        &["log", "--oneline", "-2"],
        pager_command,
        &["-p"],
    );
    assert_success(&actual, "paged log");
    assert!(actual.stdout.is_empty(), "paged command wrote to stdout");
    let pager_output = fs::read(&file).expect("pager output file");
    assert_eq!(pager_output.split(|byte| *byte == b'\n').count() - 1, 2);
    let plain = git2(dir.path(), &["log", "--oneline", "-2"]);
    assert_eq!(pager_output, plain.stdout);
    fs::remove_file(&file).unwrap();

    let actual = pager_run(
        dir.path(),
        &["log", "--oneline", "-2"],
        pager_command,
        &["--no-pager"],
    );
    assert_success(&actual, "no-pager log");
    assert!(!file.exists(), "--no-pager still ran the pager");
    assert_eq!(actual.stdout, plain.stdout);

    let actual = pager_run(
        dir.path(),
        &["log", "--oneline", "-2"],
        pager_command,
        &["-c", "pager.log=false", "-p"],
    );
    assert_success(&actual, "pager.log=false");
    assert!(!file.exists(), "pager.log=false still ran the pager");
    assert_eq!(actual.stdout, plain.stdout);
}

#[test]
fn pager_quitting_early_is_quiet() {
    let dir = setup();
    let actual = pager_run(
        dir.path(),
        &["log", "--oneline", "-20"],
        OsStr::new("head -1"),
        &["-p"],
    );
    assert_eq!(actual.status.code(), Some(0));
    assert!(actual.stderr.is_empty(), "early pager quit wrote stderr");
}

#[test]
fn closed_stdout_pipe_exits_quietly() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "--quiet", "-b", "main"]);
    git(path, &["config", "user.name", "git2 test"]);
    git(path, &["config", "user.email", "git2@example.invalid"]);
    let mut body = Vec::new();
    for line in 0..4000 {
        body.extend_from_slice(
            format!("line {line} with enough text to exceed a pipe buffer\n").as_bytes(),
        );
    }
    fs::write(path.join("big.txt"), &body).unwrap();
    git(path, &["add", "big.txt"]);
    git(path, &["commit", "--quiet", "-m", "big"]);
    for line in 0..4000 {
        body.extend_from_slice(
            format!("changed {line} with enough text to exceed a pipe buffer\n").as_bytes(),
        );
    }
    fs::write(path.join("big.txt"), &body).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(["diff", "--color=always"])
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git2 diff");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut reader = BufReader::new(stdout);
    let mut first = String::new();
    reader.read_line(&mut first).expect("read first line");
    drop(reader);
    let output = child.wait_with_output().expect("wait for git2 diff");
    assert_eq!(output.status.code(), Some(141), "closed pipe exit status");
    assert!(output.stderr.is_empty(), "closed pipe wrote stderr");
}

#[test]
fn interactive_patch_color_requires_a_terminal_and_never_pages() {
    let dir = setup();
    let adopt = git2(dir.path(), &["adopt"]);
    assert_success(&adopt, "adopt for add -p");
    let pager_file = dir.path().join("patch-pager.out");
    let mut child = Command::new(env!("CARGO_BIN_EXE_git2"))
        .args([
            "-p",
            "-c",
            "color.interactive=always",
            "-c",
            "color.diff=always",
            "add",
            "-p",
        ])
        .current_dir(dir.path())
        .env("GIT_PAGER", format!("cat > {}", pager_file.display()))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git2 add -p");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"y\n")
        .expect("answer prompt");
    let output = child.wait_with_output().expect("wait for add -p");
    assert_success(&output, "add -p");
    assert!(
        !output.stdout.contains(&0x1b),
        "non-TTY patch output was colored"
    );
    assert!(!pager_file.exists(), "add -p started a pager");
}

#[test]
fn oplog_color_is_local_and_never_mixed_with_json() {
    let dir = setup();
    let adopt = Command::new(env!("CARGO_BIN_EXE_git2"))
        .arg("adopt")
        .current_dir(dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("adopt");
    assert_success(&adopt, "adopt");
    let colored = git2(dir.path(), &["oplog", "--color=always"]);
    assert_success(&colored, "colored oplog");
    assert!(colored.stdout.contains(&0x1b));
    let json = git2(dir.path(), &["oplog", "--json", "--color=always"]);
    assert_success(&json, "oplog json");
    assert!(!json.stdout.contains(&0x1b));
}

#[test]
fn stdin_is_never_consumed_for_pager_selection() {
    // Regression guard: spawning the pager must not read or close stdin.
    let dir = setup();
    let mut child = Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(["-p", "log", "--oneline", "-1"])
        .current_dir(dir.path())
        .env("GIT_PAGER", "head -1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn git2 log");
    drop(child.stdin.take());
    let mut stdout = Vec::new();
    child
        .stdout
        .take()
        .expect("stdout")
        .read_to_end(&mut stdout)
        .expect("read log");
    assert!(child.wait().expect("wait").success());
    assert!(!stdout.is_empty());
}

#[test]
fn colored_hunk_headers_and_word_diff_context_match_git() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    git(path, &["init", "--quiet", "-b", "main"]);
    git(path, &["config", "user.name", "git2 test"]);
    git(path, &["config", "user.email", "git2@example.invalid"]);
    fs::write(
        path.join("a.rs"),
        b"fn alpha() {\n    one();\n}\n\nfn beta() {\n    two();\n}\n",
    )
    .unwrap();
    git(path, &["add", "a.rs"]);
    git(path, &["commit", "--quiet", "-m", "base"]);
    fs::write(
        path.join("a.rs"),
        b"fn alpha() {\n    one();\n}\n\nfn beta() {\n    three();\n}\n",
    )
    .unwrap();
    fs::write(
        path.join("words.txt"),
        b"alpha beta gamma\ndelta epsilon\nzeta eta theta\n",
    )
    .unwrap();
    git(path, &["add", "words.txt"]);
    git(path, &["commit", "--quiet", "-m", "words"]);
    fs::write(
        path.join("words.txt"),
        b"alpha BETA gamma\ndelta epsilon\nzeta eta theta\n",
    )
    .unwrap();

    for arguments in [
        &["diff", "--color=always"][..],
        &["diff", "--color=always", "--word-diff=color"][..],
    ] {
        let actual = git2(path, arguments);
        assert_success(&actual, &format!("git2 {arguments:?}"));
        assert_eq!(actual.stdout, git(path, arguments), "{arguments:?}");
    }
}
