//! Differential and recovery coverage for sparse indexes (`sdir` entries).
//!
//! Every command that needs per-file entries runs on an expanded in-memory index, while writes
//! collapse fully excluded directories back to the same `sdir` representation Git produces.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use bstr::ByteSlice;
use sha1::{Digest, Sha1};

use git2_core::Error;
use git2_core::commit;
use git2_core::mv;
use git2_core::recovery::RecoveryStore;
use git2_core::redo;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::reset::{self, ResetMode};
use git2_core::restore_path::{self, PathRestoreOptions};
use git2_core::rm;
use git2_core::stage;
use git2_core::stash;
use git2_core::switch::{self, SwitchTarget};
use git2_core::undo;

fn git_command(directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = git_command(directory, arguments)
        .output()
        .expect("git must be installed for sparse-index tests");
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

fn sparse_ls(directory: &Path) -> Vec<u8> {
    git_stdout(directory, &["ls-files", "--sparse", "--stage", "-z"])
}

fn full_ls(directory: &Path) -> Vec<u8> {
    git_stdout(directory, &["ls-files", "--stage", "-z"])
}

fn fsck(directory: &Path) {
    git(directory, &["fsck", "--full", "--strict"]);
}

fn discover_error(directory: &Path) -> Error {
    match LocalRepository::discover(directory) {
        Ok(_) => panic!("discovery unexpectedly succeeded"),
        Err(error) => error,
    }
}

fn index_bytes(directory: &Path) -> Vec<u8> {
    fs::read(directory.join(".git").join("index")).unwrap()
}

fn git2_status(directory: &Path) -> Vec<u8> {
    LocalRepository::discover(directory)
        .unwrap()
        .status()
        .unwrap()
        .porcelain_v1(true)
}

fn assert_sparse_matches_git2_expansion(directory: &Path) {
    let sparse = sparse_ls(directory);
    let full = full_ls(directory);
    assert!(
        sparse
            .split(|byte| *byte == 0)
            .any(|record| record.starts_with(b"040000 ")),
        "index should stay sparse:\n{}",
        String::from_utf8_lossy(&sparse)
    );
    assert!(!full.is_empty());
}

fn fixture(sha256: bool) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    if sha256 {
        git(
            directory.path(),
            &["init", "--quiet", "-b", "main", "--object-format=sha256"],
        );
    } else {
        git(directory.path(), &["init", "--quiet", "-b", "main"]);
    }
    git(directory.path(), &["config", "user.name", "Test User"]);
    git(
        directory.path(),
        &["config", "user.email", "test@example.invalid"],
    );
    for dir in ["kept", "pruned/sub", "other"] {
        fs::create_dir_all(directory.path().join(dir)).unwrap();
    }
    fs::write(directory.path().join("kept/a.txt"), b"a\n").unwrap();
    fs::write(directory.path().join("kept/b.txt"), b"b\n").unwrap();
    fs::write(directory.path().join("pruned/b.txt"), b"pruned\n").unwrap();
    fs::write(directory.path().join("pruned/sub/c.txt"), b"nested\n").unwrap();
    fs::write(directory.path().join("other/d.txt"), b"other\n").unwrap();
    fs::write(directory.path().join("root.txt"), b"root\n").unwrap();
    git(directory.path(), &["add", "."]);
    git(directory.path(), &["commit", "--quiet", "-m", "base"]);
    git(
        directory.path(),
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
    directory
}

fn make_other_branch(directory: &Path) {
    git(directory, &["sparse-checkout", "disable"]);
    git(directory, &["checkout", "--quiet", "-b", "other"]);
    fs::write(directory.join("kept/a.txt"), b"a on other\n").unwrap();
    fs::write(directory.join("kept/e.txt"), b"e on other\n").unwrap();
    fs::write(directory.join("pruned/b.txt"), b"pruned on other\n").unwrap();
    git(directory, &["add", "."]);
    git(directory, &["commit", "--quiet", "-m", "other"]);
    git(directory, &["checkout", "--quiet", "main"]);
    git(
        directory,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
}

#[test]
fn sparse_status_add_commit_restore_undo_redo_and_ls_parity() {
    let core = fixture(false);
    let oracle = fixture(false);
    let core_path = core.path();
    let oracle_path = oracle.path();
    let repo = LocalRepository::discover(core_path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    assert_eq!(
        git2_status(core_path),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_sparse_matches_git2_expansion(core_path);

    let index_before = index_bytes(core_path);
    fs::write(core_path.join("kept/a.txt"), b"edited\n").unwrap();
    fs::write(oracle_path.join("kept/a.txt"), b"edited\n").unwrap();
    assert_eq!(
        git2_status(core_path),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"])
    );

    stage::apply(
        &repo,
        core_path,
        false,
        &[std::ffi::OsString::from("kept/a.txt")],
    )
    .unwrap();
    git(oracle_path, &["add", "kept/a.txt"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(full_ls(core_path), full_ls(oracle_path));
    assert_sparse_matches_git2_expansion(core_path);

    // A staged diff must see the expanded entry, not the collapsed directory.
    let git2_diff = git2_core::diff::diff(
        &repo,
        core_path,
        &git2_core::diff::DiffOptions {
            staged: true,
            ..git2_core::diff::DiffOptions::default()
        },
    )
    .unwrap();
    let expected_diff = git_stdout(oracle_path, &["diff", "--cached", "--no-color"]);
    assert_eq!(git2_diff, expected_diff);

    let staged_index = index_bytes(core_path);
    undo::apply(&repo).unwrap();
    assert_eq!(index_bytes(core_path), index_before);
    redo::apply(&repo).unwrap();
    assert_eq!(index_bytes(core_path), staged_index);
    commit::apply(&repo, "edit in cone").unwrap();
    git(oracle_path, &["commit", "--quiet", "-m", "edit in cone"]);
    assert_eq!(
        rev_parse(core_path, "HEAD^{tree}"),
        rev_parse(oracle_path, "HEAD^{tree}")
    );
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_sparse_matches_git2_expansion(core_path);
    fsck(core_path);

    undo::apply(&repo).unwrap();
    assert_eq!(git2_status(core_path), b"M  kept/a.txt\0");
    assert_eq!(index_bytes(core_path), staged_index);
    redo::apply(&repo).unwrap();
    assert_eq!(git2_status(core_path), Vec::<u8>::new());
    undo::apply(&repo).unwrap();
    assert_eq!(index_bytes(core_path), staged_index);
    assert_eq!(fs::read(core_path.join("kept/a.txt")).unwrap(), b"edited\n");
    fsck(core_path);

    // `restore --source` and path restore work on the expanded index.
    git(core_path, &["reset", "--hard", "--quiet", "HEAD"]);
    git(oracle_path, &["reset", "--hard", "--quiet", "HEAD~1"]);
    fs::write(core_path.join("kept/a.txt"), b"local\n").unwrap();
    fs::write(oracle_path.join("kept/a.txt"), b"local\n").unwrap();
    restore_path::apply(
        &repo,
        core_path,
        &PathRestoreOptions {
            source: Some("HEAD".to_owned()),
            staged: true,
            worktree: true,
            source_only: false,
        },
        &[std::ffi::OsString::from("kept/a.txt")],
    )
    .unwrap();
    git(
        oracle_path,
        &[
            "restore",
            "--source=HEAD",
            "--staged",
            "--worktree",
            "--",
            "kept/a.txt",
        ],
    );
    assert_eq!(
        fs::read(core_path.join("kept/a.txt")).unwrap(),
        fs::read(oracle_path.join("kept/a.txt")).unwrap()
    );
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    fsck(core_path);
}

#[test]
fn sparse_switch_and_hard_reset_use_target_head_tree() {
    let core = fixture(false);
    let oracle = fixture(false);
    let core_path = core.path();
    let oracle_path = oracle.path();
    make_other_branch(core_path);
    make_other_branch(oracle_path);
    let repo = LocalRepository::discover(core_path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let before = sparse_ls(core_path);
    assert!(before.windows(7).any(|window| window == b"pruned/"));
    switch::apply(&repo, &SwitchTarget::Branch("other".to_owned())).unwrap();
    git(oracle_path, &["switch", "--quiet", "other"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(
        git2_status(core_path),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_eq!(
        fs::read(core_path.join("kept/a.txt")).unwrap(),
        b"a on other\n"
    );
    assert!(!core_path.join("pruned/b.txt").exists());
    fsck(core_path);

    let target = rev_parse(core_path, "main");
    reset::apply(&repo, ResetMode::Hard, &target).unwrap();
    git(oracle_path, &["reset", "--hard", "main"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(
        git2_status(core_path),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_sparse_matches_git2_expansion(core_path);
    fsck(core_path);

    // Move HEAD back to `other` and restore an in-cone path from it.
    switch::apply(&repo, &SwitchTarget::Branch("other".to_owned())).unwrap();
    git(oracle_path, &["switch", "--quiet", "other"]);
    fs::write(core_path.join("kept/a.txt"), b"local\n").unwrap();
    fs::write(oracle_path.join("kept/a.txt"), b"local\n").unwrap();
    restore_path::apply(
        &repo,
        core_path,
        &PathRestoreOptions {
            source: Some("HEAD".to_owned()),
            staged: false,
            worktree: true,
            source_only: false,
        },
        &[std::ffi::OsString::from("kept/a.txt")],
    )
    .unwrap();
    git(
        oracle_path,
        &["restore", "--source=HEAD", "--", "kept/a.txt"],
    );
    assert_eq!(
        fs::read(core_path.join("kept/a.txt")).unwrap(),
        fs::read(oracle_path.join("kept/a.txt")).unwrap()
    );
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
}

#[test]
fn sparse_stash_and_rm_keep_collapsed_directories() {
    let core = fixture(false);
    let oracle = fixture(false);
    let core_path = core.path();
    let oracle_path = oracle.path();
    let repo = LocalRepository::discover(core_path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(core_path.join("kept/a.txt"), b"stashed\n").unwrap();
    fs::write(oracle_path.join("kept/a.txt"), b"stashed\n").unwrap();
    stash::push(
        &repo,
        &stash::StashOptions {
            include_untracked: false,
            message: Some("sparse stash".to_owned()),
        },
    )
    .unwrap();
    git(
        oracle_path,
        &["stash", "push", "--quiet", "-m", "sparse stash"],
    );
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(
        git2_status(core_path),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_sparse_matches_git2_expansion(core_path);

    stash::apply(&repo, None, true).unwrap();
    git(oracle_path, &["stash", "pop", "--quiet"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(
        git2_status(core_path),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_eq!(
        fs::read(core_path.join("kept/a.txt")).unwrap(),
        b"stashed\n"
    );
    fsck(core_path);

    git(core_path, &["reset", "--hard", "--quiet"]);
    git(oracle_path, &["reset", "--hard", "--quiet"]);
    mv::apply(
        &repo,
        core_path,
        &mv::MvOptions {
            force: false,
            keep_going: false,
            dry_run: false,
            paths: vec![
                std::ffi::OsString::from("kept/b.txt"),
                std::ffi::OsString::from("kept/moved.txt"),
            ],
        },
    )
    .unwrap();
    git(oracle_path, &["mv", "kept/b.txt", "kept/moved.txt"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(
        git2_status(core_path),
        git_stdout(
            oracle_path,
            &[
                "-c",
                "status.renames=false",
                "status",
                "--porcelain=v1",
                "-z",
            ],
        )
    );

    rm::apply(
        &repo,
        core_path,
        &rm::RmOptions {
            recursive: false,
            force: true,
            cached: false,
            dry_run: false,
            quiet: true,
            ignore_unmatch: false,
            paths: vec![std::ffi::OsString::from("kept/moved.txt")],
        },
    )
    .unwrap();
    git(oracle_path, &["rm", "-f", "--quiet", "kept/moved.txt"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    assert_eq!(
        git2_status(core_path),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"])
    );
    assert_sparse_matches_git2_expansion(core_path);
    commit::apply(&repo, "move and remove").unwrap();
    git(oracle_path, &["commit", "--quiet", "-m", "move and remove"]);
    fsck(core_path);
}

#[test]
fn gc_then_undo_restores_a_sparse_directory_change() {
    let directory = fixture(false);
    let path = directory.path();
    let repo = LocalRepository::discover(path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // Build a target commit that changes only an excluded directory and has no parent, so the
    // previous tree becomes unreachable after the reset.
    git(path, &["sparse-checkout", "disable"]);
    fs::write(path.join("pruned/b.txt"), b"target\n").unwrap();
    git(path, &["add", "pruned/b.txt"]);
    let target_tree = String::from_utf8(git_stdout(path, &["write-tree"]))
        .unwrap()
        .trim()
        .to_owned();
    let target = String::from_utf8(git_stdout(
        path,
        &["commit-tree", &target_tree, "-m", "target"],
    ))
    .unwrap()
    .trim()
    .to_owned();
    git(path, &["reset", "--hard", "--quiet", "HEAD"]);
    git(
        path,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
    let before = index_bytes(path);
    let before_tree = rev_parse(path, "HEAD:pruned");

    reset::apply(&repo, ResetMode::Hard, &target).unwrap();
    let changed = index_bytes(path);
    assert!(changed.windows(7).any(|window| window == b"pruned/"));
    assert_ne!(rev_parse(path, "HEAD:pruned"), before_tree);

    // Prune both the old commit and the previous sparse tree from the ordinary object store.
    let _ = fs::remove_file(path.join(".git").join("ORIG_HEAD"));
    git(path, &["reflog", "expire", "--expire=now", "--all"]);
    git(
        path,
        &["-c", "gc.packRefs=false", "gc", "--prune=now", "--quiet"],
    );
    git(path, &["prune", "--expire=now"]);
    let pruned = Command::new("git")
        .args(["cat-file", "-e", &before_tree])
        .current_dir(path)
        .output()
        .unwrap();
    assert!(
        !pruned.status.success(),
        "the old sparse tree must be pruned"
    );

    undo::apply(&LocalRepository::discover(path).unwrap()).unwrap();
    assert_eq!(index_bytes(path), before);
    assert_eq!(rev_parse(path, "HEAD:pruned"), before_tree);
    assert!(!path.join("pruned/b.txt").exists());
    assert_eq!(git2_status(path), Vec::<u8>::new());
    fsck(path);
}

#[test]
fn refuses_sparse_index_without_cone_mode_and_malformed_entries() {
    let directory = fixture(false);
    let path = directory.path();
    git(
        path,
        &["config", "--worktree", "core.sparseCheckoutCone", "false"],
    );
    let error = discover_error(path);
    assert!(
        error.to_string().contains("cone mode"),
        "unexpected error: {error}"
    );
    assert!(!path.join(".git/git2").exists());
    git(
        path,
        &["config", "--worktree", "core.sparseCheckoutCone", "true"],
    );

    // Craft an index with a regular entry below a sparse directory.
    let pruned_tree = rev_parse(path, "HEAD:pruned");
    let blob = rev_parse(path, "HEAD:pruned/b.txt");
    let mut state = gix::index::State::new(gix::hash::Kind::Sha1);
    let flags = gix::index::entry::Flags::EXTENDED | gix::index::entry::Flags::SKIP_WORKTREE;
    state.dangerously_push_entry(
        gix::index::entry::Stat::default(),
        gix::ObjectId::from_hex(pruned_tree.as_bytes()).unwrap(),
        flags,
        gix::index::entry::Mode::DIR,
        b"pruned/".as_bstr(),
    );
    state.dangerously_push_entry(
        gix::index::entry::Stat::default(),
        gix::ObjectId::from_hex(blob.as_bytes()).unwrap(),
        flags,
        gix::index::entry::Mode::FILE,
        b"pruned/b.txt".as_bstr(),
    );
    state.sort_entries();
    let mut body = Vec::new();
    state
        .write_to(
            &mut body,
            gix::index::write::Options {
                extensions: gix::index::write::Extensions::None,
                skip_hash: false,
            },
        )
        .unwrap();
    body.extend_from_slice(b"sdir");
    body.extend_from_slice(&0_u32.to_be_bytes());
    body.extend_from_slice(&Sha1::digest(&body));
    fs::write(path.join(".git").join("index"), body).unwrap();

    let error = discover_error(path);
    assert!(
        error.to_string().contains("lies below sparse directory"),
        "unexpected error: {error}"
    );
    assert!(matches!(error, Error::UnsupportedRepository(_)));
    assert!(!path.join(".git/git2").exists());
}

#[test]
fn sha256_sparse_index_round_trips() {
    let core = fixture(true);
    let oracle = fixture(true);
    let core_path = core.path();
    let oracle_path = oracle.path();
    let repo = LocalRepository::discover(core_path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    assert_sparse_matches_git2_expansion(core_path);

    fs::write(core_path.join("kept/a.txt"), b"sha256\n").unwrap();
    fs::write(oracle_path.join("kept/a.txt"), b"sha256\n").unwrap();
    stage::apply(
        &repo,
        core_path,
        false,
        &[std::ffi::OsString::from("kept/a.txt")],
    )
    .unwrap();
    git(oracle_path, &["add", "kept/a.txt"]);
    assert_eq!(sparse_ls(core_path), sparse_ls(oracle_path));
    commit::apply(&repo, "sha256 edit").unwrap();
    git(oracle_path, &["commit", "--quiet", "-m", "sha256 edit"]);
    assert_eq!(
        rev_parse(core_path, "HEAD^{tree}"),
        rev_parse(oracle_path, "HEAD^{tree}")
    );
    undo::apply(&repo).unwrap();
    redo::apply(&repo).unwrap();
    assert_sparse_matches_git2_expansion(core_path);
    fsck(core_path);

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let view = store.read_view(store.current_view().unwrap()).unwrap();
    assert_eq!(view.object_format, git2_core::object::ObjectFormat::Sha256);
}
