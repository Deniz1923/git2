//! End-to-end CLI coverage for delegated `git2 submodule`.
//!
//! Superproject changes are recorded in the recovery journal; nested repository contents are
//! deliberately outside views. Local file URLs need `-c protocol.file.allow=always` on the child.

use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("run git2")
}

fn git2_os(directory: &Path, arguments: &[OsString], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid");
    for (key, value) in env {
        command.env(key, value);
    }
    command.output().expect("run git2")
}

fn git(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn ok(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let output = git2(directory, arguments);
    assert!(
        output.status.success(),
        "git2 {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn stderr(directory: &Path, arguments: &[&str]) -> String {
    let output = git2(directory, arguments);
    assert!(
        !output.status.success(),
        "git2 {arguments:?} unexpectedly succeeded"
    );
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn status_z(directory: &Path) -> Vec<u8> {
    git(directory, &["status", "--porcelain=v1", "-z"])
}

fn ls_files_z(directory: &Path) -> Vec<u8> {
    git(directory, &["ls-files", "--stage", "-z"])
}

fn fsck(directory: &Path) {
    git(directory, &["fsck", "--full", "--strict"]);
}

fn init_repo(directory: &Path) {
    git(directory, &["init", "--quiet", "-b", "main"]);
    git(directory, &["config", "user.name", "Test User"]);
    git(directory, &["config", "user.email", "test@example.invalid"]);
}

fn source_repo(directory: &Path) -> PathBuf {
    let source = directory.join("source");
    fs::create_dir(&source).unwrap();
    init_repo(&source);
    fs::write(source.join("inside.txt"), b"first\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);
    source
}

fn super_with_submodule(directory: &Path, source: &Path) -> PathBuf {
    let superproject = directory.join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    let source_path = source.to_string_lossy();
    git(
        &superproject,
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
    git(&superproject, &["commit", "--quiet", "-m", "add submodule"]);
    superproject
}

fn populated_fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    let superproject = super_with_submodule(dir.path(), &source);
    (dir, superproject)
}

#[test]
fn submodule_status_and_summary_match_git_and_are_read_only() {
    let (_dir, superproject) = populated_fixture();
    ok(&superproject, &["adopt"]);
    assert_eq!(
        ok(&superproject, &["submodule", "status"]),
        git(&superproject, &["submodule", "status"])
    );
    assert_eq!(
        ok(&superproject, &["submodule", "summary"]),
        git(&superproject, &["submodule", "summary"])
    );
    let recover = ok(&superproject, &["recover", "--status"]);
    assert!(
        String::from_utf8_lossy(&recover).contains("no pending transaction"),
        "{}",
        String::from_utf8_lossy(&recover)
    );
    fsck(&superproject);
}

#[test]
fn submodule_add_is_recorded_and_undo_removes_created_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);
    let before_index = ls_files_z(&superproject);
    assert!(!superproject.join(".gitmodules").exists());

    let source_url = source.to_string_lossy();
    ok(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source_url.as_ref(),
            "lib/sub",
        ],
    );
    assert!(superproject.join(".gitmodules").is_file());
    assert!(superproject.join("lib/sub/.git").exists());
    assert!(superproject.join(".git/modules/lib/sub").is_dir());
    let added_index = ls_files_z(&superproject);
    assert!(
        added_index
            .windows(b"160000".len())
            .any(|window| window == b"160000"),
        "the gitlink must be staged: {:?}",
        String::from_utf8_lossy(&added_index)
    );
    assert_eq!(
        ok(&superproject, &["status", "-z"]),
        status_z(&superproject)
    );

    // A commit made inside the submodule after `add` lives only in `.git/modules/lib/sub`.
    let sub = superproject.join("lib/sub");
    fs::write(sub.join("nested.txt"), b"nested commit\n").unwrap();
    git(&sub, &["add", "nested.txt"]);
    git(&sub, &["commit", "--quiet", "-m", "nested commit"]);
    let nested_commit = String::from_utf8(git(&sub, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();

    let undo = git2(&superproject, &["undo"]);
    assert!(
        undo.status.success(),
        "git2 undo failed: {}",
        String::from_utf8_lossy(&undo.stderr)
    );
    let note = String::from_utf8_lossy(&undo.stderr);
    assert!(note.contains(".git/modules/lib/sub"), "{note}");
    assert!(note.contains("--force"), "{note}");
    assert_eq!(ls_files_z(&superproject), before_index);
    assert!(!superproject.join(".gitmodules").exists());
    assert!(!superproject.join("lib/sub").exists());
    assert!(superproject.join(".git/modules/lib/sub").is_dir());
    git(
        &superproject,
        &[
            "--git-dir",
            ".git/modules/lib/sub",
            "--work-tree",
            ".",
            "cat-file",
            "-e",
            &format!("{nested_commit}^{{commit}}"),
        ],
    );
    assert_eq!(status_z(&superproject), Vec::<u8>::new());

    // The kept module directory is reusable with `--force`.
    ok(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--force",
            source_url.as_ref(),
            "lib/sub",
        ],
    );
    assert!(superproject.join("lib/sub/.git").is_file());
    git(
        &superproject,
        &[
            "--git-dir",
            ".git/modules/lib/sub",
            "--work-tree",
            ".",
            "cat-file",
            "-e",
            &format!("{nested_commit}^{{commit}}"),
        ],
    );
    fsck(&superproject);
}

#[test]
fn submodule_add_with_custom_name_undo_keeps_the_named_module_directory() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);

    let source_url = source.to_string_lossy();
    ok(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--name",
            "custom",
            source_url.as_ref(),
            "lib/sub",
        ],
    );
    assert!(superproject.join(".git/modules/custom").is_dir());
    assert!(superproject.join("lib/sub/.git").exists());
    ok(&superproject, &["undo"]);
    assert!(superproject.join(".git/modules/custom").is_dir());
    assert!(!superproject.join("lib/sub").exists());
    assert_eq!(status_z(&superproject), Vec::<u8>::new());
    fsck(&superproject);
}

