use std::ffi::OsString;
use std::fmt::Write;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("Git must be installed for CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn base_repository() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    std::fs::write(directory.path().join("a.txt"), b"line one\n".repeat(100)).unwrap();
    git(directory.path(), &["add", "a.txt"]);
    git(
        directory.path(),
        &[
            "-c",
            "diff.renames=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );
    directory
}

fn git_oracle(directory: &Path, nul: bool, flag: Option<&str>) -> Vec<u8> {
    let mut args = vec![
        "-c",
        "status.renames=true",
        "status",
        "--porcelain=v1",
        "--untracked-files=all",
    ];
    if nul {
        args.push("-z");
    }
    if let Some(flag) = flag {
        args.push(flag);
    }
    git(directory, &args).stdout
}

#[test]
fn cli_status_m_detects_staged_rename_and_matches_git() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);

    let actual = git2(directory.path(), &["status", "-z", "-M"]);
    assert!(
        actual.status.success(),
        "git2 status -M failed:\n{}",
        String::from_utf8_lossy(&actual.stderr)
    );
    assert_eq!(
        actual.stdout,
        git_oracle(directory.path(), true, Some("-M"))
    );
    assert_eq!(actual.stdout, b"R  b.txt\0a.txt\0");
}

#[test]
fn cli_status_find_renames_accepts_all_threshold_spellings() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);

    for flag in [
        "-M",
        "-M9",
        "-M5",
        "-M1",
        "-M0",
        "-M0%",
        "-M90",
        "-M100",
        "-M100%",
        "-M.9",
        "-M90%",
        "--find-renames=90",
        "--find-renames=90%",
        "--find-renames",
        "--find-renames=100%",
    ] {
        let arg = format!("status -z {flag}");
        let actual = git2(directory.path(), &["status", "-z", flag]);
        assert!(
            actual.status.success(),
            "{arg} failed:\n{}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(
            actual.stdout,
            git_oracle(directory.path(), true, Some(flag)),
            "{arg}"
        );
    }

    let space = git2(directory.path(), &["status", "-z", "--find-renames", "90"]);
    assert!(space.status.success());
    assert_eq!(
        space.stdout,
        git_oracle(directory.path(), true, Some("--find-renames=90"))
    );
}

#[test]
fn cli_status_git_score_spellings_match_git() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    let mut original = String::new();
    for index in 0..100 {
        writeln!(original, "line {index}").unwrap();
    }
    std::fs::write(directory.path().join("a.txt"), original.as_bytes()).unwrap();
    git(directory.path(), &["add", "a.txt"]);
    git(
        directory.path(),
        &[
            "-c",
            "diff.renames=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );

    // ~30% similar: the Git score spellings must produce different outcomes.
    let changed: String = (0..30)
        .map(|index| format!("line {index}\n"))
        .chain((0..70).map(|index| format!("other {index}\n")))
        .collect();
    std::fs::write(directory.path().join("b.txt"), changed.as_bytes()).unwrap();
    std::fs::remove_file(directory.path().join("a.txt")).unwrap();
    git(directory.path(), &["add", "-A"]);

    for flag in ["-M9", "-M5", "-M100", "-M1", "-M100%", "-M.9"] {
        let actual = git2(directory.path(), &["status", "-z", flag]);
        assert!(
            actual.status.success(),
            "{flag} failed:\n{}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(
            actual.stdout,
            git_oracle(directory.path(), true, Some(flag)),
            "{flag}"
        );
    }

    let loose = git2(directory.path(), &["status", "-z", "-M100"]);
    let exact = git2(directory.path(), &["status", "-z", "-M100%"]);
    assert!(loose.stdout.starts_with(b"R  "), "{:?}", loose.stdout);
    assert!(!exact.stdout.starts_with(b"R  "), "{:?}", exact.stdout);
}

#[test]
fn cli_status_m_reports_combined_rm_state() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);
    std::fs::write(
        directory.path().join("b.txt"),
        b"line one\nextra\n".repeat(100),
    )
    .unwrap();

    let actual = git2(directory.path(), &["status", "-z", "-M"]);
    assert!(actual.status.success());
    assert_eq!(
        actual.stdout,
        git_oracle(directory.path(), true, Some("-M"))
    );
    assert_eq!(actual.stdout, b"RM b.txt\0a.txt\0");
}

#[test]
fn cli_status_renames_config_controls_detection() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);

    let default_expected = git(
        directory.path(),
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
    .stdout;
    let actual = git2(directory.path(), &["status", "-z"]);
    assert!(actual.status.success());
    assert_eq!(actual.stdout, default_expected);
    assert_eq!(actual.stdout, b"R  b.txt\0a.txt\0");

    git(directory.path(), &["config", "status.renames", "false"]);
    let expected = git(
        directory.path(),
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
    .stdout;
    let actual = git2(directory.path(), &["status", "-z"]);
    assert!(actual.status.success());
    assert_eq!(actual.stdout, expected);
    assert_eq!(actual.stdout, b"D  a.txt\0A  b.txt\0");
}

#[test]
fn cli_status_m_handles_byte_unsafe_paths() {
    let directory = base_repository();
    let name = OsString::from_vec(vec![b'n', b'e', b'w', 0xff, b' ', 0xfe, b't', b'a', b'b']);
    std::fs::rename(directory.path().join("a.txt"), directory.path().join(&name)).unwrap();
    git(directory.path(), &["add", "-A"]);
    std::fs::write(directory.path().join("untracked\nname"), b"junk\n").unwrap();

    let actual = git2(directory.path(), &["status", "-z", "-M"]);
    assert!(actual.status.success());
    assert_eq!(
        actual.stdout,
        git_oracle(directory.path(), true, Some("-M"))
    );
    assert!(actual.stdout.ends_with(b"?? untracked\nname\0"));
}

#[test]
fn cli_status_rejects_invalid_similarity_values() {
    let directory = base_repository();
    git(directory.path(), &["mv", "a.txt", "b.txt"]);

    for flag in ["-Mabc", "--find-renames=abc", "--find-renames=nope%"] {
        let output = git2(directory.path(), &["status", flag]);
        assert!(!output.status.success(), "{flag} must be refused");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("invalid rename similarity"),
            "unexpected error for {flag}: {stderr}"
        );
    }

    let separated = git2(directory.path(), &["status", "--find-renames", "abc"]);
    assert!(!separated.status.success());
    assert!(String::from_utf8_lossy(&separated.stderr).contains("invalid rename similarity"));
}

