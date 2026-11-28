#![cfg(unix)]

//! Differential and recovery coverage for opaque gitlinks and non-sparse-index sparse checkouts.
//!
//! Submodule worktrees are treated as opaque: git2 pins their commit in the index/tree but
//! never captures, descends into, creates, overwrites, or removes their contents. Sparse
//! checkouts with a regular index keep skip-worktree flags verbatim in the raw index and never
//! materialize skipped paths.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::amend::{self, AmendMessage};
use git2_core::clean::{self, CleanOptions};
use git2_core::commit;
use git2_core::diff::{self, DiffOptions};
use git2_core::object::{RawObject, Tree, TreeEntry, TreeMode};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::reset::{self, ResetMode};
use git2_core::stage;
use git2_core::store::ObjectStore;
use git2_core::switch::{self, SwitchTarget};
use git2_core::transaction::{self, Failpoint};
use git2_core::undo;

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
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git must be installed for differential tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_stdout(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    git(directory, arguments).stdout
}

fn rev_parse(directory: &Path, revision: &str) -> String {
    String::from_utf8(git_stdout(directory, &["rev-parse", revision]))
        .unwrap()
        .trim()
        .to_owned()
}

fn status_z(directory: &Path) -> Vec<u8> {
    git_stdout(directory, &["status", "--porcelain=v1", "-z"])
}

fn ls_files_z(directory: &Path) -> Vec<u8> {
    git_stdout(directory, &["ls-files", "--stage", "-z"])
}

fn fsck(directory: &Path) {
    git(directory, &["fsck", "--full", "--strict"]);
}

fn init_repo(directory: &Path) {
    git(directory, &["init", "--quiet", "-b", "main"]);
    fs::write(directory.join("root.txt"), b"root\n").unwrap();
    git(directory, &["add", "root.txt"]);
    git(directory, &["commit", "--quiet", "-m", "base"]);
}