#[test]
fn submodule_update_init_clones_and_checks_out_the_pinned_commit() {
    let (_dir, superproject) = populated_fixture();
    let pinned = String::from_utf8(git(&superproject, &["rev-parse", "HEAD:sub"]))
        .unwrap()
        .trim()
        .to_owned();
    git(
        &superproject,
        &["submodule", "deinit", "--quiet", "--force", "sub"],
    );
    if superproject.join("sub").exists() {
        fs::remove_dir_all(superproject.join("sub")).unwrap();
    }
    if superproject.join(".git/modules/sub").exists() {
        fs::remove_dir_all(superproject.join(".git/modules/sub")).unwrap();
    }
    ok(&superproject, &["adopt"]);

    ok(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "sub",
        ],
    );
    assert!(superproject.join("sub/.git").exists());
    let checked_out = String::from_utf8(git(&superproject.join("sub"), &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();
    assert_eq!(checked_out, pinned);
    assert_eq!(
        ok(&superproject, &["status", "-z"]),
        status_z(&superproject)
    );
    fsck(&superproject);
}

#[test]
fn submodule_update_refuses_dirty_target_before_any_mutation() {
    let (_dir, superproject) = populated_fixture();
    ok(&superproject, &["adopt"]);
    let sub = superproject.join("sub");
    fs::write(sub.join("inside.txt"), b"uncommitted\n").unwrap();
    let index_before = ls_files_z(&superproject);
    let gitmodules_before = fs::read(superproject.join(".gitmodules")).unwrap();

    let error = stderr(&superproject, &["submodule", "update", "--init", "sub"]);
    assert!(error.contains("uncommitted changes"), "{error}");
    assert_eq!(ls_files_z(&superproject), index_before);
    assert_eq!(
        fs::read(superproject.join(".gitmodules")).unwrap(),
        gitmodules_before
    );
    assert_eq!(fs::read(sub.join("inside.txt")).unwrap(), b"uncommitted\n");
    let recover = ok(&superproject, &["recover", "--status"]);
    assert!(
        String::from_utf8_lossy(&recover).contains("no pending transaction"),
        "{}",
        String::from_utf8_lossy(&recover)
    );
    fsck(&superproject);
}

#[test]
fn submodule_add_rejects_ext_urls_before_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);
    let index_before = ls_files_z(&superproject);

    let marker = dir.path().join("pwned");
    let url = format!("ext::sh -c touch {}", marker.display());
    let error = stderr(&superproject, &["submodule", "add", &url, "sub"]);
    assert!(error.contains("ext::"), "{error}");
    assert!(!marker.exists(), "ext helper must never run");
    assert!(!superproject.join(".gitmodules").exists());
    assert_eq!(ls_files_z(&superproject), index_before);
    fsck(&superproject);
}