#[test]
fn cli_status_help_documents_find_renames() {
    let directory = base_repository();
    let output = git2(directory.path(), &["status", "--help"]);
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("--find-renames"), "{help}");
    assert!(help.contains("-M90"), "{help}");
}

#[test]
fn cli_status_pathspec_filters_and_splits_renames_like_git() {
    let directory = tempfile::TempDir::new_in(directory_parent()).unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    std::fs::create_dir_all(directory.path().join("src/nested")).unwrap();
    std::fs::create_dir_all(directory.path().join("sub")).unwrap();
    for (path, bytes) in [
        ("a.txt", b"line one\n".repeat(100)),
        ("README.md", b"readme\n".to_vec()),
        ("src/lib.rs", b"lib\n".to_vec()),
        ("src/nested/deep.rs", b"deep\n".to_vec()),
        ("sub/root.rs", b"root\n".to_vec()),
    ] {
        std::fs::write(directory.path().join(path), bytes).unwrap();
    }
    git(directory.path(), &["add", "."]);
    git(
        directory.path(),
        &[
            "-c",
            "diff.renames=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );
    git(directory.path(), &["mv", "a.txt", "b.txt"]);
    std::fs::write(directory.path().join("b.txt"), b"line two\n".repeat(100)).unwrap();
    std::fs::write(directory.path().join("src/lib.rs"), b"changed\n").unwrap();
    std::fs::write(directory.path().join("README.md"), b"changed\n").unwrap();
    std::fs::write(directory.path().join("untracked.rs"), b"new\n").unwrap();

    for (subdir, spec) in [
        ("", "*.txt"),
        ("", "a.txt"),
        ("", "b.txt"),
        ("", ":!*.md"),
        ("", ":(glob)src/**/*.rs"),
        ("", ":(literal)a*"),
        ("", ":(exclude)src"),
        ("", "*.rs"),
        ("sub", ":/README.md"),
    ] {
        let cwd = directory.path().join(subdir);
        let actual = Command::new(env!("CARGO_BIN_EXE_git2"))
            .args(["status", "-z", "-M", "--", spec])
            .current_dir(&cwd)
            .output()
            .expect("run git2");
        assert!(
            actual.status.success(),
            "git2 status {spec:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        let expected = git(
            &cwd,
            &[
                "-c",
                "status.renames=true",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=all",
                "-M",
                "--",
                spec,
            ],
        )
        .stdout;
        assert_eq!(actual.stdout, expected, "cwd={subdir:?} spec={spec:?}");
    }
}

#[test]
fn cli_status_json_pathspec_limits_entries() {
    let directory = tempfile::TempDir::new_in(directory_parent()).unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    std::fs::write(directory.path().join("keep.txt"), b"base\n").unwrap();
    std::fs::write(directory.path().join("skip.md"), b"base\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(
        directory.path(),
        &[
            "-c",
            "diff.renames=false",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );
    std::fs::write(directory.path().join("keep.txt"), b"changed\n").unwrap();
    std::fs::write(directory.path().join("skip.md"), b"changed\n").unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(["status", "--json", "--", "keep.txt"])
        .current_dir(directory.path())
        .output()
        .expect("run git2");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json = String::from_utf8(output.stdout).unwrap();
    assert!(json.contains("keep.txt"), "{json}");
    assert!(!json.contains("skip.md"), "{json}");
    assert!(json.contains("\"clean\":false"), "{json}");
}

#[test]
fn cli_status_unknown_pathspec_magic_is_a_clear_error() {
    let directory = base_repository();
    let output = git2(directory.path(), &["status", "--", ":(bogus)a.txt"]);
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("bogus"), "{stderr}");
}

fn directory_parent() -> &'static std::path::Path {
    std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
}

#[test]
fn status_accepts_short_and_porcelain_flags() {
    let dir = base_repository();
    std::fs::write(dir.path().join("a.txt"), b"line one\nchanged\n").unwrap();
    std::fs::write(dir.path().join("untracked.txt"), b"new\n").unwrap();
    let expected = git(dir.path(), &["status", "--porcelain=v1"]).stdout;
    for arguments in [
        &["status", "-s"][..],
        &["status", "--short"][..],
        &["status", "--porcelain"][..],
        &["status", "--porcelain=v1"][..],
    ] {
        let actual = git2(dir.path(), arguments);
        assert!(
            actual.status.success(),
            "git2 {arguments:?} failed: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
        assert_eq!(actual.stdout, expected, "git2 {arguments:?}");
    }

    let porcelain = git2(dir.path(), &["status", "--porcelain", "--color=always"]);
    assert!(
        !porcelain.stdout.contains(&0x1b),
        "--porcelain must never be colored"
    );
    let short = git2(dir.path(), &["status", "--short", "--color=always"]);
    assert_eq!(
        short.stdout,
        git(dir.path(), &["-c", "color.status=always", "status", "-s"]).stdout
    );
}