/// Build a superproject with a populated submodule and two different pinned commits.
fn submodule_fixture() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    git(&source, &["init", "--quiet", "-b", "main"]);
    fs::write(source.join("inside.txt"), b"first\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);

    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    git(&superproject, &["init", "--quiet", "-b", "main"]);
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

    // A second commit in the submodule source, fetched and checked out in the submodule so
    // Git reports ` M sub` against the old gitlink.
    fs::write(source.join("inside.txt"), b"second\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "second"]);
    let second = rev_parse(&source, "HEAD");
    let sub = superproject.join("sub");
    git(
        &sub,
        &[
            "-c",
            "protocol.file.allow=always",
            "fetch",
            "--quiet",
            "origin",
            "main",
        ],
    );
    git(&sub, &["checkout", "--quiet", second.as_str()]);

    (dir, superproject.join("sub"))
}

/// Hash every regular file under a submodule worktree, excluding its internal `.git` directory.
fn submodule_digest(path: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let bytes = name.as_bytes();
            if bytes == b".git" && entry.file_type().unwrap().is_dir() {
                continue;
            }
            let path = entry.path();
            if entry.file_type().unwrap().is_dir() {
                walk(root, &path, out);
            } else {
                let relative = path
                    .strip_prefix(root)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec();
                out.insert(relative, fs::read(&path).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(path, path, &mut out);
    out
}

fn git2_status(directory: &Path) -> Vec<u8> {
    let repo = LocalRepository::discover(directory).unwrap();
    repo.status().unwrap().porcelain_v1(true)
}

#[test]
fn gitlink_adopt_status_add_commit_diff_undo_and_privacy() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    let before = submodule_digest(&sub);

    let repo = LocalRepository::discover(superproject).unwrap();
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    let view = git2_core::recovery::RecoveryStore::open(repo.git_dir())
        .unwrap()
        .read_view(adoption.view_id)
        .unwrap();
    // Only superproject files are captured: `.gitmodules` is ordinary tracked content and the
    // submodule directory contributes no file records.
    assert!(
        view.files
            .iter()
            .any(|file| file.path.as_slice() == b".gitmodules")
    );
    assert!(
        view.files
            .iter()
            .all(|file| !file.path.as_slice().starts_with(b"sub/"))
    );

    // Status matches Git for the states Git reports by default.
    assert_eq!(git2_status(superproject), status_z(superproject));
    assert_eq!(git2_status(superproject), b" M sub\0");

    let index_before = ls_files_z(superproject);
    stage::apply(
        &repo,
        superproject,
        false,
        &[std::ffi::OsString::from("sub")],
    )
    .unwrap();
    let index_after_add = ls_files_z(superproject);
    assert_eq!(
        submodule_digest(&sub),
        before,
        "adding a gitlink must not touch the submodule worktree"
    );
    assert_eq!(git2_status(superproject), status_z(superproject));
    assert_eq!(git2_status(superproject), b"M  sub\0");

    let head_before = rev_parse(superproject, "HEAD");
    let commits = commit::apply(&repo, "bump submodule").unwrap();
    assert_eq!(rev_parse(superproject, "HEAD"), commits.commit_oid.to_hex());
    let tree =
        String::from_utf8(git_stdout(superproject, &["cat-file", "-p", "HEAD^{tree}"])).unwrap();
    assert!(
        tree.lines()
            .any(|line| line.starts_with("160000 commit ") && line.ends_with("\tsub")),
        "gitlink mode must survive in the tree: {tree}"
    );

    // Git renders gitlinks as `Subproject commit <oid>`; diff parity must be byte exact.
    let commits_slice: Vec<String> = vec![head_before.clone(), rev_parse(superproject, "HEAD")];
    let options = DiffOptions {
        staged: false,
        stat: false,
        commits: &commits_slice,
        paths: &[],
    };
    let ours = diff::diff(&repo, superproject, &options).unwrap();
    let range = format!("{}..{}", commits_slice[0], commits_slice[1]);
    let theirs = git_stdout(superproject, &["diff", range.as_str()]);
    assert_eq!(ours, theirs, "gitlink diff must match git byte for byte");
    assert!(
        ours.windows(b"Subproject commit ".len())
            .any(|w| w == b"Subproject commit ")
    );

    // Undo restores the exact pre-commit view; undoing that undo redoes the commit.
    undo::apply(&LocalRepository::discover(superproject).unwrap()).unwrap();
    assert_eq!(ls_files_z(superproject), index_after_add);
    assert_eq!(rev_parse(superproject, "HEAD"), head_before);
    assert_eq!(git2_status(superproject), status_z(superproject));
    assert_eq!(submodule_digest(&sub), before);
    undo::apply(&LocalRepository::discover(superproject).unwrap()).unwrap();
    assert_eq!(ls_files_z(superproject), index_after_add);
    assert_eq!(
        ls_files_z(superproject),
        git_stdout(superproject, &["ls-files", "--stage", "-z"])
    );
    assert_eq!(rev_parse(superproject, "HEAD"), commits_slice[1]);
    // The adopted index pinned a different gitlink than the bumped one.
    assert_ne!(index_before, index_after_add);
    assert_eq!(
        ls_files_z(superproject),
        git_stdout(superproject, &["ls-files", "--stage", "-z"])
    );
    assert_eq!(rev_parse(superproject, "HEAD"), commits_slice[1]);
    fsck(superproject);

    // Recovery metadata stays private and never appears under refs/.
    let refs = String::from_utf8(git_stdout(
        superproject,
        &["for-each-ref", "--format=%(refname)"],
    ))
    .unwrap();
    assert!(!refs.contains("git2"));
    assert!(superproject.join(".git/git2").is_dir());
}

#[test]
fn gitlink_switch_and_reset_update_only_the_index() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    let before = submodule_digest(&sub);
    let repo = LocalRepository::discover(superproject).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // Bump the gitlink, then create two branches with different pinned commits.
    stage::apply(
        &repo,
        superproject,
        false,
        &[std::ffi::OsString::from("sub")],
    )
    .unwrap();
    commit::apply(&repo, "bump").unwrap();
    git(superproject, &["branch", "old", "HEAD~1"]);
    git(superproject, &["checkout", "--quiet", "old"]);
    let repo = LocalRepository::discover(superproject).unwrap();

    switch::apply(&repo, &SwitchTarget::Branch("main".to_owned())).unwrap();
    assert_eq!(git2_status(superproject), status_z(superproject));
    assert_eq!(submodule_digest(&sub), before);

    reset::apply(&repo, ResetMode::Hard, "old").unwrap();
    assert_eq!(git2_status(superproject), status_z(superproject));
    assert_eq!(submodule_digest(&sub), before);
    assert_eq!(
        ls_files_z(superproject),
        git_stdout(superproject, &["ls-files", "--stage", "-z"])
    );
    fsck(superproject);
}

#[test]
fn switch_and_hard_reset_refuse_unpopulated_submodule_targets() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    git(superproject, &["branch", "old", "HEAD~1"]);
    git(
        superproject,
        &["submodule", "deinit", "--quiet", "--force", "sub"],
    );
    if sub.exists() {
        fs::remove_dir_all(&sub).unwrap();
    }
    git(superproject, &["checkout", "--quiet", "old"]);
    assert!(!sub.exists());
    let repo = LocalRepository::discover(superproject).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let error = switch::apply(
        &LocalRepository::discover(superproject).unwrap(),
        &SwitchTarget::Branch("main".to_owned()),
    )
    .unwrap_err();
    assert!(error.to_string().contains("not checked out"), "{error}");
    assert!(
        !sub.exists(),
        "a refusal must never create a submodule directory"
    );
    let error = reset::apply(
        &LocalRepository::discover(superproject).unwrap(),
        ResetMode::Hard,
        "main",
    )
    .unwrap_err();
    assert!(error.to_string().contains("not checked out"), "{error}");
    assert!(!sub.exists());
}

