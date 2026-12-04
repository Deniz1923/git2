use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::Path;
use std::process::{Command, Output};

fn command(binary: &Path, directory: &Path, arguments: &[OsString]) -> Output {
    let mut command = Command::new(binary);
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid");
    command.output().expect("spawn process")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    command(Path::new("git"), directory, &arguments)
}

fn git_ok(directory: &Path, arguments: &[&str]) -> Output {
    let output = git(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    let arguments: Vec<OsString> = arguments.iter().map(OsString::from).collect();
    command(Path::new(env!("CARGO_BIN_EXE_git2")), directory, &arguments)
}

fn git2_os(directory: &Path, arguments: &[OsString]) -> Output {
    command(Path::new(env!("CARGO_BIN_EXE_git2")), directory, arguments)
}

struct Fixture {
    dir: tempfile::TempDir,
    now: i64,
}

impl Fixture {
    fn date(&self) -> String {
        format!("{} +0000", self.now)
    }

    fn git(&self, arguments: &[&str]) -> Output {
        let date = self.date();
        let mut command = Command::new("git");
        command
            .args(arguments)
            .current_dir(self.dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "A U Thor")
            .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
            .env("GIT_COMMITTER_NAME", "C O Mitter")
            .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date);
        let output = command.output().expect("run git");
        assert!(
            output.status.success(),
            "git {arguments:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn commit(&mut self, message: &str) {
        self.now += 10;
        self.git(&["add", "-A"]);
        self.git(&["commit", "--quiet", "-m", message]);
    }

    fn write(&self, path: &[u8], contents: &[u8]) {
        fs::write(self.dir.path().join(OsStr::from_bytes(path)), contents).unwrap();
    }
}

fn build_fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    git_ok(dir.path(), &["init", "--quiet", "-b", "main"]);
    git_ok(dir.path(), &["config", "user.name", "A U Thor"]);
    git_ok(
        dir.path(),
        &["config", "user.email", "author@example.invalid"],
    );
    let mut fixture = Fixture {
        dir,
        now: 1_700_000_000,
    };

    fixture.write(b"base.txt", b"base\n");
    fixture.commit("base");
    fixture.git(&["checkout", "--quiet", "-b", "b1"]);
    fixture.write(b"b1.txt", b"b1\n");
    fixture.commit("b1");
    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.write(b"m1.txt", b"m1\n");
    fixture.commit("m1");
    fixture.git(&["checkout", "--quiet", "-b", "b2"]);
    fixture.write(b"b2.txt", b"b2\n");
    fixture.commit("b2");
    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.write(b"m2.txt", b"m2\n");
    fixture.commit("m2");
    fixture.git(&["checkout", "--quiet", "-b", "b3"]);
    fixture.write(b"b3.txt", b"b3\n");
    fixture.commit("b3");
    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.write(b"m3.txt", b"m3\n");
    fixture.commit("m3");

    fixture.git(&["checkout", "--quiet", "b1"]);
    fixture.now += 10;
    fixture.git(&[
        "merge",
        "--quiet",
        "--no-ff",
        "b2",
        "-m",
        "merge b2 into b1",
    ]);
    fixture.git(&["checkout", "--quiet", "b2"]);
    fixture.now += 10;
    fixture.git(&[
        "merge",
        "--quiet",
        "--no-ff",
        "b1~1",
        "-m",
        "merge b1 into b2",
    ]);
    fixture.git(&["checkout", "--quiet", "main"]);
    fixture.now += 10;
    fixture.git(&[
        "merge",
        "--quiet",
        "--no-ff",
        "b1",
        "b2",
        "b3",
        "-m",
        "octopus merge",
    ]);
    fixture.git(&["tag", "light"]);
    fixture.git(&["tag", "-a", "-m", "annotated tag", "ann"]);
    fixture.git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
    fixture.git(&["update-ref", "refs/remotes/up/zz", "HEAD~1"]);

    fixture.write(b"raw_\xff", b"bytes\n");
    fixture.now += 10;
    fixture.commit("non utf8 path");

    fixture.git(&["mv", "base.txt", "renamed.txt"]);
    fixture.now += 10;
    fixture.commit("rename base");
    fixture
}

fn compare(fixture: &Fixture, arguments: &[&str]) {
    let expected = git(fixture.dir.path(), arguments);
    assert!(
        expected.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2(fixture.dir.path(), arguments);
    assert!(
        actual.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&actual.stdout),
        String::from_utf8_lossy(&expected.stdout),
        "git2 log {arguments:?} differed"
    );
    assert_eq!(
        actual.stdout, expected.stdout,
        "git2 log {arguments:?} bytes differed"
    );
}

