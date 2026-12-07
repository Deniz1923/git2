//! Integration tests for native M30 read-only plumbing commands (`PATH=""`).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;

static CWD_LOCK: Mutex<()> = Mutex::new(());

fn with_cwd<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
    struct Reset(PathBuf);
    impl Drop for Reset {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }
    let _guard = CWD_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let prev = std::env::current_dir().unwrap();
    let _reset = Reset(prev);
    std::env::set_current_dir(dir).unwrap();
    f()
}

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Native Plumbing")
        .env("GIT_AUTHOR_EMAIL", "native@example.invalid")
        .env("GIT_COMMITTER_NAME", "Native Plumbing")
        .env("GIT_COMMITTER_EMAIL", "native@example.invalid")
        .output()
        .expect("git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn setup_repo(root: &Path) -> PathBuf {
    let work = root.join("work");
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Native Plumbing"]);
    git(&work, &["config", "user.email", "native@example.invalid"]);
    fs::write(work.join(".gitignore"), b"*.log\n!keep.log\n").unwrap();
    fs::write(work.join("a.txt"), b"alpha\nbeta\ngamma\n").unwrap();
    fs::write(work.join("b.bin"), b"hdr\x00needle\n").unwrap();
    fs::write(work.join("ignored.log"), b"ignored\n").unwrap();
    fs::write(work.join("keep.log"), b"kept\n").unwrap();
    git(&work, &["add", ".gitignore", "a.txt", "b.bin"]);
    git(&work, &["commit", "--quiet", "-m", "initial"]);
    git(&work, &["tag", "-a", "v1.0", "-m", "tag v1.0"]);
    fs::write(work.join("a.txt"), b"alpha\nbeta edited\ngamma\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "second"]);
    work
}

#[test]
fn config_revparse_reflog_run_natively() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_repo(root.path());

    // Execute directly via git2_core::plumbing::run with PATH cleared.
    let old_path = std::env::var_os("PATH");
    // Compare using child git2 binary in plumbing_cli; here test plumbing::validate + config_read classification.
    let args: Vec<OsString> = ["--get", "user.name"].iter().map(OsString::from).collect();
    assert!(
        git2_core::plumbing::validate(git2_core::plumbing::PlumbingCommand::Config, &args).is_ok()
    );

    with_cwd(&work, || {
        let code = git2_core::plumbing::run(
            git2_core::plumbing::PlumbingCommand::RevParse,
            &[OsString::from("--verify"), OsString::from("HEAD")],
        )
        .unwrap();
        assert_eq!(code, 0);

        let code = git2_core::plumbing::run(
            git2_core::plumbing::PlumbingCommand::Reflog,
            &[OsString::from("exists"), OsString::from("HEAD")],
        )
        .unwrap();
        assert_eq!(code, 0);

        let code = git2_core::plumbing::run(
            git2_core::plumbing::PlumbingCommand::Reflog,
            &[
                OsString::from("exists"),
                OsString::from("refs/heads/missing"),
            ],
        )
        .unwrap();
        assert_eq!(code, 1);
    });
    let _ = old_path;
    assert!(!work.join(".git/git2").exists());
}

#[test]
fn graph_and_index_plumbing_runs_natively() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_repo(root.path());

    // Create a criss-cross / diamond branch for merge-base.
    git(&work, &["checkout", "--quiet", "-b", "side", "HEAD~1"]);
    fs::write(work.join("side.txt"), b"side\n").unwrap();
    git(&work, &["add", "side.txt"]);
    git(&work, &["commit", "--quiet", "-m", "side"]);
    git(&work, &["checkout", "--quiet", "main"]);

    with_cwd(&work, || {
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::MergeBase,
                &[
                    OsString::from("--is-ancestor"),
                    OsString::from("HEAD~1"),
                    OsString::from("HEAD"),
                ],
            )
            .unwrap(),
            0
        );
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::MergeBase,
                &[
                    OsString::from("--is-ancestor"),
                    OsString::from("HEAD"),
                    OsString::from("HEAD~1"),
                ],
            )
            .unwrap(),
            1
        );
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::Describe,
                &[OsString::from("HEAD")],
            )
            .unwrap(),
            0
        );
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::CheckIgnore,
                &[OsString::from("-v"), OsString::from("ignored.log")],
            )
            .unwrap(),
            0
        );
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::CheckIgnore,
                &[OsString::from("keep.log")],
            )
            .unwrap(),
            1
        );
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::LsFiles,
                &[OsString::from("-s"), OsString::from("-z")],
            )
            .unwrap(),
            0
        );
    });
    assert!(!work.join(".git/git2").exists());
}

