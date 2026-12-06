use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use git2_core::gc;
use git2_core::repack::{MaintenanceOptions, RepackOptions, repack, run_maintenance};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::stage;
use git2_core::transaction::RecoveryRepository;
use git2_core::{commit, undo, verify};

fn git(path: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "repack test")
        .env("GIT_AUTHOR_EMAIL", "repack@example.invalid")
        .env("GIT_COMMITTER_NAME", "repack test")
        .env("GIT_COMMITTER_EMAIL", "repack@example.invalid")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn init_history_repo(object_format: &str, commit_count: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            &format!("--object-format={object_format}"),
        ],
    );
    git(dir.path(), &["config", "user.name", "Repack Tester"]);
    git(
        dir.path(),
        &["config", "user.email", "repack@example.invalid"],
    );

    let mut base = String::new();
    for line in 0..80 {
        let _ = writeln!(
            base,
            "line {line:03}: stable prefix content for delta compression"
        );
    }

    for i in 0..commit_count {
        let mut body = base.clone();
        let _ = writeln!(body, "revision {i:03} unique trailer");
        fs::write(dir.path().join("notes.txt"), body).unwrap();
        git(dir.path(), &["add", "notes.txt"]);
        git(
            dir.path(),
            &["commit", "--quiet", "-m", &format!("c{i:03}")],
        );
    }

    // Create a branch & pack-refs before testing repack so we can prove packed-refs stays untouched.
    git(dir.path(), &["branch", "side", "HEAD~5"]);
    git(dir.path(), &["pack-refs", "--all"]);
    dir
}

fn count_loose_objects(objects_dir: &Path) -> usize {
    let mut count = 0_usize;
    for entry in fs::read_dir(objects_dir).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            count += fs::read_dir(entry.path()).unwrap().count();
        }
    }
    count
}

#[test]
fn native_repack_produces_valid_packs_on_sha1_and_sha256_and_preserves_undo() {
    for format in ["sha1", "sha256"] {
        let dir = init_history_repo(format, 50);
        let root = dir.path();
        let packed_refs_path = root.join(".git/packed-refs");
        let packed_refs_before = fs::read(&packed_refs_path).unwrap();

        let repo = LocalRepository::discover(root).unwrap();
        repo.adopt(AdoptOptions::default()).unwrap();

        // Perform an adopt-tracked git2 mutation (add + commit) that we will undo AFTER repacking.
        fs::write(root.join("extra.txt"), b"undo target\n").unwrap();
        stage::apply(&repo, root, false, &[std::ffi::OsString::from("extra.txt")]).unwrap();
        commit::apply(&repo, "extra commit").unwrap();
        let head_before_undo = git(root, &["rev-parse", "HEAD"]);

        let objects_dir = root.join(".git/objects");
        assert!(count_loose_objects(&objects_dir) > 50);

        let report = repack(&repo, &RepackOptions::default()).unwrap();
        assert!(report.pack_id.is_some());
        assert!(report.objects_packed > 100);
        assert!(report.delta_objects > 0, "expected OFS_DELTA compression");
        assert!(report.loose_pruned > 50);
        assert_eq!(count_loose_objects(&objects_dir), 0);

        // packed-refs MUST remain byte-for-byte untouched!
        assert_eq!(fs::read(&packed_refs_path).unwrap(), packed_refs_before);

        // Verify with ordinary Git's `verify-pack -v` and `fsck --full --strict`.
        let pack_id = report.pack_id.unwrap().to_hex();
        let idx_rel = format!(".git/objects/pack/pack-{pack_id}.idx");
        let vp = git(root, &["verify-pack", "-v", &idx_rel]);
        assert!(vp.contains("chain length"), "verify-pack output:\n{vp}");
        git(root, &["fsck", "--full", "--strict"]);

        // Idempotent repeat repack does not fail or lose objects.
        let repeat = repack(&repo, &RepackOptions::default()).unwrap();
        assert_eq!(repeat.objects_packed, report.objects_packed);
        assert_eq!(repeat.loose_pruned, 0);

        // Crucially: `git2 undo` still succeeds immediately after repacking!
        undo::apply(&repo).unwrap();
        let head_after_undo = git(root, &["rev-parse", "HEAD"]);
        assert_ne!(head_after_undo, head_before_undo);
        assert!(fs::read(root.join("extra.txt")).is_ok());

        git(root, &["fsck", "--full", "--strict"]);
    }
}

#[test]
fn maintenance_packs_git_objects_and_sidecar_cas_and_verifies_cleanly() {
    let dir = init_history_repo("sha1", 10);
    let root = dir.path();

    let large = vec![b'M'; 256 * 1024];
    fs::write(root.join("large.bin"), &large).unwrap();
    let repo = LocalRepository::discover(root).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();

    let mut large2 = large;
    large2[1024] = b'N';
    fs::write(root.join("large.bin"), &large2).unwrap();
    stage::apply(&repo, root, false, &[std::ffi::OsString::from("large.bin")]).unwrap();
    commit::apply(&repo, "update large.bin").unwrap();

    let report = run_maintenance(&repo, &MaintenanceOptions::default()).unwrap();
    assert!(report.verified);
    assert!(report.sidecar_packed_records >= 2);
    let repack_report = report.repack.unwrap();
    assert!(repack_report.objects_packed > 0);
    assert_eq!(count_loose_objects(&root.join(".git/objects")), 0);

    let rec = RecoveryRepository::open(root).unwrap();
    let storage = gc::storage(rec.store()).unwrap();
    assert_eq!(storage.pack_count, 1);
    assert!(storage.recipe_count >= 2);
    assert!(verify::verify(&rec).unwrap().is_ok());
    git(root, &["fsck", "--full", "--strict"]);

    // Undo after maintenance undoes the commit cleanly, and restoring the packed adopted view
    // recovers the original `'M'` bytes from Format 5 packed CAS.
    let head_before = git(root, &["rev-parse", "HEAD"]);
    undo::apply(&repo).unwrap();
    assert_ne!(git(root, &["rev-parse", "HEAD"]), head_before);
    git2_core::restore::apply(&repo, adopted.view_id).unwrap();
    assert_eq!(fs::read(root.join("large.bin")).unwrap()[1024], b'M');
}