#[test]
fn clean_never_removes_the_submodule_directory() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    let before = submodule_digest(&sub);
    let repo = LocalRepository::discover(superproject).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(superproject.join("junk.txt"), b"junk\n").unwrap();
    // The untracked file must be in a view before clean can remove it.
    repo.checkpoint().unwrap();
    let repo = LocalRepository::discover(superproject).unwrap();
    let outcome = clean::apply(
        &repo,
        superproject,
        &CleanOptions {
            dry_run: false,
            force: true,
            dirs: true,
            paths: Vec::new(),
        },
    )
    .unwrap();
    assert_eq!(outcome.entries.len(), 1);
    assert!(!superproject.join("junk.txt").exists());
    assert!(sub.exists());
    assert_eq!(submodule_digest(&sub), before);
    assert_eq!(git2_status(superproject), status_z(superproject));
    undo::apply(&LocalRepository::discover(superproject).unwrap()).unwrap();
    assert_eq!(fs::read(superproject.join("junk.txt")).unwrap(), b"junk\n");
    assert_eq!(submodule_digest(&sub), before);
    fsck(superproject);
}

#[test]
fn gitlink_retention_survives_gc() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    let repo = LocalRepository::discover(superproject).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    git(superproject, &["gc", "--quiet", "--prune=now"]);
    // Capture after GC must not try to retain the submodule's commit in the superproject store.
    repo.checkpoint().unwrap();
    assert_eq!(git2_status(superproject), status_z(superproject));
}

