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
use git2_core::restore;
use git2_core::restore_path::{self, PathRestoreOptions};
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
    // In-process git2 commits read identity from repo config, not the env.
    git(directory, &["config", "user.name", "Test User"]);
    git(directory, &["config", "user.email", "test@example.invalid"]);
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
    // In-process git2 commits read identity from repo config, not the env.
    git(&source, &["config", "user.name", "Test User"]);
    git(&source, &["config", "user.email", "test@example.invalid"]);
    fs::write(source.join("inside.txt"), b"first\n").unwrap();
    git(&source, &["add", "inside.txt"]);
    git(&source, &["commit", "--quiet", "-m", "first"]);

    let superproject = dir.path().join("super");
    fs::create_dir(&superproject).unwrap();
    git(&superproject, &["init", "--quiet", "-b", "main"]);
    // In-process git2 commits read identity from repo config, not the env.
    git(&superproject, &["config", "user.name", "Test User"]);
    git(
        &superproject,
        &["config", "user.email", "test@example.invalid"],
    );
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
        ..DiffOptions::default()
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

fn flag(directory: &Path, path: &str) -> bool {
    skip_worktree_flags(directory)
        .into_iter()
        .find(|(candidate, _)| candidate == path)
        .map_or_else(
            || panic!("no index entry for {path}"),
            |(_, skipped)| skipped,
        )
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

/// Replace the gitlink at `sub` with a regular file or a directory in `main`, while keeping
/// `base` populated with the original submodule checkout.
fn gitlink_replacement_fixture(kind: &str) -> tempfile::TempDir {
    let (dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap().to_path_buf();
    git(&superproject, &["branch", "base"]);
    fs::remove_dir_all(&sub).unwrap();
    git(&superproject, &["rm", "--cached", "--quiet", "sub"]);
    if kind == "file" {
        fs::write(superproject.join("sub"), b"now a file\n").unwrap();
    } else {
        fs::create_dir(superproject.join("sub")).unwrap();
        fs::write(
            superproject.join("sub/inside.txt"),
            b"superproject version\n",
        )
        .unwrap();
    }
    git(&superproject, &["add", "sub"]);
    git(
        &superproject,
        &["commit", "--quiet", "-m", "gitlink becomes target"],
    );
    git(&superproject, &["checkout", "--quiet", "base"]);
    if superproject.join("sub").is_file() {
        fs::remove_file(superproject.join("sub")).unwrap();
    } else if superproject.join("sub").is_dir() && !superproject.join("sub/.git").exists() {
        fs::remove_dir_all(superproject.join("sub")).unwrap();
    }
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--quiet",
            "sub",
        ],
    );
    assert!(superproject.join("sub/.git").exists());
    dir
}

#[test]
fn reset_refuses_gitlink_to_file_before_any_mutation() {
    let git_dir = gitlink_replacement_fixture("file");
    let superproject = git_dir.path().join("super");
    // Ordinary Git handles the transition; git2 must instead refuse it up front because a
    // populated submodule directory is opaque and cannot be replaced as a captured file.
    let plain = Command::new("git")
        .args(["reset", "--hard", "main"])
        .current_dir(&superproject)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(plain.status.success(), "Git should handle the transition");

    let dir = gitlink_replacement_fixture("file");
    let superproject = dir.path().join("super");
    let repo = LocalRepository::discover(&superproject).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let index_before = ls_files_z(&superproject);
    let status_before = status_z(&superproject);

    for mode in [ResetMode::Hard, ResetMode::Mixed] {
        let error = reset::apply(
            &LocalRepository::discover(&superproject).unwrap(),
            mode,
            "main",
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("file/directory conflict"),
            "{mode:?}: {error}"
        );
        assert_eq!(ls_files_z(&superproject), index_before, "{mode:?}");
        assert_eq!(status_z(&superproject), status_before, "{mode:?}");
        assert_eq!(
            fs::read(superproject.join("sub/inside.txt")).unwrap(),
            b"first\n",
            "{mode:?}"
        );
        assert!(superproject.join("sub/.git").exists(), "{mode:?}");
    }

    let store = git2_core::recovery::RecoveryStore::open(repo.git_dir()).unwrap();
    assert!(
        !store.has_pending().unwrap(),
        "a refusal left pending state"
    );
    let recovery = transaction::RecoveryRepository::open(&superproject).unwrap();
    assert!(transaction::recover(&recovery).is_ok());
    assert!(!store.has_pending().unwrap());
    fsck(&superproject);
}

