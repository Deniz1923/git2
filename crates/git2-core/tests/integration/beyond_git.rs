use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::absorb::{self, AbsorbOptions};
use git2_core::amend::{self, AmendMessage};
use git2_core::commit::CommitOptions;
use git2_core::history::HistoryStatus;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::restack::{self, RestackOptions};
use git2_core::split::{self, SplitOptions};
use git2_core::squash::{self, SquashOptions};
use git2_core::stage;
use git2_core::transaction::RecoveryRepository;
use git2_core::undo;

fn git(dir: &Path, args: &[&str]) -> Output {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Beyond Git")
        .env("GIT_AUTHOR_EMAIL", "beyond@example.invalid")
        .env("GIT_COMMITTER_NAME", "Beyond Git")
        .env("GIT_COMMITTER_EMAIL", "beyond@example.invalid")
        .output()
        .expect("git must be installed");
    assert!(
        out.status.success(),
        "git {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn stdout(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(git(dir, args).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn init_repo(root: &Path, name: &str) -> PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "--quiet", "-b", "main"]);
    git(&work, &["config", "user.name", "Beyond Git"]);
    git(&work, &["config", "user.email", "beyond@example.invalid"]);
    work
}

#[test]
#[allow(clippy::too_many_lines)]
fn absorb_routes_unique_hunks_skips_ambiguous_and_supports_and_rebase_undo() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "absorb");

    // Base commit with three well-separated sections in a file.
    fs::write(
        work.join("doc.txt"),
        b"sec1-orig\n1a\n1b\n1c\n\nsec2-orig\n2a\n2b\n2c\n\nsec3-orig\n3a\n3b\n3c\n",
    )
    .unwrap();
    git(&work, &["add", "doc.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    let base_oid = stdout(&work, &["rev-parse", "HEAD"]);

    // Commit 1 modifies sec1 and sec3.
    fs::write(
        work.join("doc.txt"),
        b"sec1-c1\n1a\n1b\n1c\n\nsec2-orig\n2a\n2b\n2c\n\nsec3-c1\n3a\n3b\n3c\n",
    )
    .unwrap();
    git(&work, &["commit", "--quiet", "-am", "edit sec1 and sec3"]);

    // Commit 2 modifies sec2 and ALSO modifies sec3 (making sec3 ambiguous!).
    fs::write(
        work.join("doc.txt"),
        b"sec1-c1\n1a\n1b\n1c\n\nsec2-c2\n2a\n2b\n2c\n\nsec3-c2\n3a\n3b\n3c\n",
    )
    .unwrap();
    git(&work, &["commit", "--quiet", "-am", "edit sec2 and sec3"]);

    let repo = LocalRepository::discover(&work).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // Stage edits to ALL three sections: sec1 -> uniquely c1, sec2 -> uniquely c2, sec3 -> ambiguous!
    fs::write(
        work.join("doc.txt"),
        b"sec1-fixed\n1a\n1b\n1c\n\nsec2-fixed\n2a\n2b\n2c\n\nsec3-ambig\n3a\n3b\n3c\n",
    )
    .unwrap();
    stage::apply(&repo, &work, false, &[OsString::from("doc.txt")]).unwrap();

    // Dry-run reports 2 unique assignments and 1 skipped ambiguous hunk with 2 competing commits!
    let preview = absorb::plan(
        &repo,
        &AbsorbOptions {
            base: Some(base_oid.clone()),
            dry_run: true,
            ..AbsorbOptions::default()
        },
    )
    .unwrap();
    assert_eq!(preview.assignments.len(), 2);
    assert_eq!(preview.skipped.len(), 1);
    assert_eq!(preview.skipped[0].competing_commits.len(), 2);

    // Execute absorb (without --and-rebase): creates 2 `fixup!` commits, leaves sec3-ambig staged!
    let before_head = stdout(&work, &["rev-parse", "HEAD"]);
    let outcome = absorb::absorb(
        &repo,
        &AbsorbOptions {
            base: Some(base_oid.clone()),
            ..AbsorbOptions::default()
        },
    )
    .unwrap();
    assert_eq!(outcome.created_commits.len(), 2);
    assert!(outcome.operation_id.is_some());
    let subjects = stdout(&work, &["log", "-2", "--format=%s"]);
    assert!(subjects.contains("fixup! edit sec1 and sec3"));
    assert!(subjects.contains("fixup! edit sec2 and sec3"));
    // Unabsorbed hunk MUST still be present in staged diff; absorbed hunks must NOT!
    let remaining_diff = stdout(&work, &["diff", "--cached", "-U0"]);
    assert!(
        remaining_diff.contains("+sec3-ambig"),
        "diff:\n{remaining_diff}"
    );
    assert!(
        !remaining_diff.contains("+sec1-fixed"),
        "diff:\n{remaining_diff}"
    );
    assert!(
        !remaining_diff.contains("+sec2-fixed"),
        "diff:\n{remaining_diff}"
    );

    // Undo restores pre-absorb HEAD and index atomically.
    undo::apply(&LocalRepository::discover(&work).unwrap()).unwrap();
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);

    // Now stage ONLY unambiguous edits (sec1 and sec2) and run `absorb --and-rebase`!
    fs::write(
        work.join("doc.txt"),
        b"sec1-fixed\n1a\n1b\n1c\n\nsec2-fixed\n2a\n2b\n2c\n\nsec3-c2\n3a\n3b\n3c\n",
    )
    .unwrap();
    stage::apply(
        &LocalRepository::discover(&work).unwrap(),
        &work,
        false,
        &[OsString::from("doc.txt")],
    )
    .unwrap();
    let rebased = absorb::absorb(
        &LocalRepository::discover(&work).unwrap(),
        &AbsorbOptions {
            base: Some(base_oid.clone()),
            and_rebase: true,
            ..AbsorbOptions::default()
        },
    )
    .unwrap();
    assert!(rebased.rewritten_head.is_some());
    // Still only 2 commits above base (both fixups folded cleanly!).
    assert_eq!(
        stdout(
            &work,
            &["rev-list", "--count", &format!("{base_oid}..HEAD")]
        ),
        "2"
    );
    assert_eq!(
        fs::read_to_string(work.join("doc.txt")).unwrap(),
        "sec1-fixed\n1a\n1b\n1c\n\nsec2-fixed\n2a\n2b\n2c\n\nsec3-c2\n3a\n3b\n3c\n"
    );
    git(&work, &["fsck", "--full", "--strict"]);

    // One-step undo restores pre-absorb state.
    undo::apply(&LocalRepository::discover(&work).unwrap()).unwrap();
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);
}

