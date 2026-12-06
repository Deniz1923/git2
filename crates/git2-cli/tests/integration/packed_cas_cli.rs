use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use git2_core::json::{self, JsonValue};
use git2_core::recovery::{ContentId, RecoveryStore};
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "packed cas cli")
        .env("GIT_AUTHOR_EMAIL", "packed-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "packed cas cli")
        .env("GIT_COMMITTER_EMAIL", "packed-cli@example.invalid")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn git2_with_env(dir: &Path, args: &[&str], env_overrides: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_git2"));
    cmd.args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "packed cas cli")
        .env("GIT_AUTHOR_EMAIL", "packed-cli@example.invalid")
        .env("GIT_COMMITTER_NAME", "packed cas cli")
        .env("GIT_COMMITTER_EMAIL", "packed-cli@example.invalid");
    for (k, v) in env_overrides {
        cmd.env(k, v);
    }
    cmd.output().expect("run git2")
}

fn git2(dir: &Path, args: &[&str]) -> Output {
    git2_with_env(dir, args, &[])
}

fn init_adopted_repo() -> TempDir {
    let dir = TempDir::new().expect("tempdir");
    git(dir.path(), &["init", "-b", "main"]);
    git(dir.path(), &["config", "user.name", "packed cas cli"]);
    git(
        dir.path(),
        &["config", "user.email", "packed-cli@example.invalid"],
    );
    fs::write(dir.path().join("README.md"), b"hello packed world\n").unwrap();
    git(dir.path(), &["add", "README.md"]);
    git(dir.path(), &["commit", "-m", "initial"]);

    let adopt = git2(dir.path(), &["adopt"]);
    assert!(
        adopt.status.success(),
        "adopt failed: {}",
        String::from_utf8_lossy(&adopt.stderr)
    );
    dir
}

fn parse_json(bytes: &[u8]) -> Vec<(String, JsonValue)> {
    let trimmed = String::from_utf8_lossy(bytes);
    let value = json::parse(trimmed.trim_end_matches('\n').as_bytes())
        .unwrap_or_else(|e| panic!("invalid json ({e}): {trimmed}"));
    match value {
        JsonValue::Object(pairs) => pairs,
        other => panic!("expected json object, got: {other:?}"),
    }
}

fn field<'a>(pairs: &'a [(String, JsonValue)], key: &str) -> Option<&'a JsonValue> {
    pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

