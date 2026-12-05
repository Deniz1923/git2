use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::Error;
use git2_core::history::{
    self, HistoryKind, HistoryStatus, MergeOptions, PickOptions, RebaseOptions,
};
use git2_core::recovery::RecoveryStore;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, PendingPhase, RecoveryOutcome, RecoveryRepository};
use git2_core::undo;

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "History Test")
        .env("GIT_AUTHOR_EMAIL", "history@example.invalid")
        .env("GIT_COMMITTER_NAME", "History Test")
        .env("GIT_COMMITTER_EMAIL", "history@example.invalid")
        .output()
        .expect("git must be installed for delegated history tests");
    assert!(
        output.status.success(),
        "git {arguments:?} failed in {}:\nstdout:\n{}\nstderr:\n{}",
        directory.display(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_raw(directory: &Path, arguments: &[&str]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "History Test")
        .env("GIT_AUTHOR_EMAIL", "history@example.invalid")
        .env("GIT_COMMITTER_NAME", "History Test")
        .env("GIT_COMMITTER_EMAIL", "history@example.invalid")
        .output()
        .expect("git must be installed for delegated history tests")
}

fn stdout(directory: &Path, arguments: &[&str]) -> String {
    String::from_utf8(git(directory, arguments).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn head(directory: &Path) -> String {
    stdout(directory, &["rev-parse", "HEAD"])
}

fn repo(workdir: &Path) -> LocalRepository {
    LocalRepository::discover(workdir).unwrap()
}

fn recovery(workdir: &Path) -> RecoveryRepository {
    RecoveryRepository::open(workdir).unwrap()
}

fn setup(root: &Path, name: &str) -> PathBuf {
    setup_format(root, name, "sha1")
}

fn setup_format(root: &Path, name: &str, format: &str) -> PathBuf {
    let work = root.join(name);
    fs::create_dir_all(&work).unwrap();
    git(
        &work,
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            &format!("--object-format={format}"),
        ],
    );
    git(&work, &["config", "user.name", "History Test"]);
    git(&work, &["config", "user.email", "history@example.invalid"]);
    fs::write(work.join("base.txt"), b"base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base"]);
    work
}

fn adopt(work: &Path) {
    repo(work).adopt(AdoptOptions::default()).unwrap();
}

fn snapshot(root: &Path) -> BTreeMap<Vec<u8>, (u8, Vec<u8>)> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<Vec<u8>, (u8, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name().as_bytes() == b".git" {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(base).unwrap();
            let mut key = Vec::new();
            for component in relative.components() {
                key.extend_from_slice(component.as_os_str().as_bytes());
                key.push(b'/');
            }
            key.pop();
            let metadata = fs::symlink_metadata(&path).unwrap();
            if metadata.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap();
                out.insert(key, (b'l', target.as_os_str().as_bytes().to_vec()));
            } else if metadata.is_dir() {
                walk(base, &path, out);
            } else {
                let kind = if metadata.permissions().mode() & 0o111 != 0 {
                    b'x'
                } else {
                    b'f'
                };
                out.insert(key, (kind, fs::read(&path).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

fn has_pending(work: &Path) -> bool {
    RecoveryStore::open(work.join(".git"))
        .unwrap()
        .has_pending()
        .unwrap()
}

fn assert_stage_zero_index(work: &Path) {
    let entries = git(work, &["ls-files", "--stage", "-z"]).stdout;
    for record in entries
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        let tab = record.iter().position(|byte| *byte == b'\t').unwrap();
        let stage = record[..tab].split(|byte| *byte == b' ').nth(2).unwrap();
        assert_eq!(
            stage,
            b"0",
            "unmerged index stage survived: {:?}",
            bstr::BString::from(record)
        );
    }
}

fn diverged(work: &Path, side_file: &str) {
    git(work, &["checkout", "--quiet", "-b", "side"]);
    fs::write(work.join(side_file), b"side\n").unwrap();
    git(work, &["add", side_file]);
    git(work, &["commit", "--quiet", "-m", "side"]);
    git(work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("main.txt"), b"main\n").unwrap();
    git(work, &["add", "main.txt"]);
    git(work, &["commit", "--quiet", "-m", "main"]);
}

#[test]
fn merge_fast_forward_no_ff_and_ff_only_refusal_are_undoable() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "ff");
    adopt(&work);

    // Fast-forward.
    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("topic.txt"), b"topic\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic"]);
    git(&work, &["checkout", "--quiet", "main"]);
    let before = head(&work);
    let topic = head_at(&work, "topic");
    let outcome = history::merge(
        &repo(&work),
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(outcome.status, HistoryStatus::Applied);
    assert_eq!(head(&work), topic);
    assert_eq!(outcome.kind, HistoryKind::Merge);
    undo::apply(&repo(&work)).unwrap();
    assert_eq!(head(&work), before);
    assert!(!work.join("topic.txt").exists());

    // Divergence: --ff-only refuses before mutating anything, with no pending record.
    diverged(&work, "diverged.txt");
    let before = head(&work);
    let before_snapshot = snapshot(&work);
    let refusal = history::merge(
        &repo(&work),
        &MergeOptions {
            ff_only: true,
            commit: "side".to_owned(),
            ..MergeOptions::default()
        },
    );
    assert!(refusal.is_err());
    assert!(refusal.unwrap_err().to_string().contains("git merge"));
    assert!(!has_pending(&work));
    assert_eq!(head(&work), before);
    assert_eq!(snapshot(&work), before_snapshot);

    // --no-ff creates one merge commit; undo restores the exact pre-merge view.
    let outcome = history::merge(
        &repo(&work),
        &MergeOptions {
            no_ff: true,
            message: Some("merge side".to_owned()),
            commit: "side".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(outcome.status, HistoryStatus::Applied);
    let parents = stdout(&work, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(
        parents.split_whitespace().count(),
        3,
        "merge commit needs 2 parents"
    );
    assert_eq!(stdout(&work, &["cat-file", "-t", "HEAD"]), "commit");
    assert!(stdout(&work, &["log", "-1", "--format=%s"]).contains("merge side"));
    undo::apply(&repo(&work)).unwrap();
    assert_eq!(head(&work), before);
    assert_eq!(snapshot(&work), before_snapshot);
    git(&work, &["fsck", "--full", "--strict"]);
}

fn head_at(work: &Path, rev: &str) -> String {
    stdout(work, &["rev-parse", rev])
}

#[test]
fn merge_conflict_abort_restores_dirty_view_and_continue_undo_round_trips() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "conflict");
    adopt(&work);

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);

    // Dirty untracked byte paths, a symlink, and an executable survive an abort unchanged.
    let odd_name = b"dirty -\xff name\n.txt";
    let odd_path = PathBuf::from(OsStr::from_bytes(odd_name));
    fs::write(work.join(&odd_path), b"keep me byte for byte\n").unwrap();
    std::os::unix::fs::symlink("base.txt", work.join("link")).unwrap();
    fs::write(work.join("run.sh"), b"#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(work.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let before_snapshot = snapshot(&work);
    let before_head = head(&work);

    let stopped = history::merge(
        &repo(&work),
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    assert_eq!(stopped.conflicts, vec![bstr::BString::from("base.txt")]);
    let pending = transaction::pending(&recovery(&work)).unwrap().unwrap();
    assert_eq!(pending.phase, PendingPhase::Delegated);
    assert!(pending.conflict_state);
    assert_eq!(pending.command, bstr::BString::from("merge topic"));
    assert!(transaction::recover(&recovery(&work)).is_err());

    let aborted = history::abort(&recovery(&work), HistoryKind::Merge).unwrap();
    assert_eq!(aborted.status, HistoryStatus::Aborted);
    assert_eq!(aborted.before_view, stopped.before_view);
    assert_eq!(snapshot(&work), before_snapshot);
    assert_eq!(head(&work), before_head);
    assert!(!work.join(".git/MERGE_HEAD").exists());
    assert!(!has_pending(&work));
    assert_stage_zero_index(&work);

    // Resolve and continue; the finished operation is one undoable merge with the original view.
    let stopped = history::merge(
        &repo(&work),
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    fs::write(work.join("base.txt"), b"resolved\n").unwrap();
    git(&work, &["add", "base.txt"]);
    let finished = history::continue_operation(&recovery(&work), HistoryKind::Merge).unwrap();
    assert_eq!(finished.status, HistoryStatus::Applied);
    assert_eq!(finished.before_view, aborted.before_view);
    assert!(!has_pending(&work));
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"resolved\n");
    assert_eq!(
        fs::read(work.join(&odd_path)).unwrap(),
        b"keep me byte for byte\n"
    );
    assert_eq!(
        fs::read_link(work.join("link")).unwrap(),
        PathBuf::from("base.txt")
    );
    undo::apply(&repo(&work)).unwrap();
    assert_eq!(snapshot(&work), before_snapshot);
    assert_stage_zero_index(&work);
    let status = git(&work, &["status", "--porcelain=v1", "-z"]).stdout;
    assert!(
        status
            .windows(odd_name.len())
            .any(|window| window == odd_name)
    );
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn abort_keeps_edits_to_preexisting_untracked_files_like_git() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "preserve-edit");
    let oracle = setup(root.path(), "preserve-edit-git");
    for directory in [&work, &oracle] {
        adopt(directory);
        git(directory, &["checkout", "--quiet", "-b", "topic"]);
        fs::write(directory.join("base.txt"), b"theirs\n").unwrap();
        git(directory, &["commit", "--quiet", "-am", "theirs"]);
        git(directory, &["checkout", "--quiet", "main"]);
        fs::write(directory.join("base.txt"), b"ours\n").unwrap();
        git(directory, &["commit", "--quiet", "-am", "ours"]);
    }
    let notes = PathBuf::from(OsStr::from_bytes(b"notes -\xff name.txt"));
    let gone = PathBuf::from("gone.txt");
    for directory in [&work, &oracle] {
        fs::write(directory.join(&notes), b"before\n").unwrap();
        fs::write(directory.join(&gone), b"delete me\n").unwrap();
    }

    let stopped = history::merge(
        &repo(&work),
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    let oracle_merge = git_raw(&oracle, &["merge", "topic"]);
    assert!(!oracle_merge.status.success());

    // The user edits one pre-existing untracked file and deletes another while resolving.
    for directory in [&work, &oracle] {
        fs::write(directory.join(&notes), b"edited while stopped\n").unwrap();
        fs::remove_file(directory.join(&gone)).unwrap();
    }

    history::abort(&recovery(&work), HistoryKind::Merge).unwrap();
    git(&oracle, &["merge", "--abort"]);

    assert_eq!(
        fs::read(work.join(&notes)).unwrap(),
        b"edited while stopped\n",
        "abort rewrote a pre-existing untracked file"
    );
    assert!(
        !work.join(&gone).exists(),
        "abort resurrected a deleted file"
    );
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"ours\n");
    assert_eq!(
        git(&work, &["status", "--porcelain=v1", "-z"]).stdout,
        git(&oracle, &["status", "--porcelain=v1", "-z"]).stdout
    );
    assert!(!has_pending(&work));
    assert_stage_zero_index(&work);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn abort_after_staged_conflict_resolution_restores_the_exact_before_view() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "staged-abort");
    adopt(&work);

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);

    let before = snapshot(&work);
    let before_index = fs::read(work.join(".git/index")).unwrap();
    let stopped = history::merge(
        &repo(&work),
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);

    // A staged resolution leaves stage-zero entries plus a REUC extension. Recovery must
    // normalize that index before removing any Git in-progress marker.
    fs::write(work.join("base.txt"), b"resolved\n").unwrap();
    git(&work, &["add", "base.txt"]);
    assert!(
        fs::read(work.join(".git/index"))
            .unwrap()
            .windows(4)
            .any(|window| window == b"REUC")
    );

    let aborted = history::abort(&recovery(&work), HistoryKind::Merge).unwrap();
    assert_eq!(aborted.status, HistoryStatus::Aborted);
    assert_eq!(aborted.before_view, stopped.before_view);
    assert_eq!(snapshot(&work), before);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), before_index);
    assert!(!has_pending(&work));
    assert!(!work.join(".git/MERGE_HEAD").exists());
    assert_stage_zero_index(&work);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn abort_restores_preexisting_pseudo_refs_and_removes_new_ones() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "pseudo-refs");
    adopt(&work);

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);

    // ORIG_HEAD must remain a valid object name for Git to start the merge, but its bytes
    // still differ from the value Git will write for the operation.
    let orig = b"dddddddddddddddddddddddddddddddddddddddd\n".to_vec();
    let fetch = b"fetch\xff\nsentinel\n".to_vec();
    fs::write(work.join(".git/ORIG_HEAD"), &orig).unwrap();
    fs::write(work.join(".git/FETCH_HEAD"), &fetch).unwrap();
    let before = snapshot(&work);

    assert_eq!(
        history::merge(
            &repo(&work),
            &MergeOptions {
                commit: "topic".to_owned(),
                ..MergeOptions::default()
            },
        )
        .unwrap()
        .status,
        HistoryStatus::Stopped
    );
    assert_ne!(fs::read(work.join(".git/ORIG_HEAD")).unwrap(), orig);

    history::abort(&recovery(&work), HistoryKind::Merge).unwrap();
    assert_eq!(fs::read(work.join(".git/ORIG_HEAD")).unwrap(), orig);
    assert_eq!(fs::read(work.join(".git/FETCH_HEAD")).unwrap(), fetch);
    assert_eq!(snapshot(&work), before);
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);

    // With no pseudo refs before the command, rollback removes the ones Git created.
    let clean = setup(root.path(), "pseudo-refs-absent");
    adopt(&clean);
    git(&clean, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(clean.join("base.txt"), b"theirs\n").unwrap();
    git(&clean, &["commit", "--quiet", "-am", "theirs"]);
    git(&clean, &["checkout", "--quiet", "main"]);
    fs::write(clean.join("base.txt"), b"ours\n").unwrap();
    git(&clean, &["commit", "--quiet", "-am", "ours"]);
    let before = snapshot(&clean);
    assert_eq!(
        history::rebase(
            &repo(&clean),
            &RebaseOptions {
                upstream: Some("topic".to_owned()),
                ..RebaseOptions::default()
            },
        )
        .unwrap()
        .status,
        HistoryStatus::Stopped
    );
    assert!(clean.join(".git/ORIG_HEAD").exists());

    history::abort(&recovery(&clean), HistoryKind::Rebase).unwrap();
    assert!(!clean.join(".git/ORIG_HEAD").exists());
    assert!(!clean.join(".git/FETCH_HEAD").exists());
    assert_eq!(snapshot(&clean), before);
    assert!(!has_pending(&clean));
    git(&clean, &["fsck", "--full", "--strict"]);
}