#[test]
fn submodule_update_refuses_ext_urls_in_gitmodules() {
    let (_dir, superproject) = populated_fixture();
    let gitmodules = superproject.join(".gitmodules");
    let bytes = fs::read(&gitmodules).unwrap();
    let text = String::from_utf8(bytes).unwrap();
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
    ok(&superproject, &["adopt"]);

    let error = stderr(&superproject, &["submodule", "update", "--init", "sub"]);
    assert!(error.contains("ext::"), "{error}");
    let recover = ok(&superproject, &["recover", "--status"]);
    assert!(
        String::from_utf8_lossy(&recover).contains("no pending transaction"),
        "{}",
        String::from_utf8_lossy(&recover)
    );
    fsck(&superproject);
}

#[test]
fn submodule_update_nested_clone_refuses_ext_from_config() {
    let (_dir, superproject) = populated_fixture();
    let marker = superproject.join("nested-clone-pwned");
    git(
        &superproject,
        &["submodule", "deinit", "--quiet", "--force", "sub"],
    );
    if superproject.join("sub").exists() {
        fs::remove_dir_all(superproject.join("sub")).unwrap();
    }
    if superproject.join(".git/modules/sub").exists() {
        fs::remove_dir_all(superproject.join(".git/modules/sub")).unwrap();
    }
    // `.gitmodules` stays safe; only the initialized config URL tries the ext helper. This
    // proves the wrapper's `protocol.ext.allow=never` reaches the nested clone Git spawns.
    let url = format!("ext::sh -c 'touch {}'", marker.display());
    git(
        &superproject,
        &["config", "submodule.sub.url", url.as_str()],
    );
    ok(&superproject, &["adopt"]);

    let error = stderr(&superproject, &["submodule", "update", "--init", "sub"]);
    assert!(error.contains("transport 'ext' not allowed"), "{error}");
    assert!(!marker.exists(), "nested clone must not run the ext helper");
    let recover = ok(&superproject, &["recover", "--status"]);
    assert!(
        String::from_utf8_lossy(&recover).contains("no pending transaction"),
        "{}",
        String::from_utf8_lossy(&recover)
    );
    fsck(&superproject);
}

#[test]
fn submodule_foreach_deinit_and_absorbgitdirs_are_refused() {
    let (_dir, superproject) = populated_fixture();
    ok(&superproject, &["adopt"]);
    for action in ["foreach", "deinit", "absorbgitdirs"] {
        let error = stderr(&superproject, &["submodule", action, "sub"]);
        assert!(
            error.contains(&format!("use `git submodule {action}` directly")),
            "{action}: {error}"
        );
    }
    let recover = ok(&superproject, &["recover", "--status"]);
    assert!(
        String::from_utf8_lossy(&recover).contains("no pending transaction"),
        "{}",
        String::from_utf8_lossy(&recover)
    );
    fsck(&superproject);
}

