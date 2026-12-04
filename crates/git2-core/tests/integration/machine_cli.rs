use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::process::Command;

use git2_core::diff::{self, DiffOptions};
use git2_core::gc::{self, Options as GcOptions};
use git2_core::json::{self, JsonValue, SCHEMA_VERSION};
use git2_core::recovery::{RecoveryStore, validate_tag_name};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::restore;
use git2_core::sidecar;
use git2_core::stage;
use git2_core::transaction::RecoveryRepository;
use git2_core::verify;
use git2_core::view_inspect::{self, ViewDiffOptions, ViewRenderOptions};

fn git(dir: &Path, args: &[&str]) {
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
}

fn init_repo() -> (tempfile::TempDir, LocalRepository) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "--quiet", "-b", "main"]);
    git(root, &["config", "user.name", "Tester"]);
    git(root, &["config", "user.email", "tester@example.invalid"]);
    fs::write(root.join("base.txt"), b"v1\n").unwrap();
    git(root, &["add", "base.txt"]);
    git(root, &["commit", "--quiet", "-m", "init"]);
    let repo = LocalRepository::discover(root).unwrap();
    repo.adopt(AdoptOptions::default()).unwrap();
    (dir, repo)
}

#[test]
fn tag_name_validation_rejects_invalid_and_hex_ambiguous_names() {
    for good in ["before-refactor", "session_1.0", "v0.5-alpha", "release"] {
        assert!(validate_tag_name(good).is_ok(), "{good} must be valid");
    }
    let hex_64 = "a".repeat(64);
    let long_129 = "x".repeat(129);
    for bad in [
        "",
        ".",
        "..",
        "-flag",
        "tmp_git2_bad",
        "bad/slash",
        "has space",
        "0123abcd",
        "deadbeef12",
        hex_64.as_str(),
        long_129.as_str(),
        "café",
    ] {
        assert!(validate_tag_name(bad).is_err(), "{bad:?} must be rejected");
    }
}

#[test]
fn checkpoint_tags_crud_gc_pinning_verify_and_sidecar_round_trip() {
    let (dir, repo) = init_repo();
    let root = dir.path();

    fs::write(root.join("session.txt"), b"saved bytes\n").unwrap();
    let tagged = repo
        .checkpoint_with_options(Some(b"start session"), Some("session-start"), false)
        .unwrap();

    // Duplicate tag without `--force` refuses cleanly without appending an operation.
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let head_before = store.head().unwrap();
    assert!(
        repo.checkpoint_with_options(Some(b"should fail"), Some("session-start"), false)
            .is_err()
    );
    assert_eq!(store.head().unwrap(), head_before);

    // Advance history past a keep_last=1 GC horizon; the tagged view must stay intact.
    fs::write(root.join("session.txt"), b"later commit\n").unwrap();
    stage::apply(&repo, root, false, &[OsString::from("session.txt")]).unwrap();
    git2_core::commit::apply(&repo, "later").unwrap();
    let later = repo
        .checkpoint_with_options(Some(b"later step"), Some("later-step"), false)
        .unwrap();
    assert_ne!(later.view_id, tagged.view_id);

    let report = gc::apply(
        &store,
        GcOptions {
            keep_last: Some(1),
            keep_days: None,
        },
    )
    .unwrap();
    assert_eq!(report.after.tags_count, 2);
    assert!(report.after.tags_bytes > 0);
    assert!(store.read_view(tagged.view_id).is_ok());

    let recovery = RecoveryRepository::open(root).unwrap();
    let audit = verify::verify(&recovery).unwrap();
    assert!(audit.is_ok(), "{:?}", audit.issues);
    assert_eq!(audit.tags_checked, 2);

    // Sidecar export/import preserves tags cleanly.
    let scratch = tempfile::tempdir().unwrap();
    let archive = scratch.path().join("with-tags.g2s");
    sidecar::export(&recovery, &archive).unwrap();
    fs::remove_dir_all(repo.git_dir().join("git2")).unwrap();
    sidecar::import(&repo, &archive).unwrap();

    let imported = RecoveryStore::open(repo.git_dir()).unwrap();
    assert_eq!(
        imported.read_tag("session-start").unwrap(),
        Some(tagged.view_id)
    );
    assert_eq!(
        imported.resolve_view_ref("session-start").unwrap(),
        tagged.view_id
    );

    // Restoring by tag name recovers original bytes, then deleting the tag works.
    restore::apply(&repo, imported.resolve_view_ref("session-start").unwrap()).unwrap();
    assert_eq!(
        fs::read(root.join("session.txt")).unwrap(),
        b"saved bytes\n"
    );
    assert_eq!(
        imported.delete_tag("session-start").unwrap(),
        tagged.view_id
    );
    assert_eq!(imported.read_tag("session-start").unwrap(), None);
}