#[test]
fn restore_view_refuses_gitlink_to_file_before_any_mutation() {
    let (_dir, sub) = submodule_fixture();
    let superproject = sub.parent().unwrap().to_path_buf();
    git(&superproject, &["branch", "base"]);
    fs::remove_dir_all(&sub).unwrap();
    git(&superproject, &["rm", "--cached", "--quiet", "sub"]);
    fs::write(superproject.join("sub"), b"now a file\n").unwrap();
    git(&superproject, &["add", "sub"]);
    git(
        &superproject,
        &["commit", "--quiet", "-m", "file over gitlink"],
    );

    // The baseline view records `sub` as a regular file.
    let repo = LocalRepository::discover(&superproject).unwrap();
    let baseline = repo.adopt(AdoptOptions::default()).unwrap();
    git(&superproject, &["checkout", "--quiet", "base"]);
    git(
        &superproject,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
            "--quiet",
            "sub",
        ],
    );
    assert!(superproject.join("sub/.git").exists());
    let index_before = ls_files_z(&superproject);

    let error = restore::apply(
        &LocalRepository::discover(&superproject).unwrap(),
        baseline.view_id,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("file/directory conflict"),
        "{error}"
    );
    assert_eq!(ls_files_z(&superproject), index_before);
    assert_eq!(
        fs::read(superproject.join("sub/inside.txt")).unwrap(),
        b"first\n"
    );
    let store = git2_core::recovery::RecoveryStore::open(repo.git_dir()).unwrap();
    assert!(!store.has_pending().unwrap());
    fsck(&superproject);
}

/// `topic` adds `pruned/new.txt` outside the cone while the worktree is fully populated;
/// returning to `main` enables cone `kept` before adoption.
fn sparse_new_path_fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    init_repo(dir.path());
    fs::create_dir(dir.path().join("kept")).unwrap();
    fs::create_dir(dir.path().join("pruned")).unwrap();
    fs::write(dir.path().join("kept/file.txt"), b"kept\n").unwrap();
    fs::write(dir.path().join("pruned/file.txt"), b"pruned\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "files"]);
    git(dir.path(), &["checkout", "--quiet", "-b", "topic"]);
    fs::write(dir.path().join("pruned/new.txt"), b"new outside cone\n").unwrap();
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "--quiet", "-m", "add outside cone"]);
    git(dir.path(), &["checkout", "--quiet", "main"]);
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

#[test]
fn restore_path_refuses_skip_worktree_paths_without_mutation() {
    let dir = sparse_fixture();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let index_before = ls_files_z(dir.path());
    let flags_before = skip_worktree_flags(dir.path());

    // Git refuses every form of restore on a path outside the cone.
    for args in [
        vec!["restore", "--worktree", "pruned/file.txt"],
        vec!["restore", "--staged", "pruned/file.txt"],
        vec!["restore", "--staged", "--worktree", "pruned/file.txt"],
    ] {
        let status = Command::new("git")
            .args(&args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            !status.status.success(),
            "git {args:?} unexpectedly succeeded"
        );
    }

    for options in [
        PathRestoreOptions {
            staged: false,
            worktree: true,
            source: None,
            source_only: false,
        },
        PathRestoreOptions {
            staged: true,
            worktree: false,
            source: None,
            source_only: false,
        },
        PathRestoreOptions {
            staged: true,
            worktree: true,
            source: None,
            source_only: false,
        },
    ] {
        let error = restore_path::apply(
            &LocalRepository::discover(dir.path()).unwrap(),
            dir.path(),
            &options,
            &[std::ffi::OsString::from("pruned/file.txt")],
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("skip-worktree"),
            "{options:?}: {error}"
        );
        assert_eq!(ls_files_z(dir.path()), index_before, "{options:?}");
        assert_eq!(skip_worktree_flags(dir.path()), flags_before, "{options:?}");
        assert!(!dir.path().join("pruned/file.txt").exists(), "{options:?}");
    }
    let store = git2_core::recovery::RecoveryStore::open(repo.git_dir()).unwrap();
    assert!(!store.has_pending().unwrap());
    fsck(dir.path());
}

#[test]
fn path_restore_preserves_existing_index_flags() {
    let dir = sparse_fixture();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    git(
        dir.path(),
        &["update-index", "--assume-unchanged", "kept/file.txt"],
    );
    let flags_before = skip_worktree_flags(dir.path());
    assert_eq!(flags_before[0], ("kept/file.txt".to_owned(), false));

    fs::write(dir.path().join("kept/file.txt"), b"edited\n").unwrap();
    restore_path::apply(
        &LocalRepository::discover(dir.path()).unwrap(),
        dir.path(),
        &PathRestoreOptions {
            staged: true,
            worktree: true,
            source: None,
            source_only: false,
        },
        &[std::ffi::OsString::from("kept/file.txt")],
    )
    .unwrap();
    let output = String::from_utf8(git_stdout(dir.path(), &["ls-files", "-v"])).unwrap();
    let line = output
        .lines()
        .find(|line| line.ends_with("kept/file.txt"))
        .unwrap();
    assert_eq!(
        line.as_bytes()[0],
        b'h',
        "ASSUME_VALID must survive a staged restore: {output:?}"
    );
    assert_eq!(
        fs::read(dir.path().join("kept/file.txt")).unwrap(),
        b"kept\n"
    );
    fsck(dir.path());
}