#[test]
fn abort_removes_transient_conflict_state_but_preserves_rr_cache() {
    fn markers(work: &Path) -> BTreeMap<String, bool> {
        [
            "REBASE_HEAD",
            "AUTO_MERGE",
            "MERGE_MSG",
            "MERGE_RR",
            "SQUASH_MSG",
            "rebase-merge",
            "rebase-apply",
            "sequencer",
        ]
        .iter()
        .map(|name| (name.to_string(), work.join(".git").join(name).exists()))
        .collect()
    }

    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "markers-git2");
    adopt(&work);
    let git_only = setup(root.path(), "markers-git");
    git(&work, &["config", "rerere.enabled", "true"]);
    git(&git_only, &["config", "rerere.enabled", "true"]);
    git(&git_only, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(git_only.join("base.txt"), b"theirs\n").unwrap();
    git(&git_only, &["commit", "--quiet", "-am", "theirs"]);
    git(&git_only, &["checkout", "--quiet", "main"]);
    fs::write(git_only.join("base.txt"), b"ours\n").unwrap();
    git(&git_only, &["commit", "--quiet", "-am", "ours"]);

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);

    let before = snapshot(&work);
    assert_eq!(
        history::rebase(
            &repo(&work),
            &RebaseOptions {
                upstream: Some("topic".to_owned()),
                ..RebaseOptions::default()
            },
        )
        .unwrap()
        .status,
        HistoryStatus::Stopped
    );
    assert!(!git_raw(&git_only, &["rebase", "topic"]).status.success());
    assert!(work.join(".git/REBASE_HEAD").exists());

    // Git's own `rebase --abort` removes MERGE_RR and SQUASH_MSG as well as the rebase state.
    for repo_dir in [&work, &git_only] {
        assert!(repo_dir.join(".git/MERGE_RR").exists());
        fs::write(repo_dir.join(".git/SQUASH_MSG"), b"squash message\n").unwrap();
        fs::create_dir_all(repo_dir.join(".git/rr-cache/user-data")).unwrap();
        fs::write(
            repo_dir.join(".git/rr-cache/user-data/preimage"),
            b"keep this user data\n",
        )
        .unwrap();
    }
    fs::write(work.join(".git/MERGE_AUTOSTASH"), b"stale autostash\n").unwrap();
    git(&git_only, &["rebase", "--abort"]);
    let expected = markers(&git_only);

    history::abort(&recovery(&work), HistoryKind::Rebase).unwrap();
    assert_eq!(markers(&work), expected);
    assert!(!work.join(".git/MERGE_AUTOSTASH").exists());
    assert_eq!(
        fs::read(work.join(".git/rr-cache/user-data/preimage")).unwrap(),
        b"keep this user data\n"
    );
    assert_eq!(snapshot(&work), before);
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn recover_finalizes_git_resolved_conflict_as_one_undoable_merge() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "recover");
    adopt(&work);
    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);
    let before = head(&work);

    assert_eq!(
        history::merge(
            &repo(&work),
            &MergeOptions {
                commit: "topic".to_owned(),
                ..MergeOptions::default()
            }
        )
        .unwrap()
        .status,
        HistoryStatus::Stopped
    );
    fs::write(work.join("base.txt"), b"manual\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "--no-edit"]);
    let finalized = transaction::recover(&recovery(&work)).unwrap();
    assert!(matches!(finalized, RecoveryOutcome::Finalized { .. }));
    assert!(!has_pending(&work));
    let oplog = stdout(&work, &["rev-parse", "HEAD"]);
    assert_ne!(oplog, before);

    let store = RecoveryStore::open(work.join(".git")).unwrap();
    let operation = store.read_operation(store.head().unwrap()).unwrap();
    assert!(matches!(
        &operation.kind,
        git2_core::recovery::OperationKind::Git2(command) if command.starts_with(b"merge")
    ));
    undo::apply(&repo(&work)).unwrap();
    assert_eq!(head(&work), before);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn rebase_two_conflicts_continue_twice_and_undo_restores_original_view() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "rebase");
    fs::write(work.join("second.txt"), b"base\n").unwrap();
    git(&work, &["add", "second.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base second"]);
    adopt(&work);

    // Upstream changes both files; the current branch has two commits, each touching one file.
    git(&work, &["checkout", "--quiet", "-b", "upstream"]);
    fs::write(work.join("base.txt"), b"up-base\n").unwrap();
    fs::write(work.join("second.txt"), b"up-second\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "upstream"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"local-base\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "local base"]);
    fs::write(work.join("second.txt"), b"local-second\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "local second"]);
    let before = head(&work);
    let before_snapshot = snapshot(&work);

    let stopped = history::rebase(
        &repo(&work),
        &RebaseOptions {
            upstream: Some("upstream".to_owned()),
            ..RebaseOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    assert_eq!(stopped.conflicts, vec![bstr::BString::from("base.txt")]);

    fs::write(work.join("base.txt"), b"resolved-base\n").unwrap();
    git(&work, &["add", "base.txt"]);
    let again = history::continue_operation(&recovery(&work), HistoryKind::Rebase).unwrap();
    assert_eq!(again.status, HistoryStatus::Stopped);
    assert_eq!(again.conflicts, vec![bstr::BString::from("second.txt")]);
    assert!(has_pending(&work));

    fs::write(work.join("second.txt"), b"resolved-second\n").unwrap();
    git(&work, &["add", "second.txt"]);
    let finished = history::continue_operation(&recovery(&work), HistoryKind::Rebase).unwrap();
    assert_eq!(finished.status, HistoryStatus::Applied);
    assert_eq!(finished.before_view, stopped.before_view);
    assert!(!has_pending(&work));
    assert_eq!(fs::read(work.join("base.txt")).unwrap(), b"resolved-base\n");
    assert_eq!(
        fs::read(work.join("second.txt")).unwrap(),
        b"resolved-second\n"
    );

    undo::apply(&repo(&work)).unwrap();
    assert_eq!(head(&work), before);
    assert_eq!(snapshot(&work), before_snapshot);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn rebase_onto_replays_onto_the_requested_newbase_and_is_undoable() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "onto");
    adopt(&work);

    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("topic.txt"), b"topic\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic"]);

    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("alt.txt"), b"alt\n").unwrap();
    git(&work, &["add", "alt.txt"]);
    git(&work, &["commit", "--quiet", "-m", "alt"]);
    git(&work, &["branch", "alt"]);
    let before = head(&work);

    // Rebase topic's unique commit onto `alt` instead of its original base (`main`).
    git(&work, &["checkout", "--quiet", "topic"]);
    let outcome = history::rebase(
        &repo(&work),
        &RebaseOptions {
            onto: Some("alt".to_owned()),
            upstream: Some("main".to_owned()),
            ..RebaseOptions::default()
        },
    )
    .unwrap();
    assert_eq!(outcome.status, HistoryStatus::Applied);
    assert!(work.join("topic.txt").exists());
    assert!(work.join("alt.txt").exists());
    assert_eq!(stdout(&work, &["log", "-1", "--format=%s"]), "topic");

    undo::apply(&repo(&work)).unwrap();
    assert!(!work.join("alt.txt").exists());
    assert!(work.join("topic.txt").exists());
    let _ = before;
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn cherry_pick_range_conflict_abort_and_resolve_continue() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "pick");
    fs::write(work.join("other.txt"), b"base\n").unwrap();
    git(&work, &["add", "other.txt"]);
    git(&work, &["commit", "--quiet", "-m", "base other"]);
    adopt(&work);

    let base = head(&work);
    git(&work, &["checkout", "--quiet", "-b", "series"]);
    fs::write(work.join("base.txt"), b"first\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "first"]);
    fs::write(work.join("other.txt"), b"second\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "second"]);
    let tip = head(&work);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"local\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "local"]);
    let before = head(&work);
    let before_snapshot = snapshot(&work);
    let range = format!("{base}..{tip}");

    let stopped = history::cherry_pick(
        &repo(&work),
        &PickOptions {
            commits: vec![range.clone()],
            ..PickOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    assert_eq!(stopped.conflicts, vec![bstr::BString::from("base.txt")]);
    assert!(
        transaction::pending(&recovery(&work))
            .unwrap()
            .unwrap()
            .command
            .starts_with(b"cherry-pick ")
    );

    let aborted = history::abort(&recovery(&work), HistoryKind::CherryPick).unwrap();
    assert_eq!(aborted.status, HistoryStatus::Aborted);
    assert_eq!(snapshot(&work), before_snapshot);
    assert_eq!(head(&work), before);
    assert!(!work.join(".git/CHERRY_PICK_HEAD").exists());

    let stopped = history::cherry_pick(
        &repo(&work),
        &PickOptions {
            commits: vec![range],
            ..PickOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    fs::write(work.join("base.txt"), b"picked resolution\n").unwrap();
    git(&work, &["add", "base.txt"]);
    let finished = history::continue_operation(&recovery(&work), HistoryKind::CherryPick).unwrap();
    assert_eq!(finished.status, HistoryStatus::Applied);
    assert_eq!(finished.before_view, aborted.before_view);
    undo::apply(&repo(&work)).unwrap();
    assert_eq!(snapshot(&work), before_snapshot);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn revert_conflict_abort_then_continue_and_undo() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "revert");
    adopt(&work);
    fs::write(work.join("victim.txt"), b"v1\n").unwrap();
    git(&work, &["add", "victim.txt"]);
    git(&work, &["commit", "--quiet", "-m", "add victim"]);
    let victim = head(&work);

    fs::write(work.join("victim.txt"), b"v2\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "edit victim"]);
    let before = head(&work);
    let before_snapshot = snapshot(&work);

    let options = PickOptions {
        commits: vec![victim.clone()],
        ..PickOptions::default()
    };
    let stopped = history::revert(&repo(&work), &options).unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    assert_eq!(stopped.conflicts, vec![bstr::BString::from("victim.txt")]);
    let aborted = history::abort(&recovery(&work), HistoryKind::Revert).unwrap();
    assert_eq!(aborted.status, HistoryStatus::Aborted);
    assert_eq!(snapshot(&work), before_snapshot);
    assert!(!work.join(".git/REVERT_HEAD").exists());

    let stopped = history::revert(&repo(&work), &options).unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
    git(&work, &["rm", "--quiet", "victim.txt"]);
    let finished = history::continue_operation(&recovery(&work), HistoryKind::Revert).unwrap();
    assert_eq!(finished.status, HistoryStatus::Applied);
    undo::apply(&repo(&work)).unwrap();
    assert_eq!(head(&work), before);
    assert_eq!(snapshot(&work), before_snapshot);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn delegated_failpoints_keep_before_view_and_recover_or_rollback_cleanly() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "failpoint");
    adopt(&work);
    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("topic.txt"), b"topic\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic"]);
    git(&work, &["checkout", "--quiet", "main"]);
    let before = head(&work);

    // Interrupted before the delegated Git child starts: roll back cleanly.
    let injected = history::merge_with_hook(
        &repo(&work),
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
        |failpoint| {
            if failpoint == Failpoint::AfterPrepare {
                Err(Error::Io(std::io::Error::other("injected after_prepare")))
            } else {
                Ok(())
            }
        },
    );
    assert!(injected.is_err());
    assert_eq!(
        transaction::pending(&recovery(&work))
            .unwrap()
            .unwrap()
            .phase,
        PendingPhase::Delegated
    );
    assert!(matches!(
        transaction::rollback(&recovery(&work)).unwrap(),
        RecoveryOutcome::RolledBack { .. }
    ));
    assert_eq!(head(&work), before);
    assert!(!has_pending(&work));

    // Interrupted after Git finished but before the operation was recorded: recover finalizes
    // exactly one undoable merge.
    let injected = history::merge_with_hook(
        &repo(&work),
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
        |failpoint| {
            if failpoint == Failpoint::BeforeFinalize {
                Err(Error::Io(std::io::Error::other("injected before_finalize")))
            } else {
                Ok(())
            }
        },
    );
    assert!(injected.is_err());
    assert!(matches!(
        transaction::recover_with_hook(&recovery(&work), |_| Ok(())).unwrap(),
        RecoveryOutcome::Finalized { .. }
    ));
    assert!(!has_pending(&work));
    undo::apply(&repo(&work)).unwrap();
    assert_eq!(head(&work), before);
    git(&work, &["fsck", "--full", "--strict"]);
}

#[test]
fn refusals_happen_before_any_mutation() {
    let root = tempfile::tempdir().unwrap();

    // Unadopted repository.
    let plain = setup(root.path(), "plain");
    let err = history::merge(
        &repo(&plain),
        &MergeOptions {
            commit: "HEAD".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("not adopted"), "{err}");

    let work = setup(root.path(), "refuse");
    adopt(&work);
    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("topic.txt"), b"topic\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic"]);
    git(&work, &["checkout", "--quiet", "main"]);

    // Unsafe commit tokens are rejected before Git runs and leave no pending record.
    for bad in [
        "--upload-pack=evil",
        "ext::sh -c true",
        "HEAD:refs/git2/leak",
    ] {
        let err = history::merge(
            &repo(&work),
            &MergeOptions {
                commit: bad.to_owned(),
                ..MergeOptions::default()
            },
        )
        .unwrap_err();
        assert!(!has_pending(&work), "{bad} left pending state");
        assert!(err.to_string().contains("unsupported repository"), "{err}");
    }
    let err = history::merge(
        &repo(&work),
        &MergeOptions {
            commit: "no-such-revision".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("does not name a commit"), "{err}");
    assert!(!has_pending(&work));

    // No pending record to continue or abort.
    assert!(
        history::continue_operation(&recovery(&work), HistoryKind::Merge)
            .unwrap_err()
            .to_string()
            .contains("no pending")
    );
    assert!(
        history::abort(&recovery(&work), HistoryKind::Rebase)
            .unwrap_err()
            .to_string()
            .contains("no pending")
    );

    // Foreign, ordinary Git merge in progress is refused before git2 touches anything.
    // Keep a repository handle opened before the foreign state so the refusal comes from the
    // history command's own precondition rather than from ordinary discovery.
    let clean_handle = repo(&work);
    git(&work, &["checkout", "--quiet", "-b", "foreign"]);
    fs::write(work.join("base.txt"), b"foreign\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "foreign"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"local\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "local"]);
    assert!(!git_raw(&work, &["merge", "foreign"]).status.success());
    assert!(work.join(".git/MERGE_HEAD").exists());
    let err = history::merge(
        &clean_handle,
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("already in progress"), "{err}");
    assert!(!has_pending(&work));
    git(&work, &["merge", "--abort"]);
}

#[test]
fn pending_record_blocks_another_start_and_wrong_kind_continue_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "wrong-kind");
    adopt(&work);
    git(&work, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(work.join("topic.txt"), b"topic\n").unwrap();
    git(&work, &["add", "topic.txt"]);
    git(&work, &["commit", "--quiet", "-m", "topic"]);
    git(&work, &["checkout", "--quiet", "main"]);
    let clean_handle = repo(&work);

    // A durable pending record with no conflict state still blocks a second start.
    let injected = history::merge_with_hook(
        &clean_handle,
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
        |failpoint| {
            if failpoint == Failpoint::AfterPrepare {
                Err(Error::Io(std::io::Error::other("injected after_prepare")))
            } else {
                Ok(())
            }
        },
    );
    assert!(injected.is_err());
    assert!(has_pending(&work));
    let err = history::merge(
        &clean_handle,
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("a pending transaction exists"),
        "{err}"
    );
    assert!(matches!(
        transaction::rollback(&recovery(&work)).unwrap(),
        RecoveryOutcome::RolledBack { .. }
    ));
    assert!(!has_pending(&work));

    // Conflicted record: continue/abort must belong to the same command family.
    git(&work, &["checkout", "--quiet", "topic"]);
    fs::write(work.join("base.txt"), b"theirs\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--quiet", "-am", "theirs"]);
    git(&work, &["checkout", "--quiet", "main"]);
    fs::write(work.join("base.txt"), b"ours\n").unwrap();
    git(&work, &["commit", "--quiet", "-am", "ours"]);
    let clean_handle = repo(&work);

    assert_eq!(
        history::merge(
            &clean_handle,
            &MergeOptions {
                commit: "topic".to_owned(),
                ..MergeOptions::default()
            }
        )
        .unwrap()
        .status,
        HistoryStatus::Stopped
    );

    let err = history::merge(
        &clean_handle,
        &MergeOptions {
            commit: "topic".to_owned(),
            ..MergeOptions::default()
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("already in progress"), "{err}");

    let err = history::continue_operation(&recovery(&work), HistoryKind::Revert).unwrap_err();
    assert!(err.to_string().contains("not a `revert`"), "{err}");
    let err = history::abort(&recovery(&work), HistoryKind::CherryPick).unwrap_err();
    assert!(err.to_string().contains("not a `cherry-pick`"), "{err}");

    history::abort(&recovery(&work), HistoryKind::Merge).unwrap();
    assert!(!has_pending(&work));
    git(&work, &["fsck", "--full", "--strict"]);
}

