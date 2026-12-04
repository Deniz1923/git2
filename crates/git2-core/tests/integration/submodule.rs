//! Core coverage for delegated submodule mutations and nested-artifact cleanup.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::submodule;

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Submodule Test")
        .env("GIT_AUTHOR_EMAIL", "submodule@example.invalid")
        .env("GIT_COMMITTER_NAME", "Submodule Test")
        .env("GIT_COMMITTER_EMAIL", "submodule@example.invalid")
        .output()
        .expect("git must be installed for submodule tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed in {}:\nstdout:\n{}\nstderr:\n{}",
        directory.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo(directory: &Path) {
    git(directory, &["init", "--quiet", "-b", "main"]);
    git(directory, &["config", "user.name", "Submodule Test"]);
    git(
        directory,
        &["config", "user.email", "submodule@example.invalid"],
    );
}

fn source_repo(root: &Path) -> PathBuf {
    let source = root.join("source");
    fs::create_dir(&source).unwrap();
    init_repo(&source);
    fs::write(source.join("inside.txt"), b"first\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);
    source
}

fn super_repo(root: &Path) -> PathBuf {
    let work = root.join("super");
    fs::create_dir(&work).unwrap();
    init_repo(&work);
    // Child clones created by `git submodule` inherit this repository-local allowance.
    git(&work, &["config", "protocol.file.allow", "always"]);
    fs::write(work.join("root.txt"), b"root\n").unwrap();
    git(&work, &["add", "root.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    work
}

fn repo(workdir: &Path) -> LocalRepository {
    LocalRepository::discover(workdir).unwrap()
}

fn has_pending(work: &Path) -> bool {
    RecoveryStore::open(work.join(".git"))
        .unwrap()
        .has_pending()
        .unwrap()
}

#[test]
fn submodule_update_refuses_dirty_target_before_pending_state() {
    let root = tempfile::tempdir().unwrap();
    let source = source_repo(root.path());
    let work = super_repo(root.path());
    let source_path = source.to_string_lossy();
    git(
        &work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            source_path.as_ref(),
            "sub",
        ],
    );
    git(&work, &["commit", "--quiet", "-m", "add submodule"]);
    let repository = repo(&work);
    repository.adopt(AdoptOptions::default()).unwrap();
    fs::write(work.join("sub/inside.txt"), b"uncommitted\n").unwrap();
    let index_before = git(&work, &["ls-files", "--stage", "-z"]).stdout;

    let error = submodule::update(
        &repository,
        &[OsString::from("--init"), OsString::from("sub")],
    )
    .unwrap_err();
    assert!(error.to_string().contains("uncommitted changes"), "{error}");
    assert_eq!(
        git(&work, &["ls-files", "--stage", "-z"]).stdout,
        index_before
    );
    assert_eq!(
        fs::read(work.join("sub/inside.txt")).unwrap(),
        b"uncommitted\n"
    );
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn submodule_update_and_add_reject_ext_urls_before_pending_state() {
    let root = tempfile::tempdir().unwrap();
    let source = source_repo(root.path());
    let work = super_repo(root.path());
    let source_path = source.to_string_lossy();
    git(
        &work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            source_path.as_ref(),
            "sub",
        ],
    );
    git(&work, &["commit", "--quiet", "-m", "add submodule"]);
    let repository = repo(&work);
    repository.adopt(AdoptOptions::default()).unwrap();

    let error = submodule::add(
        &repository,
        &[OsString::from("ext::sh -c true"), OsString::from("other")],
    )
    .unwrap_err();
    assert!(error.to_string().contains("ext::"), "{error}");
    assert!(!has_pending(&work));

    let gitmodules = work.join(".gitmodules");
    let text = String::from_utf8(fs::read(&gitmodules).unwrap()).unwrap();
    let rewritten = text
        .lines()
        .map(|line| {
            if line.trim_start().starts_with("url =") {
                "url = ext::sh -c true".to_owned()
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&gitmodules, format!("{rewritten}\n")).unwrap();
    let error = submodule::update(&repository, &[OsString::from("--init")]).unwrap_err();
    assert!(error.to_string().contains("ext::"), "{error}");
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn submodule_update_refuses_a_dirty_nested_submodule() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("nested");
    fs::create_dir(&nested).unwrap();
    init_repo(&nested);
    fs::write(nested.join("inside.txt"), b"nested\n").unwrap();
    git(&nested, &["add", "inside.txt"]);
    git(&nested, &["commit", "--quiet", "-m", "nested"]);

    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    init_repo(&source);
    fs::write(source.join("inside.txt"), b"first\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);
    git(
        &source,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            nested.to_str().unwrap(),
            "nested",
        ],
    );
    git(&source, &["commit", "--quiet", "-m", "add nested"]);

    let work = super_repo(root.path());
    git(
        &work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            source.to_str().unwrap(),
            "sub",
        ],
    );
    git(&work, &["commit", "--quiet", "-m", "add submodule"]);
    let repository = repo(&work);
    repository.adopt(AdoptOptions::default()).unwrap();
    git(
        &work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--recursive",
        ],
    );
    fs::write(work.join("sub/nested/inside.txt"), b"dirty nested\n").unwrap();

    let error = submodule::update(&repository, &[OsString::from("--recursive")]).unwrap_err();
    assert!(error.to_string().contains("uncommitted changes"), "{error}");
    assert_eq!(
        fs::read(work.join("sub/nested/inside.txt")).unwrap(),
        b"dirty nested\n"
    );
    assert!(!has_pending(&work));
}