#[test]
fn absorb_refuses_pushed_commits_by_default() {
    let root = tempfile::tempdir().unwrap();
    let bare = root.path().join("remote.git");
    git(
        root.path(),
        &["init", "--quiet", "--bare", bare.to_str().unwrap()],
    );
    let work = init_repo(root.path(), "pushed-absorb");
    fs::write(work.join("a.txt"), b"v1\n").unwrap();
    git(&work, &["add", "a.txt"]);
    git(&work, &["commit", "--quiet", "-m", "v1"]);
    git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
    git(&work, &["push", "--quiet", "-u", "origin", "main"]);

    let repo = LocalRepository::discover(&work).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(work.join("a.txt"), b"v2\n").unwrap();
    stage::apply(&repo, &work, false, &[OsString::from("a.txt")]).unwrap();

    let err = absorb::absorb(&repo, &AbsorbOptions::default()).unwrap_err();
    assert!(
        err.to_string().contains("remote-tracking branch"),
        "unexpected error: {err}"
    );
}

#[test]
fn restack_replays_three_level_stack_after_amend_without_custom_refs_and_is_undoable() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "restack-dag");

    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    // Stack: main -> feat-1 -> feat-2 -> feat-3 (plus sibling feat-2b branching from feat-1).
    git(&work, &["checkout", "--quiet", "-b", "feat-1"]);
    fs::write(work.join("f1.txt"), b"f1-v1\n").unwrap();
    git(&work, &["add", "f1.txt"]);
    git(&work, &["commit", "--quiet", "-m", "feat-1"]);

    git(&work, &["checkout", "--quiet", "-b", "feat-2"]);
    fs::write(work.join("f2.txt"), b"f2\n").unwrap();
    git(&work, &["add", "f2.txt"]);
    git(&work, &["commit", "--quiet", "-m", "feat-2"]);

    git(&work, &["checkout", "--quiet", "-b", "feat-3"]);
    fs::write(work.join("f3.txt"), b"f3\n").unwrap();
    git(&work, &["add", "f3.txt"]);
    git(&work, &["commit", "--quiet", "-m", "feat-3"]);

    git(&work, &["checkout", "--quiet", "-b", "feat-2b", "feat-1"]);
    fs::write(work.join("f2b.txt"), b"f2b\n").unwrap();
    git(&work, &["add", "f2b.txt"]);
    git(&work, &["commit", "--quiet", "-m", "feat-2b"]);

    git(&work, &["checkout", "--quiet", "feat-1"]);
    let repo = LocalRepository::discover(&work).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // Amend `feat-1` natively via git2!
    fs::write(work.join("f1.txt"), b"f1-amended\n").unwrap();
    stage::apply(&repo, &work, false, &[OsString::from("f1.txt")]).unwrap();
    amend::apply_with_options(
        &LocalRepository::discover(&work).unwrap(),
        AmendMessage::NoEdit,
        CommitOptions::default(),
    )
    .unwrap();

    let new_f1 = stdout(&work, &["rev-parse", "feat-1"]);
    let old_f2 = stdout(&work, &["rev-parse", "feat-2"]);
    let old_f3 = stdout(&work, &["rev-parse", "feat-3"]);
    let old_f2b = stdout(&work, &["rev-parse", "feat-2b"]);

    // Restack all descendants in topological order!
    let outcome = restack::restack(
        &LocalRepository::discover(&work).unwrap(),
        &RestackOptions::default(),
    )
    .unwrap();
    assert_eq!(outcome.status, HistoryStatus::Applied);
    assert_eq!(outcome.updated_branches.len(), 3);
    assert!(outcome.operation_id.is_some());

    // HEAD must stay on `feat-1`.
    assert_eq!(
        stdout(&work, &["symbolic-ref", "--short", "HEAD"]),
        "feat-1"
    );
    // Every descendant now sits cleanly atop amended `feat-1` with zero duplicate commits!
    assert_eq!(stdout(&work, &["rev-parse", "feat-2~1"]), new_f1);
    assert_eq!(stdout(&work, &["rev-parse", "feat-2b~1"]), new_f1);
    assert_eq!(
        stdout(&work, &["rev-parse", "feat-3~1"]),
        stdout(&work, &["rev-parse", "feat-2"])
    );
    assert_eq!(stdout(&work, &["show", "feat-3:f1.txt"]), "f1-amended");
    // Zero custom ref namespaces!
    let all_refs = stdout(&work, &["for-each-ref", "--format=%(refname)"]);
    assert!(!all_refs.contains("refs/git2"));
    assert!(!all_refs.contains("refs/stack"));
    git(&work, &["fsck", "--full", "--strict"]);

    // Single-step undo restores ALL three branches atomically!
    undo::apply(&LocalRepository::discover(&work).unwrap()).unwrap();
    assert_eq!(stdout(&work, &["rev-parse", "feat-2"]), old_f2);
    assert_eq!(stdout(&work, &["rev-parse", "feat-3"]), old_f3);
    assert_eq!(stdout(&work, &["rev-parse", "feat-2b"]), old_f2b);
}