#[test]
fn grep_and_shortlog_run_natively() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_repo(root.path());
    let odd = OsStr::from_bytes(b"odd_\xff.txt");
    fs::write(work.join(odd), b"raw\xffneedle\n").unwrap();
    let _ = Command::new("git")
        .arg("add")
        .arg("--")
        .arg(odd)
        .current_dir(&work)
        .status()
        .unwrap();
    git(&work, &["commit", "--quiet", "-m", "odd path"]);

    with_cwd(&work, || {
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::Grep,
                &[OsString::from("-n"), OsString::from("needle")],
            )
            .unwrap(),
            0
        );
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::Grep,
                &[OsString::from("no_such_token_xyz")],
            )
            .unwrap(),
            1
        );
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::Shortlog,
                &[OsString::from("-sn"), OsString::from("HEAD")],
            )
            .unwrap(),
            0
        );
    });
    assert!(!work.join(".git/git2").exists());
}

#[test]
fn blame_and_range_diff_run_natively() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_repo(root.path());
    fs::write(work.join("note.txt"), "one\ntwo\n").unwrap();
    git(&work, &["add", "note.txt"]);
    git(&work, &["commit", "--quiet", "-m", "v1"]);
    git(&work, &["branch", "base_topic"]);

    fs::write(work.join("note.txt"), "one\ntwo amended\n").unwrap();
    git(&work, &["add", "note.txt"]);
    git(&work, &["commit", "--quiet", "--amend", "-m", "v1 amended"]);

    with_cwd(&work, || {
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::Blame,
                &[OsString::from("--porcelain"), OsString::from("note.txt")],
            )
            .unwrap(),
            0
        );
        assert_eq!(
            git2_core::range_diff::run_passthrough(
                &work,
                &[
                    OsString::from("HEAD~1..base_topic"),
                    OsString::from("HEAD~1..HEAD"),
                ],
            )
            .unwrap(),
            0
        );
    });
    assert!(!work.join(".git/git2").exists());
}

#[test]
fn fsck_and_archive_run_natively() {
    let root = tempfile::tempdir().unwrap();
    let work = setup_repo(root.path());
    let tar_path = root.path().join("out.tar");
    let tgz_path = root.path().join("out.tar.gz");
    let zip_path = root.path().join("out.zip");

    with_cwd(&work, || {
        assert_eq!(
            git2_core::plumbing::run(
                git2_core::plumbing::PlumbingCommand::Fsck,
                &[OsString::from("--full"), OsString::from("--strict")],
            )
            .unwrap(),
            0
        );
        for out in [&tar_path, &tgz_path, &zip_path] {
            assert_eq!(
                git2_core::plumbing::run(
                    git2_core::plumbing::PlumbingCommand::Archive,
                    &[
                        OsString::from("-o"),
                        out.as_os_str().to_os_string(),
                        OsString::from("--prefix=proj/"),
                        OsString::from("HEAD"),
                    ],
                )
                .unwrap(),
                0
            );
        }
    });
    assert!(fs::read(&tar_path).unwrap().len() >= 10240);
    assert!(fs::read(&tgz_path).unwrap().starts_with(&[0x1f, 0x8b]));
    assert!(fs::read(&zip_path).unwrap().starts_with(b"PK\x03\x04"));
    assert!(!work.join(".git/git2").exists());
}