#[test]
fn submodule_add_handles_byte_unsafe_paths() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);

    let path = OsString::from_vec(b"sub dir\tname".to_vec());
    let arguments = vec![
        OsString::from("-c"),
        OsString::from("protocol.file.allow=always"),
        OsString::from("submodule"),
        OsString::from("add"),
        OsString::from(source.to_string_lossy().as_ref()),
        path.clone(),
    ];
    let output = git2_os(&superproject, &arguments, &[]);
    assert!(
        output.status.success(),
        "git2 submodule add failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let staged = ls_files_z(&superproject);
    assert!(
        staged
            .windows(path.as_encoded_bytes().len())
            .any(|window| window == path.as_encoded_bytes()),
        "byte-unsafe path must be staged: {:?}",
        String::from_utf8_lossy(&staged)
    );
    assert_eq!(
        ok(&superproject, &["status", "-z"]),
        status_z(&superproject)
    );

    let undo_arguments = [OsString::from("undo")];
    let output = git2_os(&superproject, &undo_arguments, &[]);
    assert!(
        output.status.success(),
        "git2 undo failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        ls_files_z(&superproject),
        git(&superproject, &["ls-files", "--stage", "-z"])
    );
    assert!(!superproject.join(&path).exists());
    assert_eq!(status_z(&superproject), Vec::<u8>::new());
    fsck(&superproject);
}

#[test]
fn submodule_undo_refuses_non_absorbed_nested_git_directory() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);
    let source_url = source.to_string_lossy();
    ok(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            source_url.as_ref(),
            "sub",
        ],
    );
    let sub = superproject.join("sub");
    fs::remove_file(sub.join(".git")).unwrap();
    fs::create_dir(sub.join(".git")).unwrap();

    let error = stderr(&superproject, &["undo"]);
    assert!(
        error.contains("not an absorbed file") && error.contains("nested history"),
        "{error}"
    );
    assert!(sub.join(".git").is_dir());
    assert!(sub.exists());
    assert!(superproject.join(".git/modules/sub").is_dir());
    let recover = ok(&superproject, &["recover", "--status"]);
    assert!(
        String::from_utf8_lossy(&recover).contains("no pending transaction"),
        "{}",
        String::from_utf8_lossy(&recover)
    );
    fsck(&superproject);
}

#[cfg(debug_assertions)]
#[test]
fn submodule_add_failpoint_rollback_removes_created_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);
    let before_status = status_z(&superproject);

    let source_url = source.to_string_lossy();
    let output = git2_os(
        &superproject,
        &[
            OsString::from("-c"),
            OsString::from("protocol.file.allow=always"),
            OsString::from("submodule"),
            OsString::from("add"),
            OsString::from(source_url.as_ref()),
            OsString::from("sub"),
        ],
        &[("GIT2_TEST_FAILPOINT", "abort:after_operation_write")],
    );
    assert!(!output.status.success());
    assert!(superproject.join(".gitmodules").is_file());
    assert!(superproject.join("sub").is_dir());
    let sub = superproject.join("sub");
    fs::write(sub.join("nested.txt"), b"nested commit\n").unwrap();
    git(&sub, &["add", "nested.txt"]);
    git(&sub, &["commit", "--quiet", "-m", "nested commit"]);
    let nested_commit = String::from_utf8(git(&sub, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim()
        .to_owned();

    ok(&superproject, &["recover", "--rollback"]);
    assert!(!superproject.join(".gitmodules").exists());
    assert!(!superproject.join("sub").exists());
    assert!(superproject.join(".git/modules/sub").is_dir());
    git(
        &superproject,
        &[
            "--git-dir",
            ".git/modules/sub",
            "--work-tree",
            ".",
            "cat-file",
            "-e",
            &format!("{nested_commit}^{{commit}}"),
        ],
    );
    assert_eq!(status_z(&superproject), before_status);
    fsck(&superproject);
}

#[cfg(debug_assertions)]
#[test]
fn killed_add_rollback_removes_partial_nested_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);
    let before_status = status_z(&superproject);

    let source_url = source.to_string_lossy();
    let crashed = git2_os(
        &superproject,
        &[
            OsString::from("-c"),
            OsString::from("protocol.file.allow=always"),
            OsString::from("submodule"),
            OsString::from("add"),
            OsString::from(source_url.as_ref()),
            OsString::from("sub"),
        ],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "failpoint should abort");
    assert!(
        superproject.join(".git/git2/pending/delegated").exists(),
        "pending record missing"
    );

    // The state a killed `git submodule add` can leave: module directory plus the
    // absorbed worktree, but no gitlink staged in the index yet.
    let module = superproject.join(".git/modules/sub");
    fs::create_dir_all(&module).unwrap();
    git(&module, &["init", "--quiet", "--bare"]);
    fs::create_dir(superproject.join("sub")).unwrap();
    fs::write(
        superproject.join("sub/.git"),
        b"gitdir: ../.git/modules/sub\n",
    )
    .unwrap();
    // A file beside `.git` without any commit cannot be told apart from user work.
    let file = superproject.join("sub/partial.txt");
    fs::write(&file, b"partial\n").unwrap();
    let refused = git2_os(
        &superproject,
        &[OsString::from("recover"), OsString::from("--rollback")],
        &[],
    );
    assert!(!refused.status.success());
    assert_eq!(fs::read(&file).unwrap(), b"partial\n");
    assert!(superproject.join(".git/git2/pending/delegated").exists());
    fs::remove_file(&file).unwrap();

    ok(&superproject, &["recover", "--rollback"]);
    assert!(!superproject.join(".git/git2/pending/delegated").exists());
    assert!(
        !superproject.join("sub").exists(),
        "partial nested worktree survived rollback"
    );
    assert_eq!(status_z(&superproject), before_status);
    fsck(&superproject);
}