#[test]
fn restack_refuses_branch_checked_out_in_other_worktree_and_handles_conflict_continue_abort() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "restack-conflict");

    fs::write(work.join("shared.txt"), b"v1\n").unwrap();
    git(&work, &["add", "shared.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    git(&work, &["checkout", "--quiet", "-b", "parent"]);
    fs::write(work.join("shared.txt"), b"parent-v1\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "parent"]);

    git(&work, &["checkout", "--quiet", "-b", "child"]);
    fs::write(work.join("shared.txt"), b"child-v1\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "child"]);

    git(&work, &["checkout", "--quiet", "parent"]);
    let repo = LocalRepository::discover(&work).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // Amend parent to conflict with child.
    fs::write(work.join("shared.txt"), b"parent-v2\n").unwrap();
    stage::apply(&repo, &work, false, &[OsString::from("shared.txt")]).unwrap();
    amend::apply_with_options(
        &LocalRepository::discover(&work).unwrap(),
        AmendMessage::NoEdit,
        CommitOptions::default(),
    )
    .unwrap();

    // 1. Linked-worktree guard: check out `child` in another worktree -> restack refuses BEFORE mutating!
    let other_wt = root.path().join("other-wt");
    git(
        &work,
        &[
            "worktree",
            "add",
            "--quiet",
            other_wt.to_str().unwrap(),
            "child",
        ],
    );
    let guard_err = restack::restack(
        &LocalRepository::discover(&work).unwrap(),
        &RestackOptions::default(),
    )
    .unwrap_err();
    assert!(
        guard_err
            .to_string()
            .contains("checked out in another worktree"),
        "unexpected guard error: {guard_err}"
    );
    git(
        &work,
        &["worktree", "remove", "--force", other_wt.to_str().unwrap()],
    );

    // 2. Conflict pause -> abort restores original `child` tip.
    let child_before = stdout(&work, &["rev-parse", "child"]);
    let stopped = restack::restack(
        &LocalRepository::discover(&work).unwrap(),
        &RestackOptions::default(),
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    let aborted = restack::abort_restack(&RecoveryRepository::open(&work).unwrap()).unwrap();
    assert_eq!(aborted.status, HistoryStatus::Aborted);
    assert_eq!(stdout(&work, &["rev-parse", "child"]), child_before);
    assert_eq!(
        stdout(&work, &["symbolic-ref", "--short", "HEAD"]),
        "parent"
    );

    // 3. Conflict pause -> resolve -> continue finishes and returns HEAD to `parent`.
    let stopped2 = restack::restack(
        &LocalRepository::discover(&work).unwrap(),
        &RestackOptions::default(),
    )
    .unwrap();
    assert_eq!(stopped2.status, HistoryStatus::Stopped);
    fs::write(work.join("shared.txt"), b"merged-child\n").unwrap();
    let rec = RecoveryRepository::open(&work).unwrap();
    git2_core::sequencer::conflict_add_with_hook(
        &rec,
        &work,
        false,
        &[OsString::from("shared.txt")],
        |_| Ok(()),
    )
    .unwrap();
    let cont = restack::continue_restack(&rec).unwrap();
    assert_eq!(cont.status, HistoryStatus::Applied);
    assert_eq!(
        stdout(&work, &["symbolic-ref", "--short", "HEAD"]),
        "parent"
    );
    assert_eq!(stdout(&work, &["show", "child:shared.txt"]), "merged-child");
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn split_and_squash_work_on_head_and_earlier_commits_with_update_refs_and_undo() {
    let root = tempfile::tempdir().unwrap();
    let work = init_repo(root.path(), "split-squash");

    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);

    // Commit with 2 files (`a.txt` and `b.txt`), then a descendant commit (`c.txt`) with a branch.
    fs::write(work.join("a.txt"), b"a\n").unwrap();
    fs::write(work.join("b.txt"), b"b\n").unwrap();
    git(&work, &["add", "a.txt", "b.txt"]);
    git(&work, &["commit", "--quiet", "-m", "both a and b"]);
    git(&work, &["branch", "mid"]);

    fs::write(work.join("c.txt"), b"c\n").unwrap();
    git(&work, &["add", "c.txt"]);
    git(&work, &["commit", "--quiet", "-m", "add c"]);

    let repo = LocalRepository::discover(&work).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();

    // 1. Refuse degenerate 100% split before mutation.
    let degen = split::split(
        &repo,
        &work,
        &SplitOptions {
            target: Some("HEAD~1".to_owned()),
            paths: vec![OsString::from("a.txt"), OsString::from("b.txt")],
            ..SplitOptions::default()
        },
    );
    assert!(degen.is_err());

    // 2. Split earlier commit `HEAD~1` into `a.txt` + `b.txt`, replaying `c.txt` and updating `mid`!
    let before_head = stdout(&work, &["rev-parse", "HEAD"]);
    let before_mid = stdout(&work, &["rev-parse", "mid"]);
    let split_out = split::split(
        &repo,
        &work,
        &SplitOptions {
            target: Some("HEAD~1".to_owned()),
            paths: vec![OsString::from("a.txt")],
            first_message: Some("part 1: a".to_owned()),
            second_message: Some("part 2: b".to_owned()),
            update_refs: true,
            dry_run: false,
        },
    )
    .unwrap();
    assert_eq!(split_out.status, HistoryStatus::Applied);
    assert_eq!(stdout(&work, &["rev-list", "--count", "HEAD"]), "4");
    assert_eq!(
        stdout(&work, &["log", "-1", "--format=%s", "HEAD~2"]),
        "part 1: a"
    );
    assert_eq!(
        stdout(&work, &["log", "-1", "--format=%s", "HEAD~1"]),
        "part 2: b"
    );
    assert_ne!(stdout(&work, &["rev-parse", "mid"]), before_mid);
    assert_eq!(
        stdout(&work, &["rev-parse", "mid"]),
        stdout(&work, &["rev-parse", "HEAD~1"])
    );
    git(&work, &["fsck", "--full", "--strict"]);

    // Undo split restores both HEAD and `mid`!
    undo::apply(&LocalRepository::discover(&work).unwrap()).unwrap();
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);
    assert_eq!(stdout(&work, &["rev-parse", "mid"]), before_mid);

    // 3. Squash `HEAD` into `HEAD~1`!
    let sq_out = squash::squash(
        &LocalRepository::discover(&work).unwrap(),
        &SquashOptions {
            message: Some("combined a b c".to_owned()),
            ..SquashOptions::default()
        },
    )
    .unwrap();
    assert_eq!(sq_out.status, HistoryStatus::Applied);
    assert_eq!(stdout(&work, &["rev-list", "--count", "HEAD"]), "2");
    assert_eq!(
        stdout(&work, &["log", "-1", "--format=%s"]),
        "combined a b c"
    );
    assert!(
        work.join("a.txt").exists() && work.join("b.txt").exists() && work.join("c.txt").exists()
    );
    undo::apply(&LocalRepository::discover(&work).unwrap()).unwrap();
    assert_eq!(stdout(&work, &["rev-parse", "HEAD"]), before_head);

    // 4. Squash staged change `--into HEAD~1` with `--update-refs`!
    fs::write(work.join("a.txt"), b"a-updated-in-mid\n").unwrap();
    stage::apply(
        &LocalRepository::discover(&work).unwrap(),
        &work,
        false,
        &[OsString::from("a.txt")],
    )
    .unwrap();
    let sq_into = squash::squash(
        &LocalRepository::discover(&work).unwrap(),
        &SquashOptions {
            into: Some("HEAD~1".to_owned()),
            update_refs: true,
            ..SquashOptions::default()
        },
    )
    .unwrap();
    assert_eq!(sq_into.status, HistoryStatus::Applied);
    assert_eq!(stdout(&work, &["show", "HEAD~1:a.txt"]), "a-updated-in-mid");
    assert_eq!(stdout(&work, &["show", "HEAD:a.txt"]), "a-updated-in-mid");
    assert_eq!(
        stdout(&work, &["rev-parse", "mid"]),
        stdout(&work, &["rev-parse", "HEAD~1"])
    );
    git(&work, &["fsck", "--full", "--strict"]);
}