#[test]
fn every_supported_flag_matches_git_byte_for_byte() {
    let fixture = build_fixture();
    let cases: &[&[&str]] = &[
        &["log"],
        &["log", "--oneline"],
        &["log", "-n", "2"],
        &["log", "-2"],
        &["log", "--skip", "2", "--oneline"],
        &["log", "--all", "--oneline"],
        &["log", "--branches", "--oneline"],
        &["log", "--tags", "--oneline"],
        &["log", "--remotes", "--oneline"],
        &["log", "--graph", "--oneline", "--all"],
        &["log", "--graph"],
        &["log", "--graph", "--stat", "-n", "2"],
        &["log", "--graph", "-p", "-n", "2"],
        &["log", "--stat", "-n", "2"],
        &["log", "-p", "-n", "2"],
        &["log", "-u", "-n", "1"],
        &["log", "--name-only", "-n", "3"],
        &["log", "--name-status", "-n", "3"],
        &["log", "--name-status", "--no-renames", "-n", "3"],
        &["log", "-p", "--no-renames", "-n", "3"],
        &["log", "--name-status", "-M90", "-n", "3"],
        &["log", "--name-status", "--find-renames=50", "-n", "3"],
        &["log", "--author=Other", "--oneline"],
        &["log", "--committer=Mitter", "--oneline"],
        &["log", "--grep=b1", "--oneline"],
        &["log", "--grep=b1", "--grep=octopus", "--oneline"],
        &[
            "log",
            "--grep=b1",
            "--grep=octopus",
            "--all-match",
            "--oneline",
        ],
        &["log", "--author=other", "-i", "--oneline"],
        &["log", "--since=2023-11-14T22:14:00Z", "--oneline"],
        &["log", "--after=2023-11-14T22:14:00Z", "--oneline"],
        &["log", "--until=2023-11-14T22:13:00Z", "--oneline"],
        &["log", "--before=2023-11-14T22:13:00Z", "--oneline"],
        &["log", "--first-parent", "--oneline"],
        &["log", "--merges", "--oneline"],
        &["log", "--no-merges", "--oneline"],
        &["log", "--reverse", "-n", "4", "--oneline"],
        &["log", "--topo-order", "--oneline", "--all"],
        &["log", "--date-order", "--oneline", "--all"],
        &["log", "--decorate=short", "-n", "2"],
        &["log", "--decorate=full", "-n", "2"],
        &["log", "--decorate=no", "-n", "1"],
        &["log", "--oneline", "--decorate=short", "--all"],
        &["log", "--abbrev-commit", "-n", "1"],
        &["log", "--no-abbrev-commit", "-n", "1"],
        &["log", "--abbrev=10", "--oneline", "-n", "1"],
        &["log", "--format=oneline", "-n", "2"],
        &["log", "--format=short", "-n", "2"],
        &["log", "--format=full", "-n", "2"],
        &["log", "--format=fuller", "-n", "2"],
        &["log", "--format=raw", "-n", "2"],
        &["log", "--pretty=oneline", "-n", "2"],
        &["log", "--format=%H-%h-%T-%t-%P-%p-%s", "-n", "2"],
        &[
            "log",
            "--format=%an|%ae|%ad|%ar|%at|%ai|%aI|%cn|%ce|%cd|%cr|%ct|%ci|%cI|%b|%B|%d|%D|%n|%%",
            "-n",
            "2",
        ],
        &["log", "--format=format:%s", "-p", "-n", "2"],
        &["log", "--format=tformat:%s", "--name-only", "-n", "2"],
        &["log", "--date=iso", "-n", "1"],
        &["log", "--date=iso-strict", "-n", "1"],
        &["log", "--date=relative", "-n", "1"],
        &["log", "--date=local", "-n", "2"],
        &["log", "--format=%h%x09%an%x09%ar%d", "-n", "2"],
        &["log", "--date=short", "-n", "1"],
        &["log", "--date=raw", "-n", "1"],
        &["log", "--date=unix", "-n", "1"],
        &["log", "--", "b1.txt"],
        &["log", "--oneline", "--", "m1.txt"],
        &["log", "--oneline", "--full-history", "--", "b1.txt"],
        &["log", "--graph", "--oneline", "--", "b1.txt"],
        &["log", "main..b1", "--oneline"],
        &["log", "HEAD~3..HEAD", "--oneline"],
        &["log", "b1...b2", "--oneline"],
        &["log", "b1", "b2", "--oneline"],
    ];
    for arguments in cases {
        compare(&fixture, arguments);
    }
}

