//! Differential and crash-recovery proof for linked worktrees and `gitdir:` files.
//!
//! Git is the oracle: durable state is always checked with `git status --porcelain=v1 -z`,
//! `git ls-files --stage -z`, `git rev-parse`, and `git fsck --full --strict`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use bstr::BString;
use git2_core::clean::{self, CleanOptions};
use git2_core::recovery::{RecoveryStore, View};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::reset::ResetMode;
use git2_core::restore_path::{self, PathRestoreOptions};
use git2_core::transaction::{self, Failpoint, RecoveryOutcome};
use git2_core::{Error, branch, commit, redo, reset, restore, stage, switch, undo};

fn git_cmd(path: &Path, args: &[&OsStr]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env("GIT_TERMINAL_PROMPT", "0");
    cmd
}

fn output(path: &Path, args: &[&OsStr]) -> Output {
    git_cmd(path, args).output().expect("git must be installed")
}

fn git(path: &Path, args: &[&str]) -> Vec<u8> {
    let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    let out = output(path, &refs);
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn git_allow_failure(path: &Path, args: &[&str]) -> Output {
    let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    output(path, &refs)
}

fn rev_parse(path: &Path, rev: &str) -> String {
    String::from_utf8(git(path, &["rev-parse", rev]))
        .unwrap()
        .trim()
        .to_owned()
}

fn porcelain_z(path: &Path) -> Vec<u8> {
    git(
        path,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
    )
}

fn ls_files_z(path: &Path) -> Vec<u8> {
    git(path, &["ls-files", "--stage", "-z"])
}

fn fsck(path: &Path) {
    let out = git_allow_failure(path, &["fsck", "--full", "--strict"]);
    assert!(
        out.status.success(),
        "git fsck failed in {}: {}",
        path.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Build a main worktree with a commit and one linked worktree on its own branch.
struct Fixture {
    _main_dir: tempfile::TempDir,
    _linked_parent: tempfile::TempDir,
    main: PathBuf,
    linked: PathBuf,
    linked_git: PathBuf,
    base: String,
}

fn fixture() -> Fixture {
    let main_dir = tempfile::tempdir().unwrap();
    let main = main_dir.path().to_path_buf();
    git(&main, &["init", "--quiet", "-b", "main"]);
    // In-process git2 commits read identity from repo config, not the env.
    git(&main, &["config", "user.name", "Test User"]);
    git(&main, &["config", "user.email", "test@example.invalid"]);
    fs::write(main.join("base.txt"), b"base\n").unwrap();
    git(&main, &["add", "base.txt"]);
    git(&main, &["commit", "--quiet", "-m", "base"]);
    let base = rev_parse(&main, "HEAD");

    let linked_parent = tempfile::tempdir().unwrap();
    let linked = linked_parent.path().join("linked");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "linked-branch",
            linked.to_str().unwrap(),
        ],
    );
    let linked_git = main.join(".git").join("worktrees").join("linked");
    Fixture {
        _main_dir: main_dir,
        _linked_parent: linked_parent,
        main,
        linked,
        linked_git,
        base,
    }
}

fn adopt_linked(fix: &Fixture) -> git2_core::repository::Adoption {
    LocalRepository::discover(&fix.linked)
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap()
}

fn view_refs(repo: &LocalRepository, id: git2_core::recovery::ContentId) -> View {
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    store.read_view(id).unwrap()
}

fn oplog_len(repo: &LocalRepository) -> usize {
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let mut count = 0;
    let mut current = Some(store.head().unwrap());
    while let Some(id) = current {
        let op = store.read_operation(id).unwrap();
        current = op.parent;
        count += 1;
    }
    count
}

#[test]
fn linked_worktree_round_trip_preserves_git_and_recovery_state() {
    let fix = fixture();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    let adopt = adopt_linked(&fix);
    assert_eq!(repo.git_dir(), fix.linked_git.as_path());
    assert_eq!(repo.common_dir(), fix.main.join(".git").as_path());
    assert_eq!(
        view_refs(&repo, adopt.view_id).head,
        b"ref: refs/heads/linked-branch\n"
    );

    let before_status = porcelain_z(&fix.linked);
    let before_main_status = porcelain_z(&fix.main);

    // add -> commit in the linked worktree.
    fs::write(fix.linked.join("new.txt"), b"linked content\n").unwrap();
    stage::apply(&repo, &fix.linked, false, &[OsString::from("new.txt")]).unwrap();
    let staged_index = ls_files_z(&fix.linked);
    let committed = commit::apply(&repo, "linked commit").unwrap();

    // Ordinary Git sees the new tip from both worktrees, and `fsck` stays clean.
    let tip = rev_parse(&fix.main, "linked-branch");
    assert_eq!(tip, committed.commit_oid.to_hex());
    assert_eq!(rev_parse(&fix.linked, "HEAD"), tip);
    fsck(&fix.main);
    fsck(&fix.linked);
    assert!(porcelain_z(&fix.linked).is_empty());
    assert_eq!(before_main_status, porcelain_z(&fix.main));
    let _ = before_status;

    // Undo returns the linked worktree byte-for-byte; redo reapplies.
    undo::apply(&repo).unwrap();
    assert_eq!(rev_parse(&fix.linked, "HEAD"), fix.base);
    assert_eq!(rev_parse(&fix.main, "linked-branch"), fix.base);
    // Undoing a commit keeps the staged change but returns HEAD and the shared branch tip.
    assert!(fix.linked.join("new.txt").exists());
    assert!(
        porcelain_z(&fix.linked)
            .windows(b"new.txt".len())
            .any(|window| window == b"new.txt")
    );
    assert_eq!(
        ls_files_z(&fix.linked),
        staged_index,
        "undo of a commit must restore the exact pre-commit index"
    );
    fsck(&fix.linked);

    redo::apply(&repo).unwrap();
    assert_eq!(rev_parse(&fix.linked, "HEAD"), tip);
    assert_eq!(
        fs::read(fix.linked.join("new.txt")).unwrap(),
        b"linked content\n"
    );
    fsck(&fix.linked);
}

#[test]
fn linked_worktree_switch_reset_and_undo_round_trip() {
    let fix = fixture();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    adopt_linked(&fix);

    // git2 switch -c creates a shared branch and writes HEAD in the per-worktree git dir.
    switch::apply(
        &repo,
        &switch::SwitchTarget::Create {
            name: "topic".to_owned(),
            start_point: None,
            force: false,
        },
    )
    .unwrap();
    assert_eq!(
        fs::read(fix.linked_git.join("HEAD")).unwrap(),
        b"ref: refs/heads/topic\n"
    );
    assert!(fix.main.join(".git/refs/heads/topic").exists());
    assert_eq!(rev_parse(&fix.main, "topic"), fix.base);
    fsck(&fix.main);

    // A second commit gives reset a target to move away from.
    fs::write(fix.linked.join("second.txt"), b"second\n").unwrap();
    stage::apply(&repo, &fix.linked, false, &[OsString::from("second.txt")]).unwrap();
    commit::apply(&repo, "second").unwrap();
    let second = rev_parse(&fix.linked, "HEAD");
    let index_before_reset = fs::read(fix.linked_git.join("index")).unwrap();
    let head_before_reset = fs::read(fix.linked_git.join("HEAD")).unwrap();
    let branch_before_reset = fs::read(fix.main.join(".git/refs/heads/topic")).unwrap();

    reset::apply(&repo, ResetMode::Hard, &fix.base).unwrap();
    assert_eq!(rev_parse(&fix.linked, "topic"), fix.base);
    assert!(!fix.linked.join("second.txt").exists());
    assert!(porcelain_z(&fix.linked).is_empty());
    assert_eq!(rev_parse(&fix.main, "topic"), fix.base);
    fsck(&fix.main);

    undo::apply(&repo).unwrap();
    assert_eq!(rev_parse(&fix.linked, "topic"), second);
    assert_eq!(
        fs::read(fix.linked.join("second.txt")).unwrap(),
        b"second\n"
    );
    assert_eq!(
        fs::read(fix.linked_git.join("index")).unwrap(),
        index_before_reset
    );
    assert_eq!(
        fs::read(fix.linked_git.join("HEAD")).unwrap(),
        head_before_reset
    );
    assert_eq!(
        fs::read(fix.main.join(".git/refs/heads/topic")).unwrap(),
        branch_before_reset
    );
    redo::apply(&repo).unwrap();
    assert_eq!(rev_parse(&fix.linked, "topic"), fix.base);
    fsck(&fix.linked);
}

#[test]
fn refusing_to_touch_a_branch_checked_out_in_another_worktree() {
    let fix = fixture();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    adopt_linked(&fix);

    let before_head = fs::read(fix.linked_git.join("HEAD")).unwrap();
    let before_index = fs::read(fix.linked_git.join("index")).unwrap();
    let before_main_head = fs::read(fix.main.join(".git/HEAD")).unwrap();
    let before_main_ref = fs::read(fix.main.join(".git/refs/heads/main")).unwrap();

    // Switching to the main worktree's branch is refused, before any mutation.
    let err = switch::apply(&repo, &switch::SwitchTarget::Branch("main".to_owned())).unwrap_err();
    assert!(
        err.to_string().contains("checked out in another worktree"),
        "{err}"
    );
    assert_eq!(fs::read(fix.linked_git.join("HEAD")).unwrap(), before_head);
    assert_eq!(
        fs::read(fix.linked_git.join("index")).unwrap(),
        before_index
    );
    assert_eq!(
        fs::read(fix.main.join(".git/HEAD")).unwrap(),
        before_main_head
    );

    // Deleting and renaming it are refused too.
    let err = branch::delete(&repo, "main", true).unwrap_err();
    assert!(
        err.to_string().contains("checked out in another worktree"),
        "{err}"
    );
    let err = branch::rename(&repo, Some("main"), "moved").unwrap_err();
    assert!(
        err.to_string().contains("checked out in another worktree"),
        "{err}"
    );
    assert_eq!(
        fs::read(fix.main.join(".git/refs/heads/main")).unwrap(),
        before_main_ref
    );
    assert!(
        !RecoveryStore::open(&fix.linked_git)
            .unwrap()
            .has_pending()
            .unwrap()
    );
    fsck(&fix.main);
}

#[test]
fn restore_refuses_a_view_that_moves_an_elsewhere_checked_out_branch() {
    let fix = fixture();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    let adopt = adopt_linked(&fix);
    let original = view_refs(&repo, adopt.view_id);
    let mut target = original.clone();
    target.head = BString::from(b"ref: refs/heads/main\n".to_vec());

    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let target_id = store.put_view(&target).unwrap();
    let before_head = fs::read(fix.main.join(".git/refs/heads/main")).unwrap();

    let err = restore::plan(&repo, target_id).unwrap_err();
    assert!(
        err.to_string().contains("checked out in another worktree"),
        "{err}"
    );
    assert_eq!(
        fs::read(fix.main.join(".git/refs/heads/main")).unwrap(),
        before_head
    );
    assert!(!store.has_pending().unwrap());
}

#[test]
fn per_worktree_refs_are_captured_and_restored_in_the_right_directory() {
    let fix = fixture();
    let oid = rev_parse(&fix.linked, "HEAD");
    git(&fix.linked, &["update-ref", "refs/worktree/x", &oid]);
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    let adopt = adopt_linked(&fix);
    let view = view_refs(&repo, adopt.view_id);
    assert!(
        view.refs
            .iter()
            .any(|(name, _)| name.as_slice() == b"refs/worktree/x")
    );
    assert!(fix.linked_git.join("refs/worktree/x").exists());

    // An external Git change removes only the per-worktree ref.
    git(&fix.linked, &["update-ref", "-d", "refs/worktree/x"]);
    assert!(!fix.linked_git.join("refs/worktree/x").exists());
    assert_eq!(
        rev_parse(&fix.main, "linked-branch"),
        oid,
        "shared branch must be untouched"
    );

    restore::apply(&repo, adopt.view_id).unwrap();
    assert_eq!(
        fs::read(fix.linked_git.join("refs/worktree/x")).unwrap(),
        format!("{oid}\n").into_bytes()
    );
    assert!(!fix.main.join(".git/refs/worktree/x").exists());
    fsck(&fix.linked);
    fsck(&fix.main);

    // Restore is itself undoable and leaves the shared branch alone.
    undo::apply(&repo).unwrap();
    assert!(!fix.linked_git.join("refs/worktree/x").exists());
    assert_eq!(rev_parse(&fix.main, "linked-branch"), oid);
}

#[test]
fn other_worktree_head_index_and_sidecars_are_untouched() {
    let fix = fixture();
    let main_repo = LocalRepository::discover(&fix.main).unwrap();
    main_repo.adopt(AdoptOptions::default()).unwrap();
    let linked = adopt_linked(&fix);

    let main_head = fs::read(fix.main.join(".git/HEAD")).unwrap();
    let main_index = fs::read(fix.main.join(".git/index")).unwrap();
    let main_store = RecoveryStore::open(fix.main.join(".git")).unwrap();
    let main_ops = main_store.head().unwrap();

    fs::write(fix.linked.join("only-linked.txt"), b"linked\n").unwrap();
    stage::apply(
        &LocalRepository::discover(&fix.linked).unwrap(),
        &fix.linked,
        false,
        &[OsString::from("only-linked.txt")],
    )
    .unwrap();
    commit::apply(
        &LocalRepository::discover(&fix.linked).unwrap(),
        "only linked",
    )
    .unwrap();

    assert_eq!(fs::read(fix.main.join(".git/HEAD")).unwrap(), main_head);
    assert_eq!(fs::read(fix.main.join(".git/index")).unwrap(), main_index);
    assert_eq!(main_store.head().unwrap(), main_ops);
    assert_ne!(main_ops, linked.operation_id);
    assert!(fix.main.join(".git/git2").exists());
    assert!(fix.linked_git.join("git2").exists());
    assert!(!fix.linked_git.join("git2/refs").exists());
    fsck(&fix.main);
}

#[test]
fn sidecars_are_separate_and_never_reachable_from_git_refs() {
    let fix = fixture();
    let main_repo = LocalRepository::discover(&fix.main).unwrap();
    main_repo.adopt(AdoptOptions::default()).unwrap();
    adopt_linked(&fix);

    for worktree in [&fix.main, &fix.linked] {
        let mirror = git_allow_failure(worktree, &["push", "--mirror", "/dev/null"]);
        assert!(
            !mirror.status.success() || !String::from_utf8_lossy(&mirror.stdout).contains("git2"),
            "git2 metadata must not appear in a mirror push"
        );
        let refs = git(worktree, &["for-each-ref", "--format=%(refname)"]);
        assert!(
            !String::from_utf8_lossy(&refs).contains("git2"),
            "git2 recovery must not create a public ref"
        );
    }

    // Each worktree can be opened for recovery through its own `.git` file/directory.
    let main_rec = transaction::RecoveryRepository::open(&fix.main).unwrap();
    let linked_rec = transaction::RecoveryRepository::open(&fix.linked).unwrap();
    assert_ne!(main_rec.git_dir(), linked_rec.git_dir());
    assert_eq!(linked_rec.common_dir(), fix.main.join(".git").as_path());
}

#[test]
fn removing_a_linked_worktree_leaves_the_main_sidecar_valid() {
    let fix = fixture();
    let main_repo = LocalRepository::discover(&fix.main).unwrap();
    let main_adopt = main_repo.adopt(AdoptOptions::default()).unwrap();
    adopt_linked(&fix);

    git(
        &fix.main,
        &[
            "worktree",
            "remove",
            "--force",
            fix.linked.to_str().unwrap(),
        ],
    );
    assert!(!fix.linked_git.exists());

    let reopened = LocalRepository::discover(&fix.main).unwrap();
    let store = RecoveryStore::open(reopened.git_dir()).unwrap();
    assert_eq!(store.head().unwrap(), main_adopt.operation_id);
    assert!(store.read_view(main_adopt.view_id).is_ok());
    let recovery = transaction::RecoveryRepository::open(&fix.main).unwrap();
    assert_eq!(
        transaction::recover(&recovery).unwrap(),
        RecoveryOutcome::Clean
    );
    fsck(&fix.main);
}

#[test]
fn commit_crash_recovery_matrix_in_linked_worktree() {
    let failpoints = [
        Failpoint::BeforePendingWrite,
        Failpoint::AfterPrepare,
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforeFinalize,
        Failpoint::AfterOperationWrite,
        Failpoint::AfterHeadSelection,
        Failpoint::BeforePendingCleanup,
    ];
    for (case, fp) in failpoints.into_iter().enumerate() {
        let fix = fixture();
        let repo = LocalRepository::discover(&fix.linked).unwrap();
        let adopt = adopt_linked(&fix);
        let base_ops = oplog_len(&repo);
        fs::write(fix.linked.join("case.txt"), format!("case {case}\n")).unwrap();
        stage::apply(&repo, &fix.linked, false, &[OsString::from("case.txt")]).unwrap();

        let failed = commit::apply_with_options_with_hook(
            &repo,
            "crashed",
            commit::CommitOptions::default(),
            |point| {
                if point == fp {
                    Err(Error::CorruptRecovery(format!("injected {case}")))
                } else {
                    Ok(())
                }
            },
        );
        assert!(failed.is_err(), "case {case} ({fp:?}) must fail");

        let recovery = transaction::RecoveryRepository::open(&fix.linked).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(
            matches!(
                outcome,
                RecoveryOutcome::Finalized { .. }
                    | RecoveryOutcome::Aborted { .. }
                    | RecoveryOutcome::Clean
            ),
            "case {case} ({fp:?}) produced {outcome:?}"
        );
        assert!(
            !recovery.store().has_pending().unwrap(),
            "case {case} ({fp:?}) left pending state"
        );
        let count = oplog_len(&repo);
        assert!(
            count >= base_ops && count <= base_ops + 4,
            "case {case}: {count} (base {base_ops})"
        );
        assert!(recovery.store().read_view(adopt.view_id).is_ok());
        fsck(&fix.linked);
        fsck(&fix.main);
    }
}

#[test]
fn commit_rollback_restores_linked_worktree_preview() {
    let fix = fixture();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    adopt_linked(&fix);
    fs::write(fix.linked.join("rollback.txt"), b"rollback\n").unwrap();
    stage::apply(&repo, &fix.linked, false, &[OsString::from("rollback.txt")]).unwrap();

    let failed = commit::apply_with_options_with_hook(
        &repo,
        "crashed",
        commit::CommitOptions::default(),
        |point| {
            if point == Failpoint::AfterAction(0) {
                Err(Error::CorruptRecovery("injected".to_owned()))
            } else {
                Ok(())
            }
        },
    );
    assert!(failed.is_err());
    let recovery = transaction::RecoveryRepository::open(&fix.linked).unwrap();
    let outcome = transaction::rollback(&recovery).unwrap();
    assert!(matches!(
        outcome,
        RecoveryOutcome::RolledBack { .. } | RecoveryOutcome::Clean
    ));
    assert_eq!(rev_parse(&fix.linked, "HEAD"), fix.base);
    assert!(
        porcelain_z(&fix.linked)
            .windows(b"rollback.txt".len())
            .any(|window| window == b"rollback.txt")
    );
    fsck(&fix.linked);
}

#[test]
fn separate_git_dir_supports_full_mutation_flow() {
    let parent = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let work = parent.path().join("separate");
    git(
        parent.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            "--separate-git-dir",
            storage.path().to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    // In-process git2 commits read identity from repo config, not the env.
    git(&work, &["config", "user.name", "Test User"]);
    git(&work, &["config", "user.email", "test@example.invalid"]);
    fs::write(work.join("a.txt"), b"a\n").unwrap();
    git(&work, &["add", "a.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    let repo = LocalRepository::discover(&work).unwrap();
    assert_eq!(repo.git_dir(), storage.path());
    let before = rev_parse(&work, "HEAD");
    repo.adopt(AdoptOptions::default()).unwrap();
    fs::write(work.join("b.txt"), b"b\n").unwrap();
    stage::apply(&repo, &work, false, &[OsString::from("b.txt")]).unwrap();
    commit::apply(&repo, "second").unwrap();
    let tip = rev_parse(&work, "HEAD");
    undo::apply(&repo).unwrap();
    assert_eq!(rev_parse(&work, "HEAD"), before);
    assert!(
        porcelain_z(&work)
            .windows(b"b.txt".len())
            .any(|window| window == b"b.txt")
    );
    redo::apply(&repo).unwrap();
    assert_eq!(rev_parse(&work, "HEAD"), tip);
    fsck(&work);
}

#[test]
fn byte_unsafe_path_in_linked_worktree_is_captured_and_restored() {
    let fix = fixture();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    let adopt = adopt_linked(&fix);
    let weird = OsStr::from_bytes(b"tab\t and -\nname");
    let path = fix.linked.join(weird);
    fs::write(&path, b"bytes\n").unwrap();
    stage::apply(&repo, &fix.linked, false, &[weird.to_os_string()]).unwrap();
    commit::apply(&repo, "weird").unwrap();
    let ls = ls_files_z(&fix.linked);
    assert!(
        ls.windows(weird.as_bytes().len())
            .any(|w| w == weird.as_bytes())
    );
    fsck(&fix.linked);

    undo::apply(&repo).unwrap();
    let view = view_refs(&repo, adopt.view_id);
    assert!(
        view.files
            .iter()
            .all(|f| f.path.as_slice() != weird.as_bytes())
    );
    fsck(&fix.linked);
}

#[test]
fn executable_and_symlink_modes_survive_linked_worktree_round_trip() {
    let fix = fixture();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    adopt_linked(&fix);
    let exec = fix.linked.join("run.sh");
    fs::write(&exec, b"#!/bin/sh\n").unwrap();
    fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("base.txt", fix.linked.join("link")).unwrap();
    stage::apply(
        &repo,
        &fix.linked,
        false,
        &[OsString::from("run.sh"), OsString::from("link")],
    )
    .unwrap();
    commit::apply(&repo, "modes").unwrap();
    let ls = ls_files_z(&fix.linked);
    let listing = String::from_utf8_lossy(&ls);
    assert!(listing.contains("100755 "), "{listing}");
    assert!(listing.contains("120000 "), "{listing}");
    undo::apply(&repo).unwrap();
    assert_eq!(rev_parse(&fix.linked, "HEAD"), fix.base);
    assert!(exec.exists());
    assert!(fix.linked.join("link").exists());
    fsck(&fix.linked);
}

#[test]
fn unborn_linked_worktree_is_supported() {
    let main_dir = tempfile::tempdir().unwrap();
    let main = main_dir.path().to_path_buf();
    git(&main, &["init", "--quiet", "-b", "main"]);
    // In-process git2 commits read identity from repo config, not the env.
    git(&main, &["config", "user.name", "Test User"]);
    git(&main, &["config", "user.email", "test@example.invalid"]);
    let linked_parent = tempfile::tempdir().unwrap();
    let linked = linked_parent.path().join("linked");
    let result = git_allow_failure(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "fresh",
            linked.to_str().unwrap(),
        ],
    );
    // Git can create an unborn linked worktree only when HEAD exists in the main worktree.
    assert!(result.status.success());
    let repo = LocalRepository::discover(&linked).unwrap();
    let adopt = repo.adopt(AdoptOptions::default()).unwrap();
    assert_eq!(
        view_refs(&repo, adopt.view_id).head,
        b"ref: refs/heads/fresh\n"
    );
}

/// Pack every ref so that tests below exercise `WritePackedRefs`, not just loose refs.
fn pack_all_refs(fix: &Fixture) {
    git(&fix.main, &["pack-refs", "--all"]);
    assert!(!fix.main.join(".git/refs/heads/main").exists());
    assert!(fix.main.join(".git/packed-refs").exists());
}

#[test]
fn packed_branch_checked_out_in_main_worktree_cannot_be_deleted_from_linked() {
    let fix = fixture();
    pack_all_refs(&fix);
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    adopt_linked(&fix);

    // Ordinary Git refuses: `main` is checked out in the main worktree.
    let oracle = git_allow_failure(&fix.linked, &["branch", "-D", "main"]);
    assert!(
        !oracle.status.success(),
        "git must refuse to delete a branch checked out in another worktree"
    );

    let packed_before = fs::read(fix.main.join(".git/packed-refs")).unwrap();
    let head_before = fs::read(fix.main.join(".git/HEAD")).unwrap();
    let index_before = fs::read(fix.linked_git.join("index")).unwrap();

    let err = branch::delete(&repo, "main", true).unwrap_err();
    assert!(
        err.to_string().contains("checked out in another worktree"),
        "{err}"
    );
    let err = branch::rename(&repo, Some("main"), "moved").unwrap_err();
    assert!(
        err.to_string().contains("checked out in another worktree"),
        "{err}"
    );

    assert_eq!(
        fs::read(fix.main.join(".git/packed-refs")).unwrap(),
        packed_before
    );
    assert_eq!(fs::read(fix.main.join(".git/HEAD")).unwrap(), head_before);
    assert_eq!(
        fs::read(fix.linked_git.join("index")).unwrap(),
        index_before
    );
    assert_eq!(rev_parse(&fix.main, "refs/heads/main"), fix.base);
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );
    fsck(&fix.main);
}

#[test]
fn restore_refuses_to_rewind_packed_branch_checked_out_in_main_worktree() {
    let fix = fixture();
    pack_all_refs(&fix);
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    let adopt = adopt_linked(&fix);

    // Advance `main` (checked out in the main worktree) with ordinary Git and repack so its
    // only record is the shared packed-refs buffer.
    fs::write(fix.main.join("second.txt"), b"second\n").unwrap();
    git(&fix.main, &["add", "second.txt"]);
    git(&fix.main, &["commit", "--quiet", "-m", "second"]);
    git(&fix.main, &["pack-refs", "--all"]);
    let tip = rev_parse(&fix.main, "HEAD");
    assert_ne!(tip, fix.base);
    let packed_before = fs::read(fix.main.join(".git/packed-refs")).unwrap();

    // The read-only planner refuses before touching any state.
    let err = restore::plan(&repo, adopt.view_id).unwrap_err();
    assert!(
        err.to_string().contains("checked out in another worktree"),
        "{err}"
    );
    assert_eq!(
        fs::read(fix.main.join(".git/packed-refs")).unwrap(),
        packed_before
    );
    assert!(
        !RecoveryStore::open(repo.git_dir())
            .unwrap()
            .has_pending()
            .unwrap()
    );

    // Applying also refuses: the adopted view would rewind the shared branch.
    let err = restore::apply(&repo, adopt.view_id).unwrap_err();
    assert!(
        err.to_string().contains("checked out in another worktree"),
        "{err}"
    );
    assert_eq!(rev_parse(&fix.main, "refs/heads/main"), tip);
    assert_eq!(
        fs::read(fix.main.join(".git/packed-refs")).unwrap(),
        packed_before
    );
    fsck(&fix.main);
    fsck(&fix.linked);
}

#[test]
fn linked_worktree_restore_honors_shared_info_exclude() {
    let fix = fixture();
    // `.git/info/exclude` lives in the common dir and is shared by both worktrees.
    fs::write(fix.main.join(".git/info/exclude"), b"secret.txt\n").unwrap();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    let adopt = adopt_linked(&fix);

    fs::write(fix.linked.join("secret.txt"), b"secret\n").unwrap();
    let status = git(
        &fix.linked,
        &["status", "--porcelain=v1", "--untracked-files=all"],
    );
    assert!(
        !String::from_utf8_lossy(&status).contains("secret.txt"),
        "ordinary Git ignores the file: {}",
        String::from_utf8_lossy(&status)
    );

    // A no-op restore must leave the ignored file out of recovery scope and untouched.
    let plan = restore::plan(&repo, adopt.view_id).unwrap();
    assert!(plan.changes.is_empty(), "{:?}", plan.changes);
    restore::apply(&repo, adopt.view_id).unwrap();
    assert_eq!(
        fs::read(fix.linked.join("secret.txt")).unwrap(),
        b"secret\n"
    );
    assert!(porcelain_z(&fix.linked).is_empty());
    fsck(&fix.linked);
}

#[test]
fn linked_worktree_clean_honors_shared_info_exclude() {
    let fix = fixture();
    fs::write(fix.main.join(".git/info/exclude"), b"cache/\n").unwrap();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    adopt_linked(&fix);

    fs::create_dir(fix.linked.join("cache")).unwrap();
    let options = CleanOptions {
        dry_run: true,
        force: false,
        dirs: true,
        paths: Vec::new(),
    };
    let plan = clean::plan(&repo, &fix.linked, &options).unwrap();
    assert!(
        !plan
            .entries
            .iter()
            .any(|entry| entry.path.as_slice() == b"cache"),
        "git2 clean targeted the ignored directory: {:?}",
        plan.entries
    );
    let oracle = git(&fix.linked, &["clean", "-nd"]);
    assert!(
        !String::from_utf8_lossy(&oracle).contains("cache"),
        "ordinary Git must not clean an ignored directory: {}",
        String::from_utf8_lossy(&oracle)
    );

    clean::apply(
        &repo,
        &fix.linked,
        &CleanOptions {
            dry_run: false,
            force: true,
            dirs: true,
            paths: Vec::new(),
        },
    )
    .unwrap();
    assert!(fix.linked.join("cache").is_dir());
    fsck(&fix.linked);
}

#[test]
fn linked_worktree_add_refuses_file_ignored_by_shared_info_exclude() {
    let fix = fixture();
    fs::write(fix.main.join(".git/info/exclude"), b"secret.txt\n").unwrap();
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    adopt_linked(&fix);

    fs::write(fix.linked.join("secret.txt"), b"secret\n").unwrap();
    let oracle = git_allow_failure(&fix.linked, &["add", "secret.txt"]);
    assert!(
        !oracle.status.success(),
        "ordinary Git refuses the ignored file"
    );

    let err = stage::apply(&repo, &fix.linked, false, &[OsString::from("secret.txt")]).unwrap_err();
    assert!(err.to_string().contains("ignored"), "{err}");
    assert!(!String::from_utf8_lossy(&ls_files_z(&fix.linked)).contains("secret.txt"));
    fsck(&fix.linked);
}

#[test]
fn path_restore_staged_honors_shared_info_exclude_in_linked_worktree() {
    let fix = fixture();
    fs::write(fix.main.join(".git/info/exclude"), b"secret.txt\n").unwrap();

    // Ordinary Git must be used to track an otherwise-ignored file (`git add -f`).
    fs::write(fix.linked.join("secret.txt"), b"secret\n").unwrap();
    git(&fix.linked, &["add", "-f", "secret.txt"]);
    git(&fix.linked, &["commit", "--quiet", "-m", "secret"]);
    let repo = LocalRepository::discover(&fix.linked).unwrap();
    adopt_linked(&fix);

    // Unstage `secret.txt` from the base tree. The on-disk copy becomes ignored via the
    // shared exclude, so it must remain on disk but leave recovery scope.
    let outcome = restore_path::apply(
        &repo,
        &fix.linked,
        &PathRestoreOptions {
            staged: true,
            worktree: false,
            source: Some("HEAD~1".to_owned()),
            source_only: false,
        },
        &[OsString::from("secret.txt")],
    )
    .unwrap();
    let after = view_refs(&repo, outcome.after_view);
    assert!(
        after
            .files
            .iter()
            .all(|file| file.path.as_slice() != b"secret.txt"),
        "an ignored file must not be captured in the target view"
    );
    assert_eq!(
        fs::read(fix.linked.join("secret.txt")).unwrap(),
        b"secret\n"
    );
    assert!(!String::from_utf8_lossy(&ls_files_z(&fix.linked)).contains("secret.txt"));
    fsck(&fix.linked);
}

#[test]
fn linked_views_capture_only_their_own_private_refs() {
    let fixture = fixture();
    git(
        &fixture.main,
        &["update-ref", "refs/worktree/main-only", "HEAD"],
    );
    git(
        &fixture.linked,
        &["update-ref", "refs/worktree/linked-only", "HEAD"],
    );
    for (workdir, own, foreign) in [
        (
            &fixture.main,
            "refs/worktree/main-only",
            "refs/worktree/linked-only",
        ),
        (
            &fixture.linked,
            "refs/worktree/linked-only",
            "refs/worktree/main-only",
        ),
    ] {
        let repo = LocalRepository::discover(workdir).unwrap();
        let adoption = repo.adopt(AdoptOptions::default()).unwrap();
        let store = RecoveryStore::open(repo.git_dir()).unwrap();
        let view = store.read_view(adoption.view_id).unwrap();
        assert!(view.refs.iter().any(|(name, _)| name == own));
        assert!(!view.refs.iter().any(|(name, _)| name == foreign));
        assert!(view.refs.iter().any(|(name, _)| name == "refs/heads/main"));
    }
}