#[test]
fn gitlink_staging_failpoints_recover_or_roll_back() {
    let failpoints = [
        Failpoint::AfterPrepare,
        Failpoint::BeforeLockPublish(0),
        Failpoint::AfterLockPublish(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for failpoint in failpoints {
        // A fresh fixture keeps the staged gitlink change pending at every injection point.
        let (_dir, sub) = submodule_fixture();
        let superproject = sub.parent().unwrap();
        let before = submodule_digest(&sub);
        let repo = LocalRepository::discover(superproject).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        let err = stage::apply_with_hook(
            &repo,
            superproject,
            false,
            &[std::ffi::OsString::from("sub")],
            |fp| {
                if fp == failpoint {
                    Err(Error::UnsupportedRepository("injected stop".to_owned()))
                } else {
                    Ok(())
                }
            },
        )
        .expect_err(&format!("failpoint {failpoint:?} did not trigger"));
        assert!(err.to_string().contains("injected stop"));
        assert_eq!(submodule_digest(&sub), before, "failpoint {failpoint:?}");
        let store = git2_core::recovery::RecoveryStore::open(repo.git_dir()).unwrap();
        assert!(store.has_pending().unwrap(), "failpoint {failpoint:?}");
        let recovery = transaction::RecoveryRepository::open(superproject).unwrap();
        transaction::recover(&recovery).unwrap();
        assert!(
            !git2_core::recovery::RecoveryStore::open(repo.git_dir())
                .unwrap()
                .has_pending()
                .unwrap(),
            "failpoint {failpoint:?} left pending state"
        );
        assert_eq!(git2_status(superproject), status_z(superproject));
        assert_eq!(submodule_digest(&sub), before);
        fsck(superproject);
    }
}

fn sparse_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    fs::create_dir(dir.path().join("kept")).unwrap();
    fs::create_dir(dir.path().join("pruned")).unwrap();
    fs::write(dir.path().join("kept/file.txt"), b"kept\n").unwrap();
    fs::write(dir.path().join("pruned/file.txt"), b"pruned\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "sparse files"]);
    git(
        dir.path(),
        &[
            "sparse-checkout",
            "set",
            "--cone",
            "--no-sparse-index",
            "kept",
        ],
    );
    dir
}

fn skip_worktree_flags(directory: &Path) -> Vec<(String, bool)> {
    let output = String::from_utf8(git_stdout(directory, &["ls-files", "-v"])).unwrap();
    output
        .lines()
        .map(|line| {
            let bytes = line.as_bytes();
            (line[2..].to_owned(), bytes.first() == Some(&b'S'))
        })
        .collect()
}

#[test]
fn sparse_checkout_adopt_status_add_commit_switch_reset_undo() {
    let dir = sparse_fixture();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let store = git2_core::recovery::RecoveryStore::open(repo.git_dir()).unwrap();
    let view = store.read_view(store.current_view().unwrap()).unwrap();
    assert!(
        view.files
            .iter()
            .any(|file| file.path.as_slice() == b"kept/file.txt")
    );
    assert!(
        view.files
            .iter()
            .all(|file| file.path.as_slice() != b"pruned/file.txt")
    );
    assert!(!dir.path().join("pruned/file.txt").exists());
    assert_eq!(git2_status(dir.path()), status_z(dir.path()));
    assert_eq!(git2_status(dir.path()), Vec::<u8>::new());

    let flags_before = skip_worktree_flags(dir.path());
    let index_before = ls_files_z(dir.path());
    let err = stage::apply(
        &repo,
        dir.path(),
        false,
        &[std::ffi::OsString::from("pruned/file.txt")],
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("outside the sparse checkout cone"),
        "{err}"
    );
    assert_eq!(
        ls_files_z(dir.path()),
        index_before,
        "refusal must be before mutation"
    );
    assert_eq!(skip_worktree_flags(dir.path()), flags_before);

    // `--all` must not stage deletions for skip-worktree paths absent from the worktree.
    stage::apply(&repo, dir.path(), true, &[]).unwrap();
    assert_eq!(skip_worktree_flags(dir.path()), flags_before);
    assert_eq!(ls_files_z(dir.path()), index_before);

    fs::write(dir.path().join("kept/file.txt"), b"edited\n").unwrap();
    stage::apply(
        &repo,
        dir.path(),
        false,
        &[std::ffi::OsString::from("kept/file.txt")],
    )
    .unwrap();
    commit::apply(&repo, "edit in cone").unwrap();
    assert_eq!(skip_worktree_flags(dir.path()), flags_before);
    assert!(!dir.path().join("pruned/file.txt").exists());
    assert_eq!(git2_status(dir.path()), status_z(dir.path()));
    fsck(dir.path());

    git(dir.path(), &["branch", "old", "HEAD~1"]);
    reset::apply(&repo, ResetMode::Hard, "old").unwrap();
    assert_eq!(skip_worktree_flags(dir.path()), flags_before);
    assert!(!dir.path().join("pruned/file.txt").exists());
    assert_eq!(git2_status(dir.path()), status_z(dir.path()));

    switch::apply(
        &LocalRepository::discover(dir.path()).unwrap(),
        &SwitchTarget::Branch("main".to_owned()),
    )
    .unwrap();
    assert_eq!(skip_worktree_flags(dir.path()), flags_before);
    assert!(!dir.path().join("pruned/file.txt").exists());
    assert_eq!(git2_status(dir.path()), status_z(dir.path()));

    undo::apply(&LocalRepository::discover(dir.path()).unwrap()).unwrap();
    assert_eq!(skip_worktree_flags(dir.path()), flags_before);
    assert!(!dir.path().join("pruned/file.txt").exists());
    assert_eq!(
        ls_files_z(dir.path()),
        git_stdout(dir.path(), &["ls-files", "--stage", "-z"])
    );
    fsck(dir.path());
}

#[test]
fn sparse_failpoints_recover_or_roll_back_and_keep_skipped_paths_absent() {
    let failpoints = [
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for failpoint in failpoints {
        // A fresh fixture guarantees a dirty in-cone file at every injection point.
        let dir = sparse_fixture();
        let repo = LocalRepository::discover(dir.path()).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();
        fs::write(dir.path().join("kept/file.txt"), b"dirty\n").unwrap();
        let flags = skip_worktree_flags(dir.path());
        let err = stage::apply_with_hook(
            &repo,
            dir.path(),
            false,
            &[std::ffi::OsString::from("kept/file.txt")],
            |fp| {
                if fp == failpoint {
                    Err(Error::UnsupportedRepository("injected stop".to_owned()))
                } else {
                    Ok(())
                }
            },
        )
        .expect_err(&format!("failpoint {failpoint:?} did not trigger"));
        assert!(err.to_string().contains("injected stop"));
        assert!(
            !dir.path().join("pruned/file.txt").exists(),
            "failpoint {failpoint:?}"
        );
        let recovery = transaction::RecoveryRepository::open(dir.path()).unwrap();
        transaction::recover(&recovery).unwrap();
        assert!(
            !git2_core::recovery::RecoveryStore::open(repo.git_dir())
                .unwrap()
                .has_pending()
                .unwrap()
        );
        assert_eq!(
            skip_worktree_flags(dir.path()),
            flags,
            "failpoint {failpoint:?}"
        );
        assert_eq!(git2_status(dir.path()), status_z(dir.path()));
        fsck(dir.path());
    }
}

#[test]
fn partial_clone_refusal_explains_retention_requirement() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("source");
    fs::create_dir(&source).unwrap();
    init_repo(&source);
    git(&source, &["config", "uploadpack.allowFilter", "true"]);
    let url = format!("file://{}", source.to_string_lossy());
    let clone = dir.path().join("clone");
    git(
        dir.path(),
        &[
            "-c",
            "protocol.file.allow=always",
            "clone",
            "--quiet",
            "--filter=blob:none",
            "--no-checkout",
            &url,
            "clone",
        ],
    );
    let error = match LocalRepository::discover(&clone) {
        Ok(repository) => repository.adopt(AdoptOptions::default()).unwrap_err(),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(
        message.contains("partial clones are not supported")
            && message.contains("every reachable Git object")
            && message.contains("promisor"),
        "unexpected partial-clone refusal: {message}"
    );
    // The refusal never creates recovery metadata.
    assert!(!clone.join(".git/git2").exists());
}

#[test]
fn amend_keeps_the_gitlink_in_the_tree() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap();
    let before = submodule_digest(&sub);
    let repo = LocalRepository::discover(superproject).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    stage::apply(
        &repo,
        superproject,
        false,
        &[std::ffi::OsString::from("sub")],
    )
    .unwrap();
    commit::apply(&repo, "first bump").unwrap();
    amend::apply(
        &LocalRepository::discover(superproject).unwrap(),
        AmendMessage::Message("amended bump"),
    )
    .unwrap();

    let tree =
        String::from_utf8(git_stdout(superproject, &["cat-file", "-p", "HEAD^{tree}"])).unwrap();
    assert!(
        tree.lines()
            .any(|line| line.starts_with("160000 commit ") && line.ends_with("\tsub")),
        "amend must retain the gitlink: {tree}"
    );
    assert_eq!(git2_status(superproject), status_z(superproject));
    assert_eq!(submodule_digest(&sub), before);
    fsck(superproject);
}

#[test]
fn non_cone_sparse_checkout_is_supported() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    fs::create_dir(dir.path().join("kept")).unwrap();
    fs::create_dir(dir.path().join("pruned")).unwrap();
    fs::write(dir.path().join("kept/file.txt"), b"kept\n").unwrap();
    fs::write(dir.path().join("pruned/file.txt"), b"pruned\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "files"]);
    git(
        dir.path(),
        &[
            "sparse-checkout",
            "set",
            "--no-cone",
            "--no-sparse-index",
            "/*",
            "!pruned/",
        ],
    );
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    assert_eq!(git2_status(dir.path()), status_z(dir.path()));
    let flags = skip_worktree_flags(dir.path());
    let err = stage::apply(
        &repo,
        dir.path(),
        false,
        &[std::ffi::OsString::from("pruned/file.txt")],
    )
    .unwrap_err();
    assert!(err.to_string().contains("outside the sparse checkout cone"));
    assert_eq!(skip_worktree_flags(dir.path()), flags);
    assert!(!dir.path().join("pruned/file.txt").exists());
    fsck(dir.path());
}

#[test]
fn gitlink_diff_renders_non_utf8_paths_byte_safely() {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let objects = ObjectStore::open(repo.git_dir()).unwrap();
    let oid1 = git2_core::object::GitOid::from_bytes([0x11; 20]);
    let oid2 = git2_core::object::GitOid::from_bytes([0x22; 20]);
    let name = bstr::BString::from(b"sub\xff tab".to_vec());
    let write_tree = |oid| {
        objects
            .write(&RawObject {
                kind: git2_core::object::ObjectKind::Tree,
                data: Tree {
                    entries: vec![TreeEntry {
                        mode: TreeMode::Gitlink,
                        name: name.clone(),
                        oid,
                    }],
                }
                .serialize(),
            })
            .unwrap()
    };
    let old_oid = write_tree(oid1);
    let new_oid = write_tree(oid2);
    let output = diff::diff_trees(&repo, old_oid, new_oid).unwrap();
    assert!(
        output
            .windows(b"Subproject commit ".len())
            .any(|w| w == b"Subproject commit ")
    );
    assert!(output.windows(b"160000".len()).any(|w| w == b"160000"));
    assert!(
        output.windows(b"\\377".len()).any(|w| w == b"\\377"),
        "path must be C-quoted: {output:?}"
    );
}