fn stop_conflicted_merge(work: &Path) {
    git(work, &["switch", "-q", "-c", "side"]);
    fs::write(work.join("base.txt"), b"side\n").unwrap();
    git(work, &["commit", "-qam", "side"]);
    git(work, &["switch", "-q", "main"]);
    fs::write(work.join("base.txt"), b"main\n").unwrap();
    git(work, &["commit", "-qam", "main"]);
    adopt(work);
    let stopped = history::merge(
        &repo(work),
        &MergeOptions {
            commit: "side".to_owned(),
            quiet: true,
            ..MergeOptions::default()
        },
    )
    .unwrap();
    assert_eq!(stopped.status, HistoryStatus::Stopped);
}

#[test]
fn merge_abort_leaves_other_worktree_and_conflict_state_intact_on_refusal() {
    let root = tempfile::tempdir().unwrap();
    let work = setup(root.path(), "main");
    let sibling = root.path().join("sibling");
    git(
        &work,
        &[
            "worktree",
            "add",
            "-qb",
            "sibling",
            sibling.to_str().unwrap(),
        ],
    );
    stop_conflicted_merge(&work);
    fs::write(sibling.join("sibling.txt"), b"other worktree\n").unwrap();
    git(&sibling, &["add", "sibling.txt"]);
    git(&sibling, &["commit", "-qm", "sibling"]);
    let sibling_tip = head(&sibling);
    let index = fs::read(work.join(".git/index")).unwrap();
    let merge_head = fs::read(work.join(".git/MERGE_HEAD")).unwrap();

    let error = history::abort(&recovery(&work), HistoryKind::Merge).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("checked out in another worktree")
    );
    assert_eq!(head(&sibling), sibling_tip);
    assert_eq!(fs::read(work.join(".git/index")).unwrap(), index);
    assert_eq!(fs::read(work.join(".git/MERGE_HEAD")).unwrap(), merge_head);
    assert!(has_pending(&work));
}

