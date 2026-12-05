//! Linked worktrees of reftable repositories.
//!
//! Git is the oracle: each worktree's stack is checked with `git for-each-ref`,
//! `git reflog`, `git refs verify`, and `git fsck --full --strict`.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::object::ObjectFormat;
use git2_core::recovery::{RecoveryStore, RefStorage};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::reset::ResetMode;
use git2_core::stash::{self, StashOptions};
use git2_core::transaction::{self, Failpoint, RecoveryOutcome};
use git2_core::{branch, commit, redo, reset, restore, stage, switch, undo, worktree};

fn command(directory: &Path, args: &[&OsStr]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Reftable Worktree Test")
        .env("GIT_AUTHOR_EMAIL", "reftable-worktree@example.invalid")
        .env("GIT_COMMITTER_NAME", "Reftable Worktree Test")
        .env("GIT_COMMITTER_EMAIL", "reftable-worktree@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .expect("git must be installed")
}

fn git(directory: &Path, args: &[&str]) -> Vec<u8> {
    let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    let output = command(directory, &refs);
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_allow_failure(directory: &Path, args: &[&str]) -> Output {
    let owned: Vec<OsString> = args.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = owned.iter().map(OsString::as_os_str).collect();
    command(directory, &refs)
}

fn rev_parse(directory: &Path, rev: &str) -> String {
    String::from_utf8(git(directory, &["rev-parse", rev]))
        .unwrap()
        .trim()
        .to_owned()
}

fn fsck(directory: &Path) {
    let output = git_allow_failure(directory, &["fsck", "--full", "--strict"]);
    assert!(
        output.status.success(),
        "git fsck failed in {}: {}",
        directory.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn refs_verify(directory: &Path) {
    let output = git_allow_failure(directory, &["refs", "verify"]);
    assert!(
        output.status.success(),
        "git refs verify failed in {}: {}",
        directory.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn refs(directory: &Path) -> Vec<u8> {
    git(
        directory,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(symref)",
        ],
    )
}

struct Fixture {
    _main_parent: tempfile::TempDir,
    _linked_parent: tempfile::TempDir,
    main: PathBuf,
    linked: PathBuf,
    base: String,
}

fn fixture(format: ObjectFormat) -> Fixture {
    let main_parent = tempfile::tempdir().unwrap();
    let main = main_parent.path().join("main");
    let mut args = vec![
        "init",
        "--quiet",
        "-b",
        "main",
        "--ref-format=reftable",
        main.to_str().unwrap(),
    ];
    if format == ObjectFormat::Sha256 {
        args.push("--object-format=sha256");
    }
    git(main_parent.path(), &args);
    git(&main, &["config", "user.name", "Reftable Worktree Test"]);
    git(
        &main,
        &["config", "user.email", "reftable-worktree@example.invalid"],
    );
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
    Fixture {
        _main_parent: main_parent,
        _linked_parent: linked_parent,
        main,
        linked,
        base,
    }
}

fn adopt(workdir: &Path) -> (LocalRepository, git2_core::recovery::ContentId) {
    let repo = LocalRepository::discover(workdir).unwrap();
    assert_eq!(repo.ref_storage(), RefStorage::Reftable);
    let adoption = repo.adopt(AdoptOptions::default()).unwrap();
    (repo, adoption.view_id)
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
fn reftable_linked_worktree_supports_the_core_mutation_flow() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let fix = fixture(format);
        let (main_repo, main_view) = adopt(&fix.main);
        let main_head = RecoveryStore::open(main_repo.git_dir())
            .unwrap()
            .read_view(main_view)
            .unwrap()
            .head;
        assert_eq!(main_head, b"ref: refs/heads/main\n".as_slice());

        let (repo, view) = adopt(&fix.linked);
        assert_eq!(
            RecoveryStore::open(repo.git_dir())
                .unwrap()
                .read_view(view)
                .unwrap()
                .head,
            b"ref: refs/heads/linked-branch\n".as_slice()
        );

        // commit -> undo -> redo in the linked worktree.
        fs::write(fix.linked.join("new.txt"), b"linked\n").unwrap();
        stage::apply(&repo, &fix.linked, false, &[OsString::from("new.txt")]).unwrap();
        commit::apply(&repo, "linked commit").unwrap();
        let tip = rev_parse(&fix.linked, "HEAD");
        assert_eq!(rev_parse(&fix.main, "linked-branch"), tip);
        assert_eq!(refs(&fix.main), refs(&fix.linked));
        assert!(
            String::from_utf8(git(&fix.linked, &["reflog", "show", "HEAD"]))
                .unwrap()
                .contains("commit: linked commit")
        );
        undo::apply(&repo).unwrap();
        assert_eq!(rev_parse(&fix.linked, "HEAD"), fix.base);
        assert_eq!(rev_parse(&fix.main, "linked-branch"), fix.base);
        redo::apply(&repo).unwrap();
        assert_eq!(rev_parse(&fix.linked, "HEAD"), tip);

        // branch -> switch -> reset -> undo/redo in the linked worktree.
        branch::create(&repo, "topic", None).unwrap();
        switch::apply(&repo, &switch::SwitchTarget::Branch("topic".to_owned())).unwrap();
        assert_eq!(
            git(&fix.linked, &["symbolic-ref", "HEAD"]),
            b"refs/heads/topic\n"
        );
        reset::apply(&repo, ResetMode::Hard, &fix.base).unwrap();
        assert_eq!(rev_parse(&fix.linked, "topic"), fix.base);
        undo::apply(&repo).unwrap();
        assert_eq!(rev_parse(&fix.linked, "topic"), tip);
        redo::apply(&repo).unwrap();
        assert_eq!(rev_parse(&fix.linked, "topic"), fix.base);

        // stash push and undo in the linked worktree.
        switch::apply(
            &repo,
            &switch::SwitchTarget::Branch("linked-branch".to_owned()),
        )
        .unwrap();
        fs::write(fix.linked.join("base.txt"), b"stashed\n").unwrap();
        stash::push(
            &repo,
            &StashOptions {
                include_untracked: false,
                message: Some("linked stash".to_owned()),
            },
        )
        .unwrap()
        .unwrap();
        assert!(
            String::from_utf8(git(&fix.linked, &["stash", "list"]))
                .unwrap()
                .contains("linked stash")
        );
        undo::apply(&repo).unwrap();
        assert_eq!(git_text_trim(&fix.linked, &["stash", "list"]), "");

        // A byte-unsafe path is committed and removed again by undo.
        let weird = OsStr::from_bytes(b"tab\t and -\xffname");
        fs::write(fix.linked.join(weird), b"bytes\n").unwrap();
        stage::apply(&repo, &fix.linked, false, &[weird.to_os_string()]).unwrap();
        commit::apply(&repo, "weird path").unwrap();
        let staged = git(&fix.linked, &["ls-files", "--stage", "-z"]);
        assert!(
            staged
                .windows(weird.len())
                .any(|window| window == weird.as_bytes())
        );
        undo::apply(&repo).unwrap();
        // Undoing the commit keeps the staged change, so the file remains on disk.
        assert!(fix.linked.join(weird).exists());

        for worktree in [&fix.main, &fix.linked] {
            fsck(worktree);
            refs_verify(worktree);
        }
        assert_eq!(refs(&fix.main), refs(&fix.linked));
    }
}

fn git_text_trim(directory: &Path, args: &[&str]) -> String {
    String::from_utf8(git(directory, args))
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn reftable_linked_worktree_keeps_private_refs_and_head_local() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let fix = fixture(format);
        let oid = rev_parse(&fix.linked, "HEAD");
        git(
            &fix.linked,
            &["update-ref", "refs/worktree/only-linked", &oid],
        );
        git(&fix.linked, &["update-ref", "refs/bisect/mark", &oid]);
        git(&fix.main, &["update-ref", "refs/worktree/main-only", &oid]);

        let repo = LocalRepository::discover(&fix.linked).unwrap();
        let adoption = repo.adopt(AdoptOptions::default()).unwrap();
        let view = RecoveryStore::open(repo.git_dir())
            .unwrap()
            .read_view(adoption.view_id)
            .unwrap();
        assert_eq!(view.head, b"ref: refs/heads/linked-branch\n".as_slice());
        assert!(
            view.refs
                .iter()
                .any(|(name, _)| name.as_slice() == b"refs/worktree/only-linked")
        );
        assert!(
            view.refs
                .iter()
                .any(|(name, _)| name.as_slice() == b"refs/bisect/mark")
        );
        assert!(
            !view
                .refs
                .iter()
                .any(|(name, _)| name.as_slice() == b"refs/worktree/main-only")
        );

        // Removing the private ref externally and restoring it recreates it in the linked
        // worktree's own stack, never in the common stack.
        git(
            &fix.linked,
            &["update-ref", "-d", "refs/worktree/only-linked"],
        );
        restore::apply(&repo, adoption.view_id).unwrap();
        assert_eq!(rev_parse(&fix.linked, "refs/worktree/only-linked"), oid);
        let main_lookup = git_allow_failure(&fix.main, &["rev-parse", "refs/worktree/only-linked"]);
        assert!(!main_lookup.status.success());
        assert_eq!(rev_parse(&fix.main, "refs/worktree/main-only"), oid);

        fsck(&fix.linked);
        fsck(&fix.main);
        refs_verify(&fix.linked);
        refs_verify(&fix.main);
    }
}

#[test]
fn reftable_linked_worktree_refuses_a_branch_checked_out_elsewhere() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let fix = fixture(format);
        let (repo, _) = adopt(&fix.linked);

        let err =
            switch::apply(&repo, &switch::SwitchTarget::Branch("main".to_owned())).unwrap_err();
        assert!(
            err.to_string().contains("checked out in another worktree"),
            "{err}"
        );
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
        assert_eq!(rev_parse(&fix.main, "refs/heads/main"), fix.base);
        assert!(
            !RecoveryStore::open(repo.git_dir())
                .unwrap()
                .has_pending()
                .unwrap()
        );
        fsck(&fix.main);
    }
}

#[test]
fn reftable_linked_worktree_commit_failpoints_recover() {
    let failpoints = [
        Failpoint::BeforeAction(0),
        Failpoint::AfterAction(0),
        Failpoint::BeforePendingCleanup,
    ];
    for (case, point) in failpoints.into_iter().enumerate() {
        let fix = fixture(ObjectFormat::Sha1);
        let (repo, _) = adopt(&fix.linked);
        let base_ops = oplog_len(&repo);
        fs::write(fix.linked.join("case.txt"), format!("case {case}\n")).unwrap();
        stage::apply(&repo, &fix.linked, false, &[OsString::from("case.txt")]).unwrap();

        let failed = commit::apply_with_options_with_hook(
            &repo,
            "crashed",
            commit::CommitOptions::default(),
            |current| {
                if current == point {
                    Err(git2_core::Error::CorruptRecovery(format!(
                        "injected {case}"
                    )))
                } else {
                    Ok(())
                }
            },
        );
        assert!(failed.is_err(), "case {case} ({point:?}) must fail");

        let recovery = transaction::RecoveryRepository::open(&fix.linked).unwrap();
        let outcome = transaction::recover(&recovery).unwrap();
        assert!(
            matches!(
                outcome,
                RecoveryOutcome::Finalized { .. }
                    | RecoveryOutcome::Aborted { .. }
                    | RecoveryOutcome::Clean
            ),
            "case {case} ({point:?}) produced {outcome:?}"
        );
        assert!(
            !recovery.store().has_pending().unwrap(),
            "case {case} ({point:?}) left pending state"
        );
        let count = oplog_len(&repo);
        assert!(
            count >= base_ops && count <= base_ops + 4,
            "case {case}: {count} (base {base_ops})"
        );
        fsck(&fix.linked);
        fsck(&fix.main);
        refs_verify(&fix.linked);
    }
}

#[test]
fn reftable_worktree_add_crash_rollback_removes_the_created_worktree() {
    let main_parent = tempfile::tempdir().unwrap();
    let main = main_parent.path().join("main");
    git(
        main_parent.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            "--ref-format=reftable",
            main.to_str().unwrap(),
        ],
    );
    git(&main, &["config", "user.name", "Reftable Worktree Test"]);
    git(
        &main,
        &["config", "user.email", "reftable-worktree@example.invalid"],
    );
    fs::write(main.join("base.txt"), b"base\n").unwrap();
    git(&main, &["add", "base.txt"]);
    git(&main, &["commit", "--quiet", "-m", "base"]);
    adopt(&main);

    let linked_parent = tempfile::tempdir().unwrap();
    let linked = linked_parent.path().join("crash");
    let args = vec![
        OsString::from("-b"),
        OsString::from("crash-branch"),
        linked.clone().into_os_string(),
    ];
    let failed = worktree::add_with_hook(&main, &args, true, |point| {
        if point == Failpoint::AfterOperationWrite {
            Err(git2_core::Error::CorruptRecovery("injected".to_owned()))
        } else {
            Ok(())
        }
    });
    assert!(failed.is_err());
    assert!(linked.exists());
    assert!(main.join(".git/git2/pending/delegated").is_file());

    let recovery = transaction::RecoveryRepository::open(&main).unwrap();
    let outcome = transaction::rollback(&recovery).unwrap();
    assert!(matches!(
        outcome,
        RecoveryOutcome::RolledBack { .. } | RecoveryOutcome::Clean
    ));
    assert!(!linked.exists(), "created worktree survived rollback");
    assert!(!main.join(".git/git2/pending/delegated").exists());
    assert_ne!(
        git_allow_failure(&main, &["rev-parse", "refs/heads/crash-branch"])
            .status
            .code(),
        Some(0)
    );
    fsck(&main);
    refs_verify(&main);
}
