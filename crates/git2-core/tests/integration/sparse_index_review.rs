//! Permanent regressions for sparse-index review findings (R4).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use bstr::BStr;
use sha1::{Digest, Sha1};

use git2_core::commit;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::reset::{self, ResetMode};
use git2_core::stage;
use git2_core::switch::{self, SwitchTarget};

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
        // Pin commit timestamps so twin fixtures get identical commit IDs even when the two
        // repositories are created on opposite sides of a one-second clock tick.
        .env("GIT_AUTHOR_DATE", "1700000100 +0200")
        .env("GIT_COMMITTER_DATE", "1700000200 -0500")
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

fn sparse_ls(directory: &Path) -> Vec<u8> {
    git_stdout(directory, &["ls-files", "--sparse", "--stage", "-z"])
}

fn write_state(path: &Path, state: &mut gix::index::State, sdir: bool) {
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
    if sdir {
        body.extend_from_slice(b"sdir");
        body.extend_from_slice(&0_u32.to_be_bytes());
    }
    body.extend_from_slice(&Sha1::digest(&body));
    fs::write(path.join(".git").join("index"), body).unwrap();
}

fn push_entry(
    state: &mut gix::index::State,
    oid: &str,
    mode: gix::index::entry::Mode,
    path: &[u8],
    flags: gix::index::entry::Flags,
) {
    state.dangerously_push_entry(
        gix::index::entry::Stat::default(),
        gix::ObjectId::from_hex(oid.as_bytes()).unwrap(),
        flags,
        mode,
        BStr::new(path),
    );
}