#[test]
fn sidecar_migrate_upgrades_format_4_and_packs_cas() {
    let repo = init_adopted_repo();
    let payload: Vec<u8> = (0..180_000_usize)
        .map(|i| u8::try_from((i * 17 + i / 512) & 0xff).unwrap())
        .collect();
    fs::write(repo.path().join("large.bin"), &payload).unwrap();
    let ckpt = git2(repo.path(), &["checkpoint", "-m", "large"]);
    assert!(ckpt.status.success());

    // Simulate a Format 4 sidecar cleanly: downgrade format file and drop Format 5 dirs.
    let sidecar_root = repo.path().join(".git/git2");
    fs::write(sidecar_root.join("format"), b"4\n").unwrap();
    if sidecar_root.join("packs").exists() {
        fs::remove_dir_all(sidecar_root.join("packs")).unwrap();
    }
    if sidecar_root.join("recipes").exists() {
        fs::remove_dir_all(sidecar_root.join("recipes")).unwrap();
    }

    // Normal commands refuse Format 4 with explicit migration guidance.
    let status_refused = git2(repo.path(), &["status"]);
    assert!(!status_refused.status.success());
    let stderr = String::from_utf8_lossy(&status_refused.stderr);
    assert!(
        stderr.contains("git2 sidecar migrate"),
        "expected migration hint, got: {stderr}"
    );

    let storage_refused = git2(repo.path(), &["storage"]);
    assert!(!storage_refused.status.success());

    // Dry-run does not mutate the format file.
    let dry = git2(
        repo.path(),
        &["sidecar", "migrate", "--pack", "--dry-run", "--json"],
    );
    assert!(
        dry.status.success(),
        "dry-run migrate failed: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    assert_eq!(fs::read(sidecar_root.join("format")).unwrap(), b"4\n");
    let dry_map = parse_json(&dry.stdout);
    assert_eq!(field(&dry_map, "dry_run"), Some(&JsonValue::Bool(true)));
    assert_eq!(field(&dry_map, "from_format"), Some(&JsonValue::Uint(4)));
    assert_eq!(field(&dry_map, "to_format"), Some(&JsonValue::Uint(5)));

    // Actual migration upgrades format to 5\n and packs >= 64 KiB CAS payloads.
    let migrate = git2(repo.path(), &["sidecar", "migrate", "--pack", "--json"]);
    assert!(
        migrate.status.success(),
        "migrate failed: {}",
        String::from_utf8_lossy(&migrate.stderr)
    );
    assert_eq!(fs::read(sidecar_root.join("format")).unwrap(), b"5\n");
    let mig_map = parse_json(&migrate.stdout);
    assert_eq!(
        field(&mig_map, "command"),
        Some(&JsonValue::string("sidecar"))
    );
    assert_eq!(
        field(&mig_map, "subcommand"),
        Some(&JsonValue::string("migrate"))
    );
    assert_eq!(
        field(&mig_map, "already_migrated"),
        Some(&JsonValue::Bool(false))
    );
    assert!(matches!(field(&mig_map, "packed_records"), Some(JsonValue::Uint(n)) if *n >= 1));

    // Verify succeeds and reports checked packs/recipes.
    let verify = git2(repo.path(), &["verify", "--json"]);
    assert!(
        verify.status.success(),
        "verify failed: {}",
        String::from_utf8_lossy(&verify.stderr)
    );
    let v_map = parse_json(&verify.stdout);
    assert_eq!(field(&v_map, "ok"), Some(&JsonValue::Bool(true)));
    assert!(matches!(field(&v_map, "packs_checked"), Some(JsonValue::Uint(n)) if *n >= 1));
    assert!(matches!(field(&v_map, "recipes_checked"), Some(JsonValue::Uint(n)) if *n >= 1));

    // Re-running migrate is idempotent.
    let second = git2(repo.path(), &["sidecar", "migrate", "--json"]);
    assert!(second.status.success());
    let s_map = parse_json(&second.stdout);
    assert_eq!(
        field(&s_map, "already_migrated"),
        Some(&JsonValue::Bool(true))
    );
    assert_eq!(
        RecoveryStore::open(repo.path().join(".git"))
            .unwrap()
            .read_content(ContentId::for_bytes(&payload))
            .unwrap(),
        payload
    );
}

#[test]
fn native_repack_runs_with_empty_path_and_preserves_undo() {
    let repo = init_adopted_repo();
    // Create a packed-refs file before recording the commit to confirm native repack never touches it.
    let head_sha = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    fs::write(
        repo.path().join(".git/packed-refs"),
        format!("# pack-refs with: peeled fully-peeled sorted\n{head_sha} refs/heads/keep\n"),
    )
    .unwrap();
    let packed_refs_before = fs::read(repo.path().join(".git/packed-refs")).unwrap();
    assert!(
        git2(repo.path(), &["checkpoint", "-m", "record keep packed-ref"])
            .status
            .success()
    );

    for i in 0..5 {
        fs::write(
            repo.path().join(format!("file_{i}.txt")),
            format!("content line {i}\n").repeat(20),
        )
        .unwrap();
        let add = git2(repo.path(), &["add", &format!("file_{i}.txt")]);
        assert!(add.status.success());
        let commit = git2(repo.path(), &["commit", "-m", &format!("commit {i}")]);
        assert!(commit.status.success());
    }

    // Run native repack completely offline (PATH="").
    let repack = git2_with_env(
        repo.path(),
        &["repack", "-a", "-d", "--json"],
        &[("PATH", "")],
    );
    assert!(
        repack.status.success(),
        "repack failed: {}",
        String::from_utf8_lossy(&repack.stderr)
    );
    let r_map = parse_json(&repack.stdout);
    assert_eq!(field(&r_map, "command"), Some(&JsonValue::string("repack")));
    assert_eq!(field(&r_map, "ok"), Some(&JsonValue::Bool(true)));
    assert!(matches!(field(&r_map, "objects_packed"), Some(JsonValue::Uint(n)) if *n >= 6));
    assert!(matches!(
        field(&r_map, "pack_id"),
        Some(JsonValue::String(_))
    ));

    // packed-refs untouched and upstream git fsck validates our native packfile.
    assert_eq!(
        fs::read(repo.path().join(".git/packed-refs")).unwrap(),
        packed_refs_before
    );
    git(repo.path(), &["fsck", "--full", "--strict"]);

    // Immediate git2 undo still rolls back the last commit cleanly!
    let head_before_undo = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    let undo = git2(repo.path(), &["undo"]);
    assert!(
        undo.status.success(),
        "undo after repack failed: {}",
        String::from_utf8_lossy(&undo.stderr)
    );
    let head_after_undo = git(repo.path(), &["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(head_after_undo, head_before_undo);
    assert_eq!(
        git(repo.path(), &["log", "-1", "--pretty=%s"]).trim(),
        "commit 3"
    );
}

#[test]
fn maintenance_and_gc_pack_report_packed_storage_metrics() {
    let repo = init_adopted_repo();
    let mut blob = vec![b'A'; 90_000];
    fs::write(repo.path().join("asset.bin"), &blob).unwrap();
    assert!(
        git2(repo.path(), &["checkpoint", "-m", "v1"])
            .status
            .success()
    );

    blob[45_000] = b'B';
    fs::write(repo.path().join("asset.bin"), &blob).unwrap();
    assert!(
        git2(repo.path(), &["checkpoint", "-m", "v2"])
            .status
            .success()
    );

    // gc --pack compacts >= 64 KiB loose CAS records into packs/ + recipes/.
    let gc = git2(repo.path(), &["gc", "--pack"]);
    assert!(
        gc.status.success(),
        "gc --pack failed: {}",
        String::from_utf8_lossy(&gc.stderr)
    );

    let storage_porcelain = git2(repo.path(), &["storage", "--porcelain"]);
    assert!(storage_porcelain.status.success());
    let porcelain_text = String::from_utf8_lossy(&storage_porcelain.stdout);
    assert!(porcelain_text.contains("packed_cas_bytes "));
    assert!(porcelain_text.contains("pack_count "));
    assert!(porcelain_text.contains("recipe_count "));
    assert!(porcelain_text.contains("dedup_logical_bytes "));

    let storage_json = git2(repo.path(), &["storage", "--json"]);
    assert!(storage_json.status.success());
    let s_map = parse_json(&storage_json.stdout);
    assert!(matches!(field(&s_map, "pack_count"), Some(JsonValue::Uint(n)) if *n >= 1));
    assert!(matches!(field(&s_map, "recipe_count"), Some(JsonValue::Uint(n)) if *n >= 1));
    assert!(matches!(field(&s_map, "packed_cas_bytes"), Some(JsonValue::Uint(n)) if *n > 0));
    assert!(matches!(
        field(&s_map, "dedup_logical_bytes"),
        Some(JsonValue::Uint(n)) if *n >= 180_000
    ));

    // maintenance runs native repack, sidecar compaction, and verify end-to-end.
    let maint = git2(repo.path(), &["maintenance", "--json"]);
    assert!(
        maint.status.success(),
        "maintenance failed: {}",
        String::from_utf8_lossy(&maint.stderr)
    );
    let m_map = parse_json(&maint.stdout);
    assert_eq!(
        field(&m_map, "command"),
        Some(&JsonValue::string("maintenance"))
    );
    assert_eq!(field(&m_map, "ok"), Some(&JsonValue::Bool(true)));
    assert_eq!(field(&m_map, "verified"), Some(&JsonValue::Bool(true)));
    assert!(matches!(
        field(&m_map, "repack"),
        Some(JsonValue::Object(_))
    ));
}
