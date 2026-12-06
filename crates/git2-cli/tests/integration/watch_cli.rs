use std::fs;
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use git2_core::json::{self, JsonValue};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "watch cli")
        .env("GIT_AUTHOR_EMAIL", "watch-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "watch cli")
        .env("GIT_COMMITTER_EMAIL", "watch-cli@example.invalid")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn git2(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_git2"))
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "watch cli")
        .env("GIT_AUTHOR_EMAIL", "watch-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "watch cli")
        .env("GIT_COMMITTER_EMAIL", "watch-cli@example.invalid")
        .output()
        .expect("run git2")
}

fn spawn_watch(dir: &Path, extra_args: &[&str]) -> Child {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.arg("watch")
        .args(extra_args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd.spawn().expect("spawn git2 watch")
}

fn parse_json(bytes: &[u8]) -> Vec<(String, JsonValue)> {
    let raw = String::from_utf8_lossy(bytes);
    let val = json::parse(raw.trim_end_matches('\n').as_bytes())
        .unwrap_or_else(|e| panic!("invalid json ({e}): {raw}"));
    match val {
        JsonValue::Object(pairs) => pairs,
        other => panic!("expected object, got {other:?}"),
    }
}

fn field<'a>(pairs: &'a [(String, JsonValue)], key: &str) -> Option<&'a JsonValue> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

#[test]
fn watch_cli_lifecycle_auto_checkpoint_oplog_undo_and_stop() {
    let dir = TempDir::new().unwrap();
    git(dir.path(), &["init", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "watch cli"]);
    git(
        dir.path(),
        &["config", "user.email", "watch-cli@example.invalid"],
    );
    fs::write(dir.path().join("note.txt"), b"v0\n").unwrap();
    git(dir.path(), &["add", "note.txt"]);
    git(dir.path(), &["commit", "-m", "init"]);
    assert!(git2(dir.path(), &["adopt"]).status.success());

    // Initially watch is not running.
    let before_st = parse_json(&git2(dir.path(), &["watch", "--status", "--json"]).stdout);
    assert_eq!(field(&before_st, "running"), Some(&JsonValue::Bool(false)));

    let child = spawn_watch(
        dir.path(),
        &[
            "--debounce-ms",
            "80",
            "--max-checkpoints-per-min",
            "12",
            "--json",
        ],
    );

    // Wait for daemon readiness.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let out = git2(dir.path(), &["watch", "--status", "--json"]);
        if out.status.success() {
            let st = parse_json(&out.stdout);
            if field(&st, "running") == Some(&JsonValue::Bool(true)) {
                break;
            }
        }
        assert!(Instant::now() < deadline, "git2 watch did not become ready");
        std::thread::sleep(Duration::from_millis(20));
    }

    // Write edit and wait for debounced `git2:watch` checkpoint.
    fs::write(dir.path().join("note.txt"), b"edited under watch\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let st = parse_json(&git2(dir.path(), &["watch", "--status", "--json"]).stdout);
        if matches!(field(&st, "checkpoints_recorded"), Some(JsonValue::Uint(n)) if *n >= 1) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "git2 watch did not checkpoint edit"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Oplog filters by `--kind watch`.
    let oplog = git2(dir.path(), &["oplog", "--kind", "watch", "--json"]);
    assert!(oplog.status.success());
    let op_map = parse_json(&oplog.stdout);
    assert!(matches!(
        field(&op_map, "entries"),
        Some(JsonValue::Array(items)) if !items.is_empty()
    ));

    // Verify succeeds while daemon is live.
    let verify = git2(dir.path(), &["verify", "--json"]);
    assert!(verify.status.success());
    let v_map = parse_json(&verify.stdout);
    assert_eq!(field(&v_map, "ok"), Some(&JsonValue::Bool(true)));

    // Undo restores note.txt back to v0.
    let undo = git2(dir.path(), &["undo"]);
    assert!(
        undo.status.success(),
        "undo failed: {}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert_eq!(fs::read(dir.path().join("note.txt")).unwrap(), b"v0\n");

    // Stop daemon cleanly via CLI and inspect final summary JSON.
    let stop = git2(dir.path(), &["watch", "--stop", "--json"]);
    assert!(stop.status.success());
    let stop_map = parse_json(&stop.stdout);
    assert_eq!(field(&stop_map, "stopped"), Some(&JsonValue::Bool(true)));

    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "watch child stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let summary = parse_json(&output.stdout);
    assert_eq!(
        field(&summary, "command"),
        Some(&JsonValue::string("watch"))
    );
    assert_eq!(field(&summary, "ok"), Some(&JsonValue::Bool(true)));

    let after_st = parse_json(&git2(dir.path(), &["watch", "--status", "--json"]).stdout);
    assert_eq!(field(&after_st, "running"), Some(&JsonValue::Bool(false)));
}