#[cfg(debug_assertions)]
#[test]
fn killed_add_rollback_removes_a_provable_partial_checkout_without_a_marker() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    fs::write(source.join("second.txt"), b"second\n").unwrap();
    git(&source, &["add", "second.txt"]);
    git(&source, &["commit", "--quiet", "-m", "second"]);
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);
    let before_status = status_z(&superproject);

    let source_url = source.to_string_lossy();
    let crashed = git2_os(
        &superproject,
        &[
            OsString::from("-c"),
            OsString::from("protocol.file.allow=always"),
            OsString::from("submodule"),
            OsString::from("add"),
            OsString::from(source_url.as_ref()),
            OsString::from("sub"),
        ],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "failpoint should abort");
    assert!(
        superproject.join(".git/git2/pending/delegated").exists(),
        "pending record missing"
    );

    // A kill during checkout leaves the module repository and some checked-out files, but no
    // absorbed `.git` marker. Every file present matches the module's HEAD, so it is provable.
    let module = ".git/modules/sub";
    git(
        &superproject,
        &["clone", "--quiet", "--bare", source_url.as_ref(), module],
    );
    fs::create_dir(superproject.join("sub")).unwrap();
    git(
        &superproject,
        &[
            "--git-dir",
            module,
            "--work-tree",
            "sub",
            "read-tree",
            "HEAD",
        ],
    );
    fs::write(superproject.join("sub/inside.txt"), b"first\n").unwrap();

    ok(&superproject, &["recover", "--rollback"]);
    assert!(!superproject.join(".git/git2/pending/delegated").exists());
    assert!(
        !superproject.join("sub").exists(),
        "partial checkout survived rollback"
    );
    assert!(
        superproject.join(module).exists(),
        "module history must be kept"
    );
    assert_eq!(status_z(&superproject), before_status);
    fsck(&superproject);
}