#[test]
fn switch_and_reset_mark_new_outside_cone_path_skip_worktree() {
    let dir = sparse_new_path_fixture();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let flags_before = skip_worktree_flags(dir.path());
    assert!(flag(dir.path(), "pruned/file.txt"));
    assert!(!dir.path().join("pruned/new.txt").exists());

    let main_oid = rev_parse(dir.path(), "main");
    let topic_oid = rev_parse(dir.path(), "topic");
    switch::apply(
        &LocalRepository::discover(dir.path()).unwrap(),
        &SwitchTarget::Branch("topic".to_owned()),
    )
    .unwrap();
    assert!(
        flag(dir.path(), "pruned/new.txt"),
        "Git marks a newly added outside-cone path SKIP_WORKTREE"
    );
    assert!(!dir.path().join("pruned/new.txt").exists());
    assert_eq!(git2_status(dir.path()), status_z(dir.path()));
    fsck(dir.path());

    reset::apply(&repo, ResetMode::Hard, &main_oid).unwrap();
    assert!(flag(dir.path(), "pruned/file.txt"));
    assert!(!dir.path().join("pruned/new.txt").exists());
    reset::apply(&repo, ResetMode::Hard, &topic_oid).unwrap();
    assert!(flag(dir.path(), "pruned/new.txt"));
    assert!(!dir.path().join("pruned/new.txt").exists());

    reset::apply(&repo, ResetMode::Mixed, &main_oid).unwrap();
    assert!(flag(dir.path(), "pruned/file.txt"));
    assert!(!dir.path().join("pruned/new.txt").exists());
    reset::apply(&repo, ResetMode::Mixed, &topic_oid).unwrap();
    assert!(
        flag(dir.path(), "pruned/new.txt"),
        "mixed reset must keep the skip-worktree flag"
    );
    assert!(!dir.path().join("pruned/new.txt").exists());
    assert_eq!(git2_status(dir.path()), status_z(dir.path()));

    // Undo restores the exact pre-operation index flags and worktree shape.
    undo::apply(&LocalRepository::discover(dir.path()).unwrap()).unwrap();
    assert_eq!(skip_worktree_flags(dir.path()), flags_before);
    assert!(!dir.path().join("pruned/new.txt").exists());
    assert_eq!(git2_status(dir.path()), status_z(dir.path()));
    fsck(dir.path());
}

#[test]
fn submodule_siblings_are_captured_and_clean_gitlinks_do_not_diff() {
    let (_dir, submodule) = submodule_fixture();
    let root = submodule.parent().unwrap();
    git(
        &submodule,
        &["checkout", "--quiet", &rev_parse(root, "HEAD:sub")],
    );
    fs::write(root.join("sub-notes.txt"), b"keep these notes\n").unwrap();
    let repo = LocalRepository::discover(root).unwrap();
    let baseline = repo.adopt(AdoptOptions::default()).unwrap();
    let store = git2_core::recovery::RecoveryStore::open(repo.git_dir()).unwrap();
    let view = store.read_view(baseline.view_id).unwrap();
    let notes = view
        .files
        .iter()
        .find(|file| file.path == "sub-notes.txt")
        .unwrap();
    assert_eq!(
        store.read_content(notes.content).unwrap(),
        b"keep these notes\n"
    );
    assert!(!view.files.iter().any(|file| file.path.starts_with(b"sub/")));

    let options = DiffOptions {
        staged: false,
        stat: false,
        commits: &[],
        paths: &[],
        ..DiffOptions::default()
    };
    assert_eq!(
        diff::diff(&repo, root, &options).unwrap(),
        git_stdout(root, &["diff"])
    );
}

#[test]
fn sparse_diff_keeps_skipped_files_and_switch_preserves_staged_edits() {
    let dir = sparse_fixture();
    let root = dir.path();
    let options = DiffOptions {
        staged: false,
        stat: false,
        commits: &[],
        paths: &[],
        ..DiffOptions::default()
    };
    let repo = LocalRepository::discover(root).unwrap();
    assert_eq!(
        diff::diff(&repo, root, &options).unwrap(),
        git_stdout(root, &["diff"])
    );
    assert!(
        diff::diff_stat(&repo, root, &options)
            .unwrap()
            .files
            .is_empty()
    );

    git(root, &["sparse-checkout", "disable"]);
    git(root, &["switch", "-qc", "side"]);
    let skipped = root.join("pruned/file.txt");
    fs::write(&skipped, b"on side\n").unwrap();
    git(root, &["commit", "-qam", "side"]);
    git(root, &["switch", "-q", "main"]);
    fs::write(&skipped, b"staged locally\n").unwrap();
    git(root, &["add", "pruned/file.txt"]);
    git(
        root,
        &["sparse-checkout", "set", "--no-sparse-index", "kept"],
    );
    assert!(flag(root, "pruned/file.txt"));
    assert!(!skipped.exists());
    let repo = LocalRepository::discover(root).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    let index = fs::read(repo.git_dir().join("index")).unwrap();
    let before = rev_parse(root, "HEAD");
    let error = switch::apply(&repo, &SwitchTarget::Branch("side".to_owned())).unwrap_err();
    assert!(error.to_string().contains("local staged changes"));
    assert_eq!(fs::read(repo.git_dir().join("index")).unwrap(), index);
    assert_eq!(rev_parse(root, "HEAD"), before);
    assert!(!skipped.exists());
}
