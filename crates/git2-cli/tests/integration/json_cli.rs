use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::json::{self, JsonValue};

fn git(dir: &Path, args: &[&str]) -> Output {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git2(dir: &Path, args: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.current_dir(dir).args(args);
    cmd.output().unwrap()
}

fn parse_json(output: &Output) -> JsonValue {
    let raw = String::from_utf8(output.stdout.clone()).unwrap_or_else(|e| {
        panic!(
            "stdout not UTF-8: {e}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(
        raw.lines().count(),
        1,
        "expected single-line JSON document, got: {raw}"
    );
    json::parse(raw.trim_end_matches('\n').as_bytes())
        .unwrap_or_else(|e| panic!("invalid JSON: {e}\nraw: {raw}"))
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "--quiet", "-b", "main"]);
    git(root, &["config", "user.name", "CLI Tester"]);
    git(root, &["config", "user.email", "cli@example.invalid"]);
    fs::write(root.join("base.txt"), b"one\ntwo\n").unwrap();
    git(root, &["add", "base.txt"]);
    git(root, &["commit", "--quiet", "-m", "initial"]);
    assert!(git2(root, &["adopt"]).status.success());
    dir
}

#[test]
fn cli_json_inspection_status_oplog_storage_gc_verify_diff_show() {
    let dir = init_repo();
    let root = dir.path();

    let raw_name = OsString::from_vec(b"odd_\xfe\t\n.bin".to_vec());
    fs::write(root.join(&raw_name), b"alpha\nbeta\n").unwrap();

    // `status --json` preserves raw non-UTF-8 paths losslessly alongside `utf8: null`.
    let status = parse_json(&git2(root, &["status", "--json"]));
    assert_eq!(
        status.get("schema_version").and_then(JsonValue::as_u64),
        Some(1)
    );
    assert_eq!(
        status.get("command").and_then(JsonValue::as_str),
        Some("status")
    );
    assert_eq!(status.get("ok"), Some(&JsonValue::Bool(true)));
    let entries = status.get("entries").and_then(JsonValue::as_array).unwrap();
    let path_obj = entries[0].get("path").unwrap();
    assert_eq!(path_obj.get("utf8"), Some(&JsonValue::Null));
    assert_eq!(
        path_obj.get("hex").and_then(JsonValue::as_str),
        Some("6f64645ffe090a2e62696e")
    );

    // `checkpoint --tag ... -m ... --json`
    let cp1 = parse_json(&git2(
        root,
        &[
            "checkpoint",
            "-m",
            "tagged session",
            "--tag",
            "snap-1",
            "--json",
        ],
    ));
    assert_eq!(cp1.get("tag").and_then(JsonValue::as_str), Some("snap-1"));

    // Modify file, stage, commit, and verify `--force` tag update + `--list-tags`.
    fs::write(root.join("base.txt"), b"one\ntwo\nthree\n").unwrap();
    assert!(git2(root, &["add", "base.txt"]).status.success());
    let diff_stat = parse_json(&git2(root, &["diff", "--staged", "--stat", "--json"]));
    assert_eq!(
        diff_stat.get("total_added").and_then(JsonValue::as_u64),
        Some(1)
    );
    assert!(git2(root, &["commit", "-m", "add three"]).status.success());

    let cp2 = parse_json(&git2(root, &["checkpoint", "--tag", "snap-2", "--json"]));
    assert_eq!(cp2.get("tag").and_then(JsonValue::as_str), Some("snap-2"));

    let tags_list = parse_json(&git2(root, &["checkpoint", "--list-tags", "--json"]));
    assert_eq!(
        tags_list
            .get("tags")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        2
    );

    // `show --view <tag> --json` and `diff --view <tag1> <tag2> --stat --json`.
    let show_meta = parse_json(&git2(root, &["show", "--view", "snap-1", "--json"]));
    assert_eq!(
        show_meta.get("scope").and_then(JsonValue::as_str),
        Some("view")
    );
    let diff_views = parse_json(&git2(
        root,
        &["diff", "--view", "snap-1", "snap-2", "--stat", "--json"],
    ));
    assert_eq!(
        diff_views.get("mode").and_then(JsonValue::as_str),
        Some("view")
    );
    assert_eq!(
        diff_views.get("total_added").and_then(JsonValue::as_u64),
        Some(1)
    );
}

#[test]
fn cli_json_storage_gc_oplog_verify_restore_and_flag_conflicts() {
    let dir = init_repo();
    let root = dir.path();

    fs::write(root.join("note.txt"), b"v1\n").unwrap();
    assert!(
        git2(root, &["checkpoint", "--tag", "note-v1"])
            .status
            .success()
    );
    fs::write(root.join("note.txt"), b"v2 live\n").unwrap();

    let oplog = parse_json(&git2(root, &["oplog", "--json"]));
    assert_eq!(
        oplog.get("command").and_then(JsonValue::as_str),
        Some("oplog")
    );
    assert!(
        oplog
            .get("entries")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len()
            >= 2
    );

    let storage = parse_json(&git2(root, &["storage", "--json"]));
    assert_eq!(
        storage.get("tags_count").and_then(JsonValue::as_u64),
        Some(1)
    );

    let gc_dry = parse_json(&git2(root, &["gc", "--dry-run", "--json"]));
    assert_eq!(gc_dry.get("dry_run"), Some(&JsonValue::Bool(true)));

    let verify_ok = parse_json(&git2(root, &["verify", "--json"]));
    assert_eq!(verify_ok.get("ok"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        verify_ok.get("tags_checked").and_then(JsonValue::as_u64),
        Some(1)
    );

    // Surgical restore by tag name + `--json`
    let restored = parse_json(&git2(
        root,
        &["restore", "--view", "note-v1", "--json", "--", "note.txt"],
    ));
    assert_eq!(
        restored.get("mode").and_then(JsonValue::as_str),
        Some("view_paths")
    );
    assert_eq!(fs::read(root.join("note.txt")).unwrap(), b"v1\n");

    let del = parse_json(&git2(
        root,
        &["checkpoint", "--delete-tag", "note-v1", "--json"],
    ));
    assert_eq!(
        del.get("deleted_tag").and_then(JsonValue::as_str),
        Some("note-v1")
    );

    // Flag validations keep exit code 2 (`diff --json` without `--stat`, `show --json` without `--view`).
    assert_eq!(git2(root, &["diff", "--json"]).status.code(), Some(2));
    assert_eq!(git2(root, &["show", "--json"]).status.code(), Some(2));
}

#[test]
fn cli_json_structured_exit_codes_for_conflict_pending_diverged_corrupt_and_horizon() {
    let dir = init_repo();
    let root = dir.path();

    // 1) Divergence exit code (4) on `undo --json` after an untracked external edit.
    fs::write(root.join("base.txt"), b"committed\n").unwrap();
    assert!(git2(root, &["add", "base.txt"]).status.success());
    assert!(git2(root, &["commit", "-m", "second"]).status.success());
    fs::write(root.join("outside.txt"), b"external change\n").unwrap();

    let diverged = git2(root, &["undo", "--json"]);
    assert_eq!(diverged.status.code(), Some(4));
    let div_json = parse_json(&diverged);
    assert_eq!(div_json.get("ok"), Some(&JsonValue::Bool(false)));
    assert_eq!(
        div_json
            .get("error")
            .unwrap()
            .get("code")
            .and_then(JsonValue::as_str),
        Some("diverged")
    );
    assert!(
        !div_json
            .get("error")
            .unwrap()
            .get("recovery_commands")
            .and_then(JsonValue::as_array)
            .unwrap()
            .is_empty()
    );

    // 2) Conflict exit code (1) + pending exit code (3).
    fs::remove_file(root.join("outside.txt")).unwrap();
    git(root, &["checkout", "--quiet", "-b", "topic"]);
    fs::write(root.join("base.txt"), b"topic edit\n").unwrap();
    git(root, &["commit", "--quiet", "-am", "topic"]);
    git(root, &["checkout", "--quiet", "main"]);
    fs::write(root.join("base.txt"), b"main edit\n").unwrap();
    git(root, &["commit", "--quiet", "-am", "main edit"]);

    let merged = git2(root, &["merge", "topic", "--json"]);
    assert_eq!(merged.status.code(), Some(1));
    let merge_json = parse_json(&merged);
    assert_eq!(
        merge_json.get("status").and_then(JsonValue::as_str),
        Some("stopped")
    );
    assert_eq!(
        merge_json
            .get("error")
            .unwrap()
            .get("code")
            .and_then(JsonValue::as_str),
        Some("conflict")
    );

    let rec_status = parse_json(&git2(root, &["recover", "--status", "--json"]));
    let pending = rec_status.get("pending").unwrap();
    assert_eq!(pending.get("conflict_state"), Some(&JsonValue::Bool(true)));
    assert_eq!(
        pending
            .get("conflicts")
            .and_then(JsonValue::as_array)
            .unwrap()
            .len(),
        1
    );

    let blocked = git2(root, &["checkpoint", "--json"]);
    assert_eq!(blocked.status.code(), Some(3));
    let pending_err = parse_json(&blocked);
    assert_eq!(
        pending_err
            .get("error")
            .unwrap()
            .get("code")
            .and_then(JsonValue::as_str),
        Some("pending_transaction")
    );

    let aborted = parse_json(&git2(root, &["merge", "--abort", "--json"]));
    assert_eq!(
        aborted.get("status").and_then(JsonValue::as_str),
        Some("aborted")
    );
}

#[test]
fn cli_json_horizon_and_corrupt_exit_codes() {
    use git2_core::recovery::{Operation, OperationKind, RecoveryStore};
    use git2_core::repository::LocalRepository;

    let dir = init_repo();
    let root = dir.path();
    fs::write(root.join("base.txt"), b"edited\n").unwrap();
    assert!(git2(root, &["add", "base.txt"]).status.success());
    assert!(git2(root, &["commit", "-m", "second"]).status.success());

    // Push an empty external-git op and truncate history there with `gc --keep-last 1`,
    // so `undo --json` refuses to cross the horizon with exit code 6.
    let repo = LocalRepository::discover(root).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let parent = store.head().unwrap();
    let view = store.current_view().unwrap();
    let stat_only = store
        .put_operation(&Operation {
            parent: Some(parent),
            before: view,
            after: view,
            kind: OperationKind::ExternalGit,
            timestamp_seconds: 1,
            message: None,
        })
        .unwrap();
    store.set_head(stat_only).unwrap();

    // Horizon exit code (6) on `undo --json` after `gc --keep-last 1`.
    assert!(git2(root, &["gc", "--keep-last", "1"]).status.success());
    let horizon = git2(root, &["undo", "--json"]);
    assert_eq!(horizon.status.code(), Some(6));
    assert_eq!(
        parse_json(&horizon)
            .get("error")
            .unwrap()
            .get("code")
            .and_then(JsonValue::as_str),
        Some("horizon_reached")
    );

    // 4) Corrupt recovery store exit code (5) on `verify --json`.
    let fanout = fs::read_dir(root.join(".git/git2/views"))
        .unwrap()
        .find_map(Result::ok)
        .unwrap()
        .path();
    let view_file = fs::read_dir(&fanout)
        .unwrap()
        .find_map(Result::ok)
        .unwrap()
        .path();
    fs::write(view_file, b"corrupt").unwrap();
    let broken = git2(root, &["verify", "--json"]);
    assert_eq!(broken.status.code(), Some(5));
    assert_eq!(parse_json(&broken).get("ok"), Some(&JsonValue::Bool(false)));
}