/// A sparse index must never collapse a directory that is inside the sparse-checkout cone.
/// Git's own `index.sparse` machinery never produces such an entry, and git2 refuses to open
/// one, so writing it makes the repository unusable to every later git2 command.
#[test]
fn review_reset_does_not_collapse_an_in_cone_directory() {
    let directory = fixture(false);
    let path = directory.path();
    let repo = LocalRepository::discover(path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // A skip-worktree bit on an in-cone path is unusual but legal; it is not permission to
    // collapse the directory, because the directory remains part of the checkout cone.
    git(
        path,
        &[
            "update-index",
            "--skip-worktree",
            "kept/a.txt",
            "kept/b.txt",
        ],
    );
    let head = rev_parse(path, "HEAD");
    reset::apply(&repo, ResetMode::Mixed, &head).unwrap();

    let reopened = LocalRepository::discover(path);
    assert!(
        reopened.is_ok(),
        "git2 wrote an index it then refuses to open: {:?}\nindex: {}",
        reopened.err(),
        String::from_utf8_lossy(&sparse_ls(path))
    );
}

/// Version 2/3/4 sparse indexes require the `sdir` extension. A crafted index with a
/// well-formed `040000` entry but no `sdir` marker is malformed and must be refused before
/// any command runs; instead git2 accepts it and does not expand the directory.
#[test]
fn review_sparse_directory_without_sdir_extension_is_refused() {
    let directory = fixture(false);
    let path = directory.path();
    let pruned_tree = rev_parse(path, "HEAD:pruned");
    let kept = rev_parse(path, "HEAD:kept/a.txt");
    let root = rev_parse(path, "HEAD:root.txt");
    let flags = gix::index::entry::Flags::EXTENDED | gix::index::entry::Flags::SKIP_WORKTREE;
    let mut state = gix::index::State::new(gix::hash::Kind::Sha1);
    push_entry(
        &mut state,
        &kept,
        gix::index::entry::Mode::FILE,
        b"kept/a.txt",
        gix::index::entry::Flags::empty(),
    );
    push_entry(
        &mut state,
        &pruned_tree,
        gix::index::entry::Mode::DIR,
        b"pruned/",
        flags,
    );
    push_entry(
        &mut state,
        &root,
        gix::index::entry::Mode::FILE,
        b"root.txt",
        gix::index::entry::Flags::empty(),
    );
    state.sort_entries();
    write_state(path, &mut state, false);

    match LocalRepository::discover(path) {
        Err(error) => assert!(
            error.to_string().to_lowercase().contains("sparse")
                || error.to_string().to_lowercase().contains("sdir"),
            "unexpected refusal: {error}"
        ),
        Ok(repo) => {
            let status = repo.status().unwrap().porcelain_v1(true);
            panic!(
                "malformed sparse index without sdir extension was accepted; status={:?}",
                String::from_utf8_lossy(&status)
            );
        }
    }
}

/// Two sparse-directory entries where one is a prefix of the other are malformed: expanding
/// both emits duplicate paths. Git never writes nested `sdir` entries, so discovery must
/// refuse the index instead of feeding duplicates to later commands.
#[test]
fn review_nested_sparse_directory_entries_are_refused() {
    let directory = fixture(false);
    let path = directory.path();
    let pruned_tree = rev_parse(path, "HEAD:pruned");
    let sub_tree = rev_parse(path, "HEAD:pruned/sub");
    let kept = rev_parse(path, "HEAD:kept/a.txt");
    let root = rev_parse(path, "HEAD:root.txt");
    let flags = gix::index::entry::Flags::EXTENDED | gix::index::entry::Flags::SKIP_WORKTREE;
    let mut state = gix::index::State::new(gix::hash::Kind::Sha1);
    push_entry(
        &mut state,
        &kept,
        gix::index::entry::Mode::FILE,
        b"kept/a.txt",
        gix::index::entry::Flags::empty(),
    );
    push_entry(
        &mut state,
        &pruned_tree,
        gix::index::entry::Mode::DIR,
        b"pruned/",
        flags,
    );
    push_entry(
        &mut state,
        &sub_tree,
        gix::index::entry::Mode::DIR,
        b"pruned/sub/",
        flags,
    );
    push_entry(
        &mut state,
        &root,
        gix::index::entry::Mode::FILE,
        b"root.txt",
        gix::index::entry::Flags::empty(),
    );
    state.sort_entries();
    write_state(path, &mut state, true);

    match LocalRepository::discover(path) {
        Err(_) => {}
        Ok(repo) => {
            let status = repo.status().unwrap().porcelain_v1(true);
            panic!(
                "nested sparse-directory entries were accepted; status={:?}",
                String::from_utf8_lossy(&status)
            );
        }
    }
}

/// Git refuses to collapse a directory that contains a gitlink. git2's collapse treats the
/// gitlink like any other entry and emits `sub/`, an index shape Git never writes.
#[test]
fn review_collapse_does_not_collapse_a_directory_with_a_gitlink() {
    let oracle = fixture(false);
    let core = fixture(false);
    for directory in [oracle.path(), core.path()] {
        // Add a gitlink inside the excluded `pruned` directory.
        let head = rev_parse(directory, "HEAD");
        git(
            directory,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},pruned/mod"),
            ],
        );
        git(directory, &["commit", "--quiet", "-m", "gitlink"]);
        git(
            directory,
            &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
        );
    }
    let core_path = core.path();
    let oracle_path = oracle.path();
    let repo = LocalRepository::discover(core_path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(core_path.join("kept/a.txt"), b"edited\n").unwrap();
    fs::write(oracle_path.join("kept/a.txt"), b"edited\n").unwrap();
    stage::apply(
        &repo,
        core_path,
        false,
        &[std::ffi::OsString::from("kept/a.txt")],
    )
    .unwrap();
    git(oracle_path, &["add", "kept/a.txt"]);

    assert_eq!(
        sparse_ls(core_path),
        sparse_ls(oracle_path),
        "git2 collapsed a directory that Git keeps un-collapsed because it contains a gitlink"
    );
}