#[cfg(debug_assertions)]
#[test]
fn killed_add_rollback_refuses_a_worktree_pointing_at_another_module() {
    let dir = tempfile::tempdir().unwrap();
    let source = source_repo(dir.path());
    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);
    ok(&superproject, &["adopt"]);

    let source_url = source.to_string_lossy();
    let crashed = git2_os(
        &superproject,
        &[
            OsString::from("-c"),
            OsString::from("protocol.file.allow=always"),
            OsString::from("submodule"),
            OsString::from("add"),
            OsString::from(source_url.as_ref()),
            OsString::from("sub"),
        ],
        &[("GIT2_TEST_FAILPOINT", "abort:after_prepare")],
    );
    assert!(!crashed.status.success(), "failpoint should abort");
    assert!(superproject.join(".git/git2/pending/delegated").exists());

    // The user creates a clean absorbed worktree at the recorded path whose `.git` file points at
    // a different module. Its bytes survive in that module, but it is not the artifact this command
    // was creating, so rollback must leave it alone.
    git(
        &superproject,
        &[
            "clone",
            "--quiet",
            "--bare",
            source_url.as_ref(),
            ".git/modules/sub",
        ],
    );
    git(
        &superproject,
        &[
            "clone",
            "--quiet",
            "--bare",
            source_url.as_ref(),
            ".git/modules/other",
        ],
    );
    fs::create_dir(superproject.join("sub")).unwrap();
    fs::write(
        superproject.join("sub/.git"),
        b"gitdir: ../.git/modules/other\n",
    )
    .unwrap();
    git(
        &superproject,
        &[
            "--git-dir",
            ".git/modules/other",
            "--work-tree",
            "sub",
            "read-tree",
            "HEAD",
        ],
    );
    fs::write(superproject.join("sub/inside.txt"), b"first\n").unwrap();

    let refused = git2_os(
        &superproject,
        &[OsString::from("recover"), OsString::from("--rollback")],
        &[],
    );
    assert!(
        !refused.status.success(),
        "rollback accepted a foreign module"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("must point at"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        superproject.join("sub").is_dir(),
        "rollback removed the worktree"
    );
    assert_eq!(
        fs::read(superproject.join("sub/inside.txt")).unwrap(),
        b"first\n"
    );
    assert!(superproject.join(".git/git2/pending/delegated").exists());
}