#[test]
fn merge_resolution_finalizes_with_the_repository_index_format() {
    for format in ["sha1", "sha256"] {
        for manually_finish in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let work = setup_format(root.path(), "repo", format);
            stop_conflicted_merge(&work);
            fs::write(work.join("base.txt"), b"resolved\n").unwrap();
            git(&work, &["add", "base.txt"]);
            assert!(
                !git(&work, &["ls-files", "--resolve-undo"])
                    .stdout
                    .is_empty()
            );
            let pending = recovery(&work);
            if manually_finish {
                git(&work, &["commit", "--no-edit", "--quiet"]);
                assert!(matches!(
                    transaction::recover(&pending).unwrap(),
                    RecoveryOutcome::Finalized { .. }
                ));
            } else {
                let continued = history::continue_operation(&pending, HistoryKind::Merge).unwrap();
                assert_eq!(continued.status, HistoryStatus::Applied);
            }
            assert!(!has_pending(&work));
            repo(&work);
            assert!(
                git(&work, &["ls-files", "--resolve-undo"])
                    .stdout
                    .is_empty()
            );
            git(&work, &["fsck", "--full", "--strict"]);
        }
    }
}

#[test]
fn recover_repairs_the_old_sha256_index_footer_after_a_merge() {
    use sha1::{Digest, Sha1};

    let root = tempfile::tempdir().unwrap();
    let work = setup_format(root.path(), "older-index", "sha256");
    stop_conflicted_merge(&work);
    fs::write(work.join("base.txt"), b"resolved\n").unwrap();
    git(&work, &["add", "base.txt"]);
    git(&work, &["commit", "--no-edit", "--quiet"]);
    let merge_tip = head(&work);
    let index_path = work.join(".git/index");
    let bytes = fs::read(&index_path).unwrap();
    let (index, _) = gix::index::State::from_bytes(
        &bytes,
        std::time::SystemTime::UNIX_EPOCH.into(),
        gix::hash::Kind::Sha256,
        gix::index::decode::Options::default(),
    )
    .unwrap();
    let mut previously_written = Vec::new();
    index
        .write_to(
            &mut previously_written,
            gix::index::write::Options {
                extensions: gix::index::write::Extensions::None,
                skip_hash: false,
            },
        )
        .unwrap();
    let old_checksum = Sha1::digest(&previously_written);
    previously_written.extend_from_slice(&old_checksum);
    fs::write(&index_path, previously_written).unwrap();

    let pending = recovery(&work);
    assert!(matches!(
        transaction::recover(&pending).unwrap(),
        RecoveryOutcome::Finalized { .. }
    ));
    assert_eq!(head(&work), merge_tip);
    assert!(!has_pending(&work));
    repo(&work);
    assert_eq!(git(&work, &["show", ":base.txt"]).stdout, b"resolved\n");
    git(&work, &["fsck", "--full", "--strict"]);
}