/// `git status` reports a materialized modification to a tracked path outside the cone even
/// while the index is sparse. git2's worktree scan treats the skip-worktree bit as authoritative
/// and reports the tree clean.
#[test]
fn review_status_reports_modified_files_in_an_excluded_directory() {
    let oracle = fixture(false);
    let core = fixture(false);
    let core_path = core.path();
    let oracle_path = oracle.path();
    let repo = LocalRepository::discover(core_path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for directory in [core_path, oracle_path] {
        fs::create_dir_all(directory.join("pruned")).unwrap();
        fs::write(directory.join("pruned/b.txt"), b"modified\n").unwrap();
    }

    assert_eq!(
        repo.status().unwrap().porcelain_v1(true),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"]),
        "git2 status must report modifications outside the sparse cone"
    );
}

/// `git clean -fd` removes untracked directories everywhere in the worktree, including under
/// excluded sparse directories. git2's scan never sees them, so it silently leaves them behind.
#[test]
fn review_clean_removes_untracked_entries_under_an_excluded_directory() {
    let directory = fixture(false);
    let path = directory.path();
    let repo = LocalRepository::discover(path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::create_dir_all(path.join("pruned/extra")).unwrap();
    fs::write(path.join("pruned/extra/u.txt"), b"u\n").unwrap();

    git2_core::clean::apply(
        &repo,
        path,
        &git2_core::clean::CleanOptions {
            dry_run: false,
            force: true,
            dirs: true,
            paths: Vec::new(),
        },
    )
    .unwrap();

    assert!(
        !path.join("pruned/extra").exists(),
        "git2 clean left the untracked directory pruned/extra that Git removes"
    );
}

/// `git status` reports untracked files under an excluded directory even while the index is
/// sparse. git2 expands the index but its dirwalk drops them.
#[test]
fn review_status_reports_untracked_files_in_an_excluded_directory() {
    let oracle = fixture(false);
    let core = fixture(false);
    let core_path = core.path();
    let oracle_path = oracle.path();
    let repo = LocalRepository::discover(core_path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    for directory in [core_path, oracle_path] {
        fs::create_dir_all(directory.join("pruned/extra")).unwrap();
        fs::write(directory.join("pruned/extra/u.txt"), b"u\n").unwrap();
    }

    assert_eq!(
        repo.status().unwrap().porcelain_v1(true),
        git_stdout(oracle_path, &["status", "--porcelain=v1", "-z"]),
        "git2 status must report untracked files outside the sparse cone"
    );
    let _ = sparse_ls(core_path);
}

/// Git keeps operating when `info/sparse-checkout` is empty even though a sparse index is
/// still present; lacking a pattern is not a reason to refuse the repository.
#[test]
fn review_empty_sparse_checkout_file_keeps_sparse_index_usable() {
    let oracle = fixture(false);
    let core = fixture(false);
    for directory in [oracle.path(), core.path()] {
        fs::write(directory.join(".git/info/sparse-checkout"), b"").unwrap();
    }
    let repo = LocalRepository::discover(core.path()).expect("empty patterns must not refuse");
    assert_eq!(
        repo.status().unwrap().porcelain_v1(true),
        git_stdout(oracle.path(), &["status", "--porcelain=v1", "-z"])
    );
    assert!(
        sparse_ls(core.path())
            .split(|byte| *byte == 0)
            .any(|record| record.starts_with(b"040000 ")),
        "the existing sparse index should remain usable"
    );
}

fn file_replacing_excluded_directory(directory: &Path) {
    git(directory, &["sparse-checkout", "disable"]);
    git(directory, &["checkout", "--quiet", "-b", "file"]);
    git(directory, &["rm", "-r", "-q", "pruned"]);
    fs::write(directory.join("pruned"), b"replacement\n").unwrap();
    git(directory, &["add", "pruned"]);
    git(
        directory,
        &["commit", "--quiet", "-m", "file replaces directory"],
    );
    git(directory, &["checkout", "--quiet", "main"]);
    git(
        directory,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
}

/// When a file replaces a directory that sparse-checkout excludes, Git keeps the new file
/// skip-worktree and does not materialize it. Both `switch` and `reset --hard` must agree.
#[test]
fn review_file_replacing_excluded_directory_stays_skip_worktree_on_switch() {
    let oracle = fixture(false);
    let core = fixture(false);
    for directory in [oracle.path(), core.path()] {
        file_replacing_excluded_directory(directory);
    }
    let repo = LocalRepository::discover(core.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    switch::apply(&repo, &SwitchTarget::Branch("file".to_owned())).unwrap();
    git(oracle.path(), &["switch", "--quiet", "file"]);

    assert_eq!(sparse_ls(core.path()), sparse_ls(oracle.path()));
    assert_eq!(
        repo.status().unwrap().porcelain_v1(true),
        git_stdout(oracle.path(), &["status", "--porcelain=v1", "-z"])
    );
    assert!(!core.path().join("pruned").exists());
    assert!(!oracle.path().join("pruned").exists());
}

#[test]
fn review_file_replacing_excluded_directory_stays_skip_worktree_on_reset() {
    let oracle = fixture(false);
    let core = fixture(false);
    for directory in [oracle.path(), core.path()] {
        file_replacing_excluded_directory(directory);
    }
    let repo = LocalRepository::discover(core.path()).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let target = rev_parse(core.path(), "file");
    reset::apply(&repo, ResetMode::Hard, &target).unwrap();
    git(oracle.path(), &["reset", "--hard", "--quiet", "file"]);

    assert_eq!(sparse_ls(core.path()), sparse_ls(oracle.path()));
    assert_eq!(
        repo.status().unwrap().porcelain_v1(true),
        git_stdout(oracle.path(), &["status", "--porcelain=v1", "-z"])
    );
    assert!(!core.path().join("pruned").exists());
    assert!(!oracle.path().join("pruned").exists());
}

/// Sparse-index writes must stay proportional to the populated cone, not to all of `HEAD`.
/// A small cone with ~20k excluded files still has to complete status, add, and commit in a
/// practical amount of time; the bound is deliberately generous to avoid timing flakes.
#[test]
fn review_sparse_index_scale_with_large_head() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path();
    git(path, &["init", "--quiet", "-b", "main"]);
    git(path, &["config", "user.name", "Test User"]);
    git(path, &["config", "user.email", "test@example.invalid"]);
    fs::create_dir_all(path.join("kept")).unwrap();
    fs::write(path.join("kept/a.txt"), b"a\n").unwrap();
    fs::write(path.join("root.txt"), b"root\n").unwrap();
    for dir in 0..100 {
        let dir = path.join("pruned").join(format!("d{dir:03}"));
        fs::create_dir_all(&dir).unwrap();
        for file in 0..200 {
            fs::write(dir.join(format!("f{file:03}.txt")), b"excluded\n").unwrap();
        }
    }
    git(path, &["add", "."]);
    git(path, &["commit", "--quiet", "-m", "large base"]);
    git(
        path,
        &["sparse-checkout", "set", "--cone", "--sparse-index", "kept"],
    );
    let repo = LocalRepository::discover(path).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    let bound = Duration::from_secs(20);
    let started = Instant::now();
    let status = repo.status().unwrap();
    assert!(status.is_clean());
    assert!(
        started.elapsed() < bound,
        "status took {:?}",
        started.elapsed()
    );

    fs::write(path.join("kept/a.txt"), b"edited\n").unwrap();
    let started = Instant::now();
    stage::apply(
        &repo,
        path,
        false,
        &[std::ffi::OsString::from("kept/a.txt")],
    )
    .unwrap();
    assert!(
        started.elapsed() < bound,
        "add took {:?}",
        started.elapsed()
    );

    let started = Instant::now();
    commit::apply(&repo, "large edit").unwrap();
    assert!(
        started.elapsed() < bound,
        "commit took {:?}",
        started.elapsed()
    );
    assert!(
        sparse_ls(path)
            .split(|byte| *byte == 0)
            .any(|record| record.starts_with(b"040000 "))
    );
}
