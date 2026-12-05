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

fn compare(directory: &Path, arguments: &[&str]) {
    let expected = git(directory, arguments);
    assert!(
        expected.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&expected.stderr)
    );
    let actual = git2(directory, arguments);
    assert!(
        actual.status.success(),
        "git2 {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        actual.stdout,
        expected.stdout,
        "git2 {arguments:?} differed:\n{}",
        String::from_utf8_lossy(&actual.stdout)
    );
}

struct Fixture {
    dir: tempfile::TempDir,
    now: i64,
}

impl Fixture {
    fn new(extra_init: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut init = vec!["init", "--quiet", "-b", "main"];
        init.extend_from_slice(extra_init);
        let output = git(dir.path(), &init);
        assert!(
            output.status.success(),
            "git init {extra_init:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        git_ok(dir.path(), &["config", "user.name", "A U Thor"]);
        git_ok(
            dir.path(),
            &["config", "user.email", "author@example.invalid"],
        );
        Self {
            dir,
            now: 1_700_000_000,
        }
    }

    fn date(&self) -> String {
        format!("{} +0000", self.now)
    }

    fn commit(&mut self, message: &str) -> String {
        self.now += 10;
        let date = self.date();
        for arguments in [&["add", "-A"][..], &["commit", "--quiet", "-m", message]] {
            let output = Command::new("git")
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
                .env("GIT_COMMITTER_DATE", &date)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {arguments:?} failed:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8(git_ok(self.dir.path(), &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_owned()
    }

    fn write(&self, path: &[u8], contents: &[u8]) {
        let target = self.dir.path().join(OsStr::from_bytes(path));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(target, contents).unwrap();
    }

    fn update_ref(&mut self, arguments: &[&str]) {
        self.now += 10;
        let date = self.date();
        let output = Command::new("git")
            .args(["update-ref"])
            .args(arguments)
            .current_dir(self.dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("GIT_COMMITTER_NAME", "C O Mitter")
            .env("GIT_COMMITTER_EMAIL", "committer@example.invalid")
            .env("GIT_COMMITTER_DATE", &date)
            .output()
            .expect("run git update-ref");
        assert!(
            output.status.success(),
            "git update-ref {arguments:?} failed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Deterministic history with reflog entries written through `update-ref` so every backend sees
/// identical timestamps and messages.
fn build_fixture(extra_init: &[&str]) -> Fixture {
    let mut fixture = Fixture::new(extra_init);
    fixture.write(b"base.txt", b"base\n");
    let first = fixture.commit("base");
    fixture.write(b"dir/one.txt", b"one\n");
    let second = fixture.commit("add dir/one");
    fixture.write(b"dir/two.txt", b"two\n");
    let third = fixture.commit("add dir/two");

    fixture.update_ref(&["-m", "create side", "refs/heads/side", &second]);
    fixture.update_ref(&["-m", "move main", "HEAD", &third]);
    fixture.update_ref(&["-m", "move main again", "HEAD", &second]);
    fixture.update_ref(&["-m", "restore main", "HEAD", &third]);
    fixture.update_ref(&["-m", "rewind side", "refs/heads/side", &first]);
    fixture
}

#[test]
fn reflog_walk_matches_git_for_files_and_reftable() {
    for extra_init in [
        Vec::<&str>::new(),
        vec!["--ref-format=reftable"],
        vec!["--object-format=sha256"],
        vec!["--ref-format=reftable", "--object-format=sha256"],
    ] {
        let fixture = build_fixture(&extra_init);
        let dir = fixture.dir.path();
        let cases: &[&[&str]] = &[
            &["log", "-g"],
            &["log", "--walk-reflogs"],
            &["log", "-g", "--oneline"],
            &["log", "-g", "HEAD", "--oneline"],
            &["log", "-g", "main", "--oneline"],
            &["log", "-g", "side", "--oneline"],
            &["log", "-g", "refs/heads/side", "--oneline"],
            &["log", "-g", "main@{1}", "--oneline"],
            &["log", "-g", "main@{2}", "--format=%gd|%gD|%gs"],
            &["log", "-g", "HEAD@{1}", "--oneline"],
            &["log", "-g", "main@{2023-11-14T22:14:00Z}", "--oneline"],
            &[
                "log",
                "-g",
                "main@{2023-11-14T22:14:00Z}",
                "--date=iso",
                "--format=%gd|%gs",
            ],
            &["log", "-g", "--branches", "--oneline"],
            &["log", "-g", "--all", "--oneline"],
            &["log", "-g", "-n", "2", "--oneline"],
            &["log", "-g", "--skip", "1", "--oneline"],
            &["log", "-g", "--grep-reflog=move", "--oneline"],
            &["log", "-g", "--grep=add", "--oneline"],
            &["log", "-g", "-i", "--grep-reflog=MOVE", "--oneline"],
            &["log", "-g", "--date=iso", "--format=%gd|%gD|%gs"],
            &["log", "-g", "--date=raw", "--format=%gd"],
            &["log", "-g", "--format=%H|%gd|%gD|%gs|%gn|%ge"],
            &["log", "-g", "--name-status", "-n", "2"],
            &["log", "-g", "--name-only", "-n", "2"],
            &["log", "-g", "--stat", "-n", "2"],
            &["log", "-g", "-p", "-n", "1"],
            &["log", "-g", "HEAD", "--", "dir/one.txt"],
        ];
        for arguments in cases {
            compare(dir, arguments);
        }
    }
}

#[test]
fn unknown_reflog_timestamp_placeholder_stays_literal() {
    let fixture = build_fixture(&[]);
    compare(
        fixture.dir.path(),
        &["log", "-g", "-n", "1", "--format=%gt"],
    );
    let actual = git2_os(
        fixture.dir.path(),
        &[
            OsString::from("log"),
            OsString::from("-g"),
            OsString::from("-n"),
            OsString::from("1"),
            OsString::from("--format=%gt"),
        ],
    );
    assert!(actual.status.success());
    assert_eq!(actual.stdout, b"%gt\n");
}

#[test]
fn reflog_refusals_match_git_before_reading() {
    let fixture = build_fixture(&[]);
    for (arguments, message) in [
        (
            vec!["log", "-g", "--graph"],
            "cannot combine --walk-reflogs with history-limiting options",
        ),
        (
            vec!["log", "-g", "--topo-order"],
            "cannot combine --walk-reflogs with history-limiting options",
        ),
        (
            vec!["log", "-g", "--reverse"],
            "options '--reverse' and '--walk-reflogs' cannot be used together",
        ),
        (
            vec!["log", "-g", "main..side"],
            "cannot walk reflogs for main",
        ),
        (vec!["log", "-g", "^main"], "cannot walk reflogs for main"),
        (
            vec!["log", "--grep-reflog=commit"],
            "the option '--grep-reflog' requires '--walk-reflogs'",
        ),
    ] {
        let git_output = git(fixture.dir.path(), &arguments);
        assert!(!git_output.status.success(), "git accepted {arguments:?}");
        let actual = git2(fixture.dir.path(), &arguments);
        assert!(!actual.status.success(), "git2 accepted {arguments:?}");
        assert!(
            String::from_utf8_lossy(&actual.stderr).contains(message),
            "git2 {arguments:?} stderr was:\n{}",
            String::from_utf8_lossy(&actual.stderr)
        );
    }
}

fn build_history_with_renames() -> Fixture {
    let mut fixture = Fixture::new(&[]);
    fixture.write(b"nested/deep/keep.txt", b"keep\n");
    fixture.write(b"nested/deep/delete.txt", b"delete\n");
    fixture.write(b"nested/old name.txt", b"rename me\n");
    fixture.write(b"script.sh", b"echo hi\n");
    fixture.write(b"-leading", b"dash\n");
    fixture.write(b"tab\tname", b"tab\n");
    fixture.commit("base");

    fs::rename(
        fixture.dir.path().join("nested/old name.txt"),
        fixture.dir.path().join("nested/new name.txt"),
    )
    .unwrap();
    fs::write(
        fixture.dir.path().join("nested/deep/keep.txt"),
        b"keep changed\n",
    )
    .unwrap();
    fs::remove_file(fixture.dir.path().join("nested/deep/delete.txt")).unwrap();
    fixture.commit("rename, modify, delete");

    let script = fixture.dir.path().join("script.sh");
    let mut permissions = fs::metadata(&script).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    fs::set_permissions(&script, permissions).unwrap();
    fixture.write(b"nested/new file.txt", b"new\n");
    fixture.commit("mode change and nested add");
    fixture
}

#[test]
fn name_status_history_regression_matches_git() {
    let fixture = build_history_with_renames();
    let dir = fixture.dir.path();
    for arguments in [
        &["log", "--name-status"][..],
        &["log", "--name-only"],
        &["log", "--name-status", "--no-renames"],
        &["log", "--name-status", "-M90"],
        &["log", "--stat"],
        &["log", "--name-status", "--", "nested/"],
        &["log", "--name-only", "-n", "2"],
    ] {
        compare(dir, arguments);
    }
}

#[test]
fn name_status_handles_byte_unsafe_and_leading_dash_paths() {
    let fixture = build_history_with_renames();
    let dir = fixture.dir.path();
    for path in [
        OsString::from_vec(b"tab\tname".to_vec()),
        OsString::from_vec(b"-leading".to_vec()),
    ] {
        let arguments = vec![
            OsString::from("log"),
            OsString::from("--name-status"),
            OsString::from("--"),
            path,
        ];
        let expected = git_os(dir, &arguments);
        assert!(expected.status.success());
        let actual = git2_os(dir, &arguments);
        assert!(actual.status.success());
        assert_eq!(actual.stdout, expected.stdout);
    }
}

fn git_os(directory: &Path, arguments: &[OsString]) -> Output {
    command(Path::new("git"), directory, arguments)
}
