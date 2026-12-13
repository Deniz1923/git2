use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output};

use bstr::BString;
use git2_core::Error;
use git2_core::object::ObjectFormat;
use git2_core::oplog::{self, ChangeSummary, OplogOptions};
use git2_core::recovery::{
    CapturePolicy, ContentId, IdPrefix, MIN_PREFIX_HEX_LEN, Operation, OperationKind, RecordKind,
    RecoveryStore, View,
};
use git2_core::redo;
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::reset::{self, ResetMode};
use git2_core::transaction::{self, Failpoint, RecoveryOutcome, RecoveryRepository};
use git2_core::undo;

fn git_cmd(directory: &Path, arguments: &[&OsStr]) -> Output {
    Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .output()
        .unwrap()
}

fn git(directory: &Path, arguments: &[&str]) -> Vec<u8> {
    let args: Vec<&OsStr> = arguments
        .iter()
        .map(|argument| OsStr::new(*argument))
        .collect();
    let output = git_cmd(directory, &args);
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_bytes(directory: &Path, arguments: &[&OsStr]) {
    let output = git_cmd(directory, arguments);
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet", "-b", "main"]);
    fs::write(directory.path().join("a.txt"), b"v1 a\n").unwrap();
    fs::write(directory.path().join("b.txt"), b"v1 b\n").unwrap();
    git(directory.path(), &["add", "a.txt", "b.txt"]);
    git(directory.path(), &["commit", "-q", "-m", "c1"]);
    fs::write(directory.path().join("a.txt"), b"v2 a\n").unwrap();
    fs::write(directory.path().join("untracked.txt"), b"keep untracked\n").unwrap();
    directory
}

fn oplog_newest_first(store: &RecoveryStore) -> Vec<(ContentId, Operation)> {
    let mut entries = Vec::new();
    let mut cursor = Some(store.head().unwrap());
    while let Some(id) = cursor {
        let operation = store.read_operation(id).unwrap();
        cursor = operation.parent;
        entries.push((id, operation));
    }
    entries
}

fn synthetic_id(suffix: &str) -> ContentId {
    let mut hex = String::from("0123456789ab");
    hex.push_str(suffix);
    hex.push_str(&"0".repeat(64 - 12 - suffix.len()));
    ContentId::from_hex(hex.as_bytes()).unwrap()
}

#[test]
fn prefix_validation_resolves_unique_full_and_ambiguous_candidates() {
    assert!(IdPrefix::parse(&[b'a'; MIN_PREFIX_HEX_LEN - 1]).is_err());
    assert!(IdPrefix::parse(&[b'a'; 65]).is_err());
    assert!(IdPrefix::parse(b"0123456z").is_err());
    let prefix = IdPrefix::parse(b"01234567").unwrap();
    assert_eq!(prefix.as_hex(), "01234567");
    assert_eq!(
        IdPrefix::parse(&[b'A'; 64]).unwrap().as_hex(),
        "a".repeat(64)
    );

    let first = synthetic_id("01");
    let second = synthetic_id("02");
    let shared = IdPrefix::parse(b"0123456789ab").unwrap();
    let error = git2_core::recovery::resolve_from_candidates(
        RecordKind::Operation,
        &shared,
        [first, second],
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("ambiguous operation ID prefix")
            && error.to_string().contains("2 records"),
        "{error}"
    );
    let unique = IdPrefix::parse(b"0123456789ab01").unwrap();
    assert_eq!(
        git2_core::recovery::resolve_from_candidates(RecordKind::View, &unique, [first, second])
            .unwrap(),
        first
    );
    let unknown = IdPrefix::parse(b"0123456789abff").unwrap();
    assert!(
        git2_core::recovery::resolve_from_candidates(RecordKind::View, &unknown, [first, second])
            .unwrap_err()
            .to_string()
            .contains("unknown view ID prefix")
    );
    let full = IdPrefix::parse(first.to_hex().as_bytes()).unwrap();
    assert_eq!(
        git2_core::recovery::resolve_from_candidates(RecordKind::Operation, &full, [second])
            .unwrap(),
        first
    );
}

#[test]
fn store_resolves_abbreviated_operation_and_view_ids_from_disk() {
    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();
    let store = RecoveryStore::open(repository.git_dir()).unwrap();

    let operation_id = store.head().unwrap();
    let view_id = store.current_view().unwrap();
    let operation_prefix = IdPrefix::parse(&operation_id.to_hex().as_bytes()[..12]).unwrap();
    let view_prefix = IdPrefix::parse(&view_id.to_hex().as_bytes()[..8]).unwrap();
    assert_eq!(
        store
            .resolve_prefix(RecordKind::Operation, &operation_prefix)
            .unwrap(),
        operation_id
    );
    assert_eq!(
        store
            .resolve_prefix(RecordKind::View, &view_prefix)
            .unwrap(),
        view_id
    );
    let full_upper = IdPrefix::parse(operation_id.to_hex().to_uppercase().as_bytes()).unwrap();
    assert_eq!(
        store
            .resolve_prefix(RecordKind::Operation, &full_upper)
            .unwrap(),
        operation_id
    );
    let missing = IdPrefix::parse(b"ffffffffffff").unwrap();
    assert!(
        store
            .resolve_prefix(RecordKind::Operation, &missing)
            .unwrap_err()
            .to_string()
            .contains("unknown operation ID prefix")
    );
}

#[test]
fn redo_reapplies_the_undone_view_and_is_undoable() {
    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    let adoption = repository.adopt(AdoptOptions::default()).unwrap();
    let baseline_index = fs::read(directory.path().join(".git/index")).unwrap();
    let baseline_stage = git(directory.path(), &["ls-files", "--stage", "-z"]);

    let reset = reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();
    assert_eq!(fs::read(directory.path().join("a.txt")).unwrap(), b"v1 a\n");
    let undo = undo::apply(&repository).unwrap();
    assert_eq!(undo.restored_view, adoption.view_id);
    assert_eq!(fs::read(directory.path().join("a.txt")).unwrap(), b"v2 a\n");
    assert_eq!(
        fs::read(directory.path().join(".git/index")).unwrap(),
        baseline_index
    );

    let preview = redo::plan(&repository).unwrap();
    assert!(!preview.changes().is_empty());
    assert_eq!(preview.target_view, reset.after_view);
    let redone = redo::apply(&repository).unwrap();
    assert_eq!(redone.restored_view, reset.after_view);
    assert_eq!(fs::read(directory.path().join("a.txt")).unwrap(), b"v1 a\n");
    assert_eq!(
        fs::read(directory.path().join("untracked.txt")).unwrap(),
        b"keep untracked\n"
    );
    assert_eq!(
        git(directory.path(), &["status", "--porcelain=v1", "-z"]),
        b"?? untracked.txt\0"
    );

    let undone_redo = undo::apply(&repository).unwrap();
    assert_eq!(undone_redo.restored_view, adoption.view_id);
    assert_eq!(fs::read(directory.path().join("a.txt")).unwrap(), b"v2 a\n");
    assert_eq!(
        fs::read(directory.path().join(".git/index")).unwrap(),
        baseline_index
    );
    assert_eq!(
        git(directory.path(), &["status", "--porcelain=v1", "-z"]),
        b" M a.txt\0?? untracked.txt\0"
    );
    assert_eq!(
        git(directory.path(), &["ls-files", "--stage", "-z"]),
        baseline_stage
    );

    let store = RecoveryStore::open(repository.git_dir()).unwrap();
    let entries = oplog_newest_first(&store);
    assert_eq!(
        entries
            .iter()
            .filter(|(_, operation)| matches!(&operation.kind, OperationKind::Git2(command) if command.as_slice() == b"redo"))
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|(_, operation)| matches!(&operation.kind, OperationKind::Git2(command) if command.as_slice() == b"undo"))
            .count(),
        2
    );
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn redo_refuses_non_undo_latest_operations_and_divergence() {
    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();

    let no_undo = redo::plan(&repository).unwrap_err().to_string();
    assert!(no_undo.contains("nothing to redo"), "{no_undo}");

    reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();
    let after_mutation = redo::plan(&repository).unwrap_err().to_string();
    assert!(
        after_mutation.contains("nothing to redo") && after_mutation.contains("git2:reset"),
        "{after_mutation}"
    );

    undo::apply(&repository).unwrap();
    assert!(redo::plan(&repository).is_ok());

    // A later mutation replaces the undo at recovery HEAD.
    reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();
    let after_new_mutation = redo::apply(&repository).unwrap_err().to_string();
    assert!(
        after_new_mutation.contains("nothing to redo") && after_new_mutation.contains("git2:reset"),
        "{after_new_mutation}"
    );
}

#[test]
fn redo_refuses_divergence_with_an_actionable_restore_hint() {
    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();
    reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();
    undo::apply(&repository).unwrap();

    fs::write(directory.path().join("a.txt"), b"outside edit\n").unwrap();
    let error = redo::plan(&repository).unwrap_err().to_string();
    assert!(error.contains("diverging scope: worktree"), "{error}");
    assert!(error.contains("git2 restore --view "), "{error}");
    assert!(error.contains("nothing to redo"), "{error}");
}

#[test]
fn undo_divergence_names_scope_and_restore_command() {
    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();
    reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();

    fs::write(directory.path().join("a.txt"), b"outside edit\n").unwrap();
    let error = undo::plan(&repository).unwrap_err().to_string();
    assert!(error.contains("diverged"), "{error}");
    assert!(error.contains("diverging scope: worktree"), "{error}");
    assert!(error.contains("git2 restore --view "), "{error}");
}

#[test]
fn redo_io_failure_recovers_and_rollback_returns_to_the_undo() {
    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();
    reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();
    undo::apply(&repository).unwrap();

    let injected = redo::apply_with_hook(&repository, |failpoint| match failpoint {
        Failpoint::AfterAction(0) => Err(Error::Io(std::io::Error::other("injected redo failure"))),
        _ => Ok(()),
    })
    .unwrap_err();
    assert!(injected.to_string().contains("injected redo failure"));
    let recovery = RecoveryRepository::open(directory.path()).unwrap();
    let outcome = transaction::recover(&recovery).unwrap();
    assert!(
        matches!(outcome, RecoveryOutcome::Finalized { .. }),
        "{outcome:?}"
    );
    assert_eq!(fs::read(directory.path().join("a.txt")).unwrap(), b"v1 a\n");
    let store = RecoveryStore::open(repository.git_dir()).unwrap();
    assert!(oplog_newest_first(&store)
        .iter()
        .any(|(_, operation)| matches!(&operation.kind, OperationKind::Git2(command) if command.as_slice() == b"redo")));
    git(directory.path(), &["fsck", "--full", "--strict"]);

    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();
    reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();
    undo::apply(&repository).unwrap();
    let injected = redo::apply_with_hook(&repository, |failpoint| match failpoint {
        Failpoint::AfterPrepare => {
            Err(Error::Io(std::io::Error::other("injected prepare failure")))
        }
        _ => Ok(()),
    })
    .unwrap_err();
    assert!(injected.to_string().contains("injected prepare failure"));
    let recovery = RecoveryRepository::open(directory.path()).unwrap();
    let outcome = transaction::rollback(&recovery).unwrap();
    assert!(
        matches!(outcome, RecoveryOutcome::RolledBack { .. }),
        "{outcome:?}"
    );
    assert_eq!(fs::read(directory.path().join("a.txt")).unwrap(), b"v2 a\n");
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn oplog_filters_limit_kind_and_since() {
    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();
    reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();
    undo::apply(&repository).unwrap();
    redo::apply(&repository).unwrap();

    let store = RecoveryStore::open(repository.git_dir()).unwrap();
    let all = oplog::read(&store, &OplogOptions::default()).unwrap();
    assert_eq!(all.len(), 4);
    assert_eq!(oplog::kind_label(&all[0].operation.kind), "git2:redo");
    assert_eq!(oplog::kind_label(&all[3].operation.kind), "adopt");

    let limited = oplog::read(
        &store,
        &OplogOptions {
            max_count: Some(2),
            ..OplogOptions::default()
        },
    )
    .unwrap();
    assert_eq!(limited.len(), 2);
    assert_eq!(limited[0].id, all[0].id);
    assert_eq!(
        oplog::read(
            &store,
            &OplogOptions {
                max_count: Some(0),
                ..OplogOptions::default()
            }
        )
        .unwrap()
        .len(),
        0
    );

    let by_kind = |kind: &str| {
        oplog::read(
            &store,
            &OplogOptions {
                kind: Some(oplog::kind_filter(kind)),
                ..OplogOptions::default()
            },
        )
        .unwrap()
    };
    assert_eq!(by_kind("reset --hard HEAD").len(), 1);
    assert_eq!(by_kind("git2:reset --hard HEAD").len(), 1);
    assert_eq!(by_kind("undo").len(), 1);
    assert_eq!(by_kind("git2:undo").len(), 1);
    assert_eq!(by_kind("adopt").len(), 1);
    assert_eq!(by_kind("external-git").len(), 0);
    assert_eq!(by_kind("reset").len(), 0, "kind matching must be exact");

    assert_eq!(oplog::parse_since(b"0").unwrap(), 0);
    assert_eq!(oplog::parse_since(b"1700000000").unwrap(), 1_700_000_000);
    assert_eq!(oplog::parse_since(b"2023-11-14").unwrap(), 1_699_920_000);
    assert_eq!(
        oplog::parse_since(b"2023-11-14T22:13:20Z").unwrap(),
        1_700_000_000
    );
    for invalid in [
        b"yesterday".as_slice(),
        b"2023-13-01",
        b"2023-02-30",
        b"2023-11-14T25:00:00Z",
        b"2023-1-1",
        b"999999999999999999999999",
    ] {
        assert!(oplog::parse_since(invalid).is_err(), "{invalid:?}");
    }

    let since_future = oplog::read(
        &store,
        &OplogOptions {
            since: Some(all[0].operation.timestamp_seconds + 1),
            ..OplogOptions::default()
        },
    )
    .unwrap();
    assert!(since_future.is_empty());
    let since_all = oplog::read(
        &store,
        &OplogOptions {
            since: Some(0),
            ..OplogOptions::default()
        },
    )
    .unwrap();
    assert_eq!(since_all.len(), 4);
}

#[test]
fn oplog_change_summaries_and_output_formats() {
    let directory = init_repo();
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();
    reset::apply(&repository, ResetMode::Hard, "HEAD").unwrap();
    undo::apply(&repository).unwrap();
    redo::apply(&repository).unwrap();
    let store = RecoveryStore::open(repository.git_dir()).unwrap();
    let all = oplog::read(&store, &OplogOptions::default()).unwrap();

    let reset_entry = all
        .iter()
        .find(|entry| oplog::kind_label(&entry.operation.kind) == "git2:reset --hard HEAD")
        .unwrap();
    assert_eq!(
        reset_entry.summary.files_modified,
        vec![BString::from("a.txt")]
    );
    assert!(reset_entry.summary.index_changed);
    assert!(!reset_entry.summary.head_moved);
    assert!(reset_entry.summary.refs_deleted.is_empty());
    assert!(all[3].summary.files_added.is_empty());
    assert!(!all[3].summary.index_changed);

    let default_line = oplog::format_default_line(&all[0]);
    assert_eq!(
        default_line,
        format!(
            "{} {} git2:redo {} -> {}",
            all[0].id,
            all[0].operation.timestamp_seconds,
            all[0].operation.before,
            all[0].operation.after
        )
    );
    assert!(oplog::format_summary_line(&reset_entry.summary).contains("index changed"));
    assert!(oplog::format_summary_line(&reset_entry.summary).contains("~1 modified (a.txt)"));
    assert!(oplog::format_summary_line(&all[3].summary).contains("HEAD unchanged"));

    let oneline = oplog::format_oneline(&all[0]);
    assert!(oneline.starts_with(&all[0].id.to_hex()[..12]), "{oneline}");
    assert_eq!(oneline.split_whitespace().count(), 4, "{oneline}");
    assert!(oneline.contains("files+"), "{oneline}");
    assert!(oneline.ends_with("head:same"), "{oneline}");
}

#[test]
fn change_summary_tracks_ref_additions_updates_deletions_and_head_moves() {
    let git_dir = tempfile::tempdir().unwrap();
    let store = RecoveryStore::initialize(git_dir.path(), CapturePolicy::default()).unwrap();
    let before = View {
        head: BString::from(b"ref: refs/heads/main\n".to_vec()),
        refs: vec![
            (
                BString::from(b"refs/heads/main".to_vec()),
                BString::from(b"old\n".to_vec()),
            ),
            (
                BString::from(b"refs/heads/gone".to_vec()),
                BString::from(b"x\n".to_vec()),
            ),
        ],
        index: None,
        files: Vec::new(),
        object_format: ObjectFormat::Sha1,
        ref_storage: git2_core::recovery::RefStorage::Files,
        retained_objects: Vec::new(),
        shallow_oids: Vec::new(),
        conflict_pseudo: Vec::new(),
    };
    let after = View {
        head: BString::from(b"0123456789012345678901234567890123456789\n".to_vec()),
        refs: vec![
            (
                BString::from(b"refs/heads/added".to_vec()),
                BString::from(b"y\n".to_vec()),
            ),
            (
                BString::from(b"refs/heads/main".to_vec()),
                BString::from(b"new\n".to_vec()),
            ),
        ],
        index: None,
        files: Vec::new(),
        object_format: ObjectFormat::Sha1,
        ref_storage: git2_core::recovery::RefStorage::Files,
        retained_objects: Vec::new(),
        shallow_oids: Vec::new(),
        conflict_pseudo: Vec::new(),
    };
    let before_id = store.put_view(&before).unwrap();
    let after_id = store.put_view(&after).unwrap();

    let summary = ChangeSummary::between(&store, before_id, after_id).unwrap();
    assert!(summary.head_moved);
    assert!(!summary.index_changed);
    assert_eq!(summary.refs_added, vec![BString::from("refs/heads/added")]);
    assert_eq!(summary.refs_updated, vec![BString::from("refs/heads/main")]);
    assert_eq!(summary.refs_deleted, vec![BString::from("refs/heads/gone")]);
    assert_eq!(
        oplog::format_summary_line(&summary),
        "  summary: files +0 added, ~0 modified, -0 removed; index unchanged; \
         refs +1 added (refs/heads/added), ~1 updated (refs/heads/main), -1 deleted (refs/heads/gone); HEAD moved"
    );
}

#[test]
fn oplog_summaries_escape_byte_paths_and_truncate_long_lists() {
    let directory = tempfile::tempdir().unwrap();
    git(
        directory.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    let odd_name = OsStr::from_bytes(b"odd_\xff name.txt");
    fs::write(directory.path().join(odd_name), b"v1\n").unwrap();
    git_bytes(
        directory.path(),
        &[OsStr::new("add"), OsStr::new("--"), odd_name],
    );
    git(
        directory.path(),
        &["commit", "-q", "-m", "odd path baseline"],
    );
    let repository = LocalRepository::discover(directory.path()).unwrap();
    repository.adopt(AdoptOptions::default()).unwrap();
    fs::write(directory.path().join(odd_name), b"v2\n").unwrap();
    repository.checkpoint().unwrap();

    let store = RecoveryStore::open(repository.git_dir()).unwrap();
    let entries = oplog::read(&store, &OplogOptions::default()).unwrap();
    let checkpoint = entries
        .iter()
        .find(|entry| oplog::kind_label(&entry.operation.kind) == "git2:checkpoint")
        .unwrap();
    assert_eq!(
        checkpoint.summary.files_modified,
        vec![BString::from(odd_name.as_bytes())]
    );
    let summary = oplog::format_summary_line(&checkpoint.summary);
    assert!(summary.contains("\"odd_\\xff name.txt\""), "{summary}");

    let mut many = checkpoint.summary.clone();
    many.files_modified = (0..7)
        .map(|index| BString::from(format!("file-{index}.txt")))
        .collect();
    let truncated = oplog::format_summary_line(&many);
    assert!(
        truncated.contains("~7 modified (file-0.txt, file-1.txt, file-2.txt, file-3.txt, file-4.txt, ... and 2 more)"),
        "{truncated}"
    );
}

#[test]
fn undo_and_redo_refuse_edits_after_operation_selection() {
    let dir = init_repo();
    let root = dir.path();
    let repo = LocalRepository::discover(root).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    reset::apply(&repo, ResetMode::Hard, "HEAD").unwrap();
    let path = root.join("a.txt");
    for run_redo in [false, true] {
        let before = fs::read(&path).unwrap();
        let edit_after_selection = |point| {
            if point == Failpoint::BeforeRestorePlan {
                fs::write(&path, b"concurrent edit\n").unwrap();
            }
            Ok(())
        };
        let error = if run_redo {
            redo::apply_with_hook(&repo, edit_after_selection).unwrap_err()
        } else {
            undo::apply_with_hook(&repo, edit_after_selection).unwrap_err()
        };
        assert!(
            error
                .to_string()
                .contains("repository changed during capture")
        );
        assert_eq!(fs::read(&path).unwrap(), b"concurrent edit\n");
        assert!(
            transaction::pending(&RecoveryRepository::open(root).unwrap())
                .unwrap()
                .is_none()
        );
        fs::write(&path, before).unwrap();
        if !run_redo {
            undo::apply(&repo).unwrap();
        }
    }
}

#[test]
fn capped_oplog_does_not_read_older_operations() {
    let dir = init_repo();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let baseline = repo.adopt(AdoptOptions::default()).unwrap();
    let tip = repo.checkpoint_with_message(Some(b"tip")).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let old = baseline.operation_id.to_hex();
    fs::remove_file(
        store
            .root()
            .join("operations")
            .join(&old[..2])
            .join(&old[2..]),
    )
    .unwrap();
    let options = |count| OplogOptions {
        max_count: count,
        ..OplogOptions::default()
    };
    assert_eq!(
        oplog::read(&store, &options(Some(1))).unwrap()[0].id,
        tip.operation_id
    );
    assert!(oplog::read(&store, &options(None)).is_err());
}