#[test]
fn byte_unsafe_paths_and_leading_dash_paths_are_handled() {
    let mut fixture = build_fixture();
    let literal = OsString::from_vec(b"raw_\xff".to_vec());
    let output = git2_os(
        fixture.dir.path(),
        &[
            OsString::from("log"),
            OsString::from("--name-only"),
            OsString::from("--"),
            literal,
        ],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output
            .stdout
            .windows(8)
            .any(|window| window == b"raw_\\377")
    );

    let dash = OsString::from("-leading");
    fs::write(fixture.dir.path().join(&dash), b"dash\n").unwrap();
    fixture.now += 10;
    let date = fixture.date();
    let mut add = Command::new("git");
    add.args(["add", "--"])
        .arg(&dash)
        .current_dir(fixture.dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date);
    assert!(add.status().unwrap().success());
    let mut commit = Command::new("git");
    commit
        .args(["commit", "--quiet", "-m", "leading dash"])
        .current_dir(fixture.dir.path())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "A U Thor")
        .env("GIT_AUTHOR_EMAIL", "author@example.invalid")
        .env("GIT_COMMITTER_NAME", "C O Mitter")
        .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
        .env("GIT_AUTHOR_DATE", &date)
        .env("GIT_COMMITTER_DATE", &date);
    assert!(commit.status().unwrap().success());

    let output = git2_os(
        fixture.dir.path(),
        &[
            OsString::from("log"),
            OsString::from("--oneline"),
            OsString::from("--name-only"),
            OsString::from("--"),
            OsString::from("-leading"),
        ],
    );
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("-leading"));
}

#[test]
fn invalid_arguments_fail_without_touching_the_repository() {
    let fixture = build_fixture();
    let before = git_ok(fixture.dir.path(), &["status", "--porcelain=v1"]).stdout;
    for arguments in [
        &["log", "no-such-revision"][..],
        &["log", "--graph", "--reverse", "--oneline"][..],
        &["log", "--grep=(", "--oneline"][..],
        &["log", "--date=bogus"][..],
        &["log", "--decorate=bogus"][..],
    ] {
        let output = git2(fixture.dir.path(), arguments);
        assert!(
            !output.status.success(),
            "git2 {arguments:?} unexpectedly succeeded"
        );
        assert!(output.stdout.is_empty(), "git2 {arguments:?} wrote stdout");
    }
    let after = git_ok(fixture.dir.path(), &["status", "--porcelain=v1"]).stdout;
    assert_eq!(before, after);
    assert!(!fixture.dir.path().join(".git/git2").exists());
}

#[test]
fn log_is_read_only_and_never_leaves_pending_state() {
    let fixture = build_fixture();
    assert!(git2(fixture.dir.path(), &["adopt"]).status.success());
    let before = fs::read(fixture.dir.path().join(".git/git2/HEAD")).unwrap();
    assert!(
        git2(
            fixture.dir.path(),
            &["log", "--graph", "--oneline", "--all", "-n", "5"]
        )
        .status
        .success()
    );
    let after = fs::read(fixture.dir.path().join(".git/git2/HEAD")).unwrap();
    assert_eq!(before, after);
    let pending = fixture.dir.path().join(".git/git2/pending");
    if pending.exists() {
        assert_eq!(fs::read_dir(pending).unwrap().count(), 0);
    }
}

fn message_repository(message: &[u8]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "--quiet", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "A U Thor"]);
    git(
        dir.path(),
        &["config", "user.email", "author@example.invalid"],
    );
    fs::write(dir.path().join("f"), b"x\n").unwrap();
    git(dir.path(), &["add", "f"]);
    let message_dir = tempfile::tempdir().unwrap();
    let message_path = message_dir.path().join("msg.txt");
    fs::write(&message_path, message).unwrap();
    git(
        dir.path(),
        &["commit", "--quiet", "-F", message_path.to_str().unwrap()],
    );
    dir
}

#[test]
fn log_pretty_short_prints_only_the_subject() {
    let dir = message_repository(b"subject\n\nbody line\n");
    let git2 = git2(dir.path(), &["log", "-1", "--pretty=short"]);
    assert!(
        git2.status.success(),
        "git2 log failed: {}",
        String::from_utf8_lossy(&git2.stderr)
    );
    assert_eq!(
        git2.stdout,
        git(dir.path(), &["log", "-1", "--pretty=short"]).stdout
    );
}

#[test]
fn log_medium_expands_tabs_and_drops_trailing_blank_lines() {
    let dir = message_repository(b"subject\n\nbefore\tafter\n\n");
    let git2 = git2(dir.path(), &["log", "-1"]);
    assert!(
        git2.status.success(),
        "git2 log failed: {}",
        String::from_utf8_lossy(&git2.stderr)
    );
    assert_eq!(git2.stdout, git(dir.path(), &["log", "-1"]).stdout);
}