#[test]
fn verify_detects_corrupt_or_dangling_checkpoint_tag() {
    let (dir, repo) = init_repo();
    let root = dir.path();
    let cp = repo
        .checkpoint_with_options(None, Some("good-tag"), false)
        .unwrap();

    let tags_dir = repo.git_dir().join("git2/tags");
    fs::write(tags_dir.join("good-tag"), b"not-a-valid-view-id\n").unwrap();
    let recovery = RecoveryRepository::open(root).unwrap();
    let audit = verify::verify(&recovery).unwrap();
    assert!(!audit.is_ok());
    assert!(audit.issues.iter().any(|i| i.scope == "tags"));

    let missing_id = git2_core::recovery::ContentId::for_bytes(b"missing-view").to_hex();
    fs::write(tags_dir.join("good-tag"), format!("{missing_id}\n")).unwrap();
    let dangling = verify::verify(&recovery).unwrap();
    assert!(!dangling.is_ok());
    assert!(
        dangling
            .issues
            .iter()
            .any(|i| i.scope == "tags" && i.message.contains("missing view")),
        "{:?}",
        dangling.issues
    );

    // Overwrite with --force restores validity.
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    store.write_tag("good-tag", cp.view_id, true).unwrap();
    assert!(
        verify::verify(&RecoveryRepository::open(root).unwrap())
            .unwrap()
            .is_ok()
    );
}

#[test]
fn structured_view_inspect_diff_stat_and_json_round_trip() {
    let (dir, repo) = init_repo();
    let root = dir.path();
    let raw_name = OsString::from_vec(b"bin_\xfe.dat".to_vec());
    fs::write(root.join(&raw_name), b"line1\nline2\n").unwrap();
    let v1 = repo
        .checkpoint_with_options(Some(b"v1"), Some("v1-tag"), false)
        .unwrap();

    fs::write(root.join(&raw_name), b"line1\nline2\nline3\n").unwrap();
    fs::write(root.join("base.txt"), b"v1\nv2\n").unwrap();
    stage::apply(&repo, root, false, &[OsString::from("base.txt")]).unwrap();
    let v2 = repo
        .checkpoint_with_options(Some(b"v2"), Some("v2-tag"), false)
        .unwrap();

    let recovery = RecoveryRepository::open(root).unwrap();
    let store = view_inspect::bound_store(&recovery);
    assert_eq!(
        view_inspect::resolve_view_id(&store, "v1-tag").unwrap(),
        v1.view_id
    );

    let meta = view_inspect::inspect_view_metadata(&store, v1.view_id).unwrap();
    assert_eq!(meta.tags, vec!["v1-tag".to_owned()]);
    let raw_report =
        view_inspect::inspect_view_path(&store, root, root, v1.view_id, raw_name.as_os_str())
            .unwrap();
    assert_eq!(raw_report.content, b"line1\nline2\n");

    let view_stat = view_inspect::diff_views_stat(
        &recovery,
        root,
        &ViewDiffOptions {
            base_view: v1.view_id,
            target_view: Some(v2.view_id),
            stat: true,
            paths: &[],
            render: ViewRenderOptions::default(),
        },
    )
    .unwrap();
    assert!(view_stat.index_change.is_some());
    assert_eq!(view_stat.diff_stat.files.len(), 2);

    // Git diff_stat matches changed worktree lines.
    fs::write(root.join("base.txt"), b"v1\nv2\nv3\n").unwrap();
    let git_stat = diff::diff_stat(
        &repo,
        root,
        &DiffOptions {
            staged: false,
            stat: true,
            commits: &[],
            paths: &[OsString::from("base.txt")],
            ..DiffOptions::default()
        },
    )
    .unwrap();
    assert_eq!(git_stat.total_added, 1);

    let encoded = JsonValue::obj([
        ("schema_version", JsonValue::Uint(u64::from(SCHEMA_VERSION))),
        ("path", JsonValue::bytes_field(b"bin_\xfe.dat")),
    ])
    .to_json_string();
    let parsed = json::parse(encoded.as_bytes()).unwrap();
    assert_eq!(
        parsed.get("path").unwrap().get("utf8"),
        Some(&JsonValue::Null)
    );
}