#[test]
#[allow(clippy::too_many_lines)]
fn local_submodule_lifecycle_runs_offline_with_empty_path() {
    let dir = tempfile::tempdir().unwrap();
    let nested_src = dir.path().join("nested-src");
    fs::create_dir(&nested_src).unwrap();
    init_repo(&nested_src);
    fs::write(nested_src.join("leaf.txt"), b"leaf\n").unwrap();
    git(&nested_src, &["add", "leaf.txt"]);
    git(&nested_src, &["commit", "--quiet", "-m", "leaf"]);

    let sub_src = dir.path().join("sub-src");
    fs::create_dir(&sub_src).unwrap();
    init_repo(&sub_src);
    fs::write(sub_src.join("inside.txt"), b"v1\n").unwrap();
    git(&sub_src, &["add", "inside.txt"]);
    git(&sub_src, &["commit", "--quiet", "-m", "v1"]);
    let nested_url = nested_src.to_string_lossy().into_owned();
    git(
        &sub_src,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            &nested_url,
            "deep",
        ],
    );
    git(&sub_src, &["commit", "--quiet", "-m", "add nested"]);

    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    init_repo(&superproject);
    fs::write(superproject.join("root.txt"), b"root\n").unwrap();
    git(&superproject, &["add", "root.txt"]);
    git(&superproject, &["commit", "--quiet", "-m", "base"]);

    let no_path = [("PATH", "")];
    let sub_url = sub_src.to_string_lossy().into_owned();

    let add_out = git2_os(&superproject, &[OsString::from("adopt")], &no_path);
    assert!(add_out.status.success());

    let add_sub = git2_os(
        &superproject,
        &[
            OsString::from("submodule"),
            OsString::from("add"),
            OsString::from("--name"),
            OsString::from("custom-sub"),
            OsString::from(&sub_url),
            OsString::from("vendor/sub"),
        ],
        &no_path,
    );
    assert!(
        add_sub.status.success(),
        "{}",
        String::from_utf8_lossy(&add_sub.stderr)
    );
    assert!(superproject.join(".git/modules/custom-sub").is_dir());
    assert_eq!(
        fs::read(superproject.join("vendor/sub/inside.txt")).unwrap(),
        b"v1\n"
    );

    let st_out = git2_os(
        &superproject,
        &[OsString::from("submodule"), OsString::from("status")],
        &no_path,
    );
    assert!(st_out.status.success());
    let st_str = String::from_utf8_lossy(&st_out.stdout);
    assert!(st_str.contains("vendor/sub"), "{st_str}");

    let sum_out = git2_os(
        &superproject,
        &[OsString::from("submodule"), OsString::from("summary")],
        &no_path,
    );
    assert!(sum_out.status.success());
    let sum_str = String::from_utf8_lossy(&sum_out.stdout);
    assert!(sum_str.contains("* vendor/sub"), "{sum_str}");
    assert!(sum_str.contains("add nested"), "{sum_str}");

    let commit_out = git2_os(
        &superproject,
        &[
            OsString::from("commit"),
            OsString::from("-m"),
            OsString::from("record sub"),
        ],
        &no_path,
    );
    assert!(commit_out.status.success());

    let upd_out = git2_os(
        &superproject,
        &[
            OsString::from("submodule"),
            OsString::from("update"),
            OsString::from("--init"),
            OsString::from("--recursive"),
        ],
        &no_path,
    );
    assert!(
        upd_out.status.success(),
        "{}",
        String::from_utf8_lossy(&upd_out.stderr)
    );
    assert_eq!(
        fs::read(superproject.join("vendor/sub/deep/leaf.txt")).unwrap(),
        b"leaf\n"
    );

    // Sync after updating `.gitmodules` URL.
    let sub_alt = dir.path().join("sub-alt");
    fs::create_dir(&sub_alt).unwrap();
    git(&sub_alt, &["init", "--bare", "--quiet"]);
    git(
        &superproject,
        &[
            "config",
            "-f",
            ".gitmodules",
            "submodule.custom-sub.url",
            sub_alt.to_str().unwrap(),
        ],
    );
    let sync_out = git2_os(
        &superproject,
        &[OsString::from("submodule"), OsString::from("sync")],
        &no_path,
    );
    assert!(sync_out.status.success());
    assert!(
        String::from_utf8_lossy(&sync_out.stdout).contains("vendor/sub"),
        "{}",
        String::from_utf8_lossy(&sync_out.stdout)
    );

    // Undo/redo on a fresh local `submodule add` + `--force` module reuse offline.
    let add_leaf = git2_os(
        &superproject,
        &[
            OsString::from("submodule"),
            OsString::from("add"),
            OsString::from(&nested_url),
            OsString::from("leaf"),
        ],
        &no_path,
    );
    assert!(add_leaf.status.success());
    let undo_out = git2_os(&superproject, &[OsString::from("undo")], &no_path);
    assert!(
        undo_out.status.success(),
        "{}",
        String::from_utf8_lossy(&undo_out.stderr)
    );
    assert!(!superproject.join("leaf").exists());
    assert!(superproject.join(".git/modules/leaf").is_dir());

    let readd_out = git2_os(
        &superproject,
        &[
            OsString::from("submodule"),
            OsString::from("add"),
            OsString::from("--force"),
            OsString::from(&nested_url),
            OsString::from("leaf"),
        ],
        &no_path,
    );
    assert!(
        readd_out.status.success(),
        "{}",
        String::from_utf8_lossy(&readd_out.stderr)
    );
    assert_eq!(
        fs::read(superproject.join("leaf/leaf.txt")).unwrap(),
        b"leaf\n"
    );

    // Clone fresh copy without module checkout, then offline `init` + `update`.
    let clone_dir = dir.path().join("clone");
    git(
        dir.path(),
        &[
            "clone",
            "--quiet",
            superproject.to_str().unwrap(),
            clone_dir.to_str().unwrap(),
        ],
    );
    let adopt_clone = git2_os(&clone_dir, &[OsString::from("adopt")], &no_path);
    assert!(adopt_clone.status.success());
    let init_clone = git2_os(
        &clone_dir,
        &[OsString::from("submodule"), OsString::from("init")],
        &no_path,
    );
    assert!(
        init_clone.status.success(),
        "{}",
        String::from_utf8_lossy(&init_clone.stderr)
    );
    let update_clone = git2_os(
        &clone_dir,
        &[OsString::from("submodule"), OsString::from("update")],
        &no_path,
    );
    assert!(
        update_clone.status.success(),
        "{}",
        String::from_utf8_lossy(&update_clone.stderr)
    );
    assert_eq!(
        fs::read(clone_dir.join("vendor/sub/inside.txt")).unwrap(),
        b"v1\n"
    );

    fsck(&superproject);
    fsck(&clone_dir);
}
