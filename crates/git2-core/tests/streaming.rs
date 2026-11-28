#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git2_core::recovery::{CapturePolicy, ContentId, RecoveryStore};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::{self, Failpoint, RecoveryRepository};
use git2_core::{restore, undo};

fn git_cmd(path: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(path)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .unwrap()
}

fn git(path: &Path, args: &[&str]) -> String {
    let output = git_cmd(path, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn init_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha1"],
    );
    dir
}

fn initialize(git_dir: &Path) -> RecoveryStore {
    RecoveryStore::initialize(git_dir, CapturePolicy::default()).unwrap()
}

fn record_path(store: &RecoveryStore, namespace: &str, id: ContentId) -> PathBuf {
    let hex = id.to_hex();
    store.root().join(namespace).join(&hex[..2]).join(&hex[2..])
}

/// Deterministic pseudo-random bytes that do not compress away to nothing.
fn pseudo_random(len: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

fn temp_debris(directory: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().as_bytes().starts_with(b"tmp_git2_") {
            out.push(entry.path());
        }
    }
    out
}

#[test]
fn streamed_write_read_round_trips_and_dedups() {
    let git_dir = tempfile::tempdir().unwrap();
    let store = initialize(git_dir.path());
    let mut payload = pseudo_random(3 * 64 * 1024 + 17);
    payload[..1024].fill(0); // keep some compressible content
    let limit = payload.len();

    let id = store
        .put_content_from_reader(payload.as_slice(), limit)
        .unwrap();
    assert_eq!(id, ContentId::for_bytes(&payload));

    let mut restored = Vec::new();
    let written = store
        .read_content_to_writer(id, &mut restored, limit)
        .unwrap();
    assert_eq!(usize::try_from(written).unwrap(), payload.len());
    assert_eq!(restored, payload);

    // A second streaming write of the same bytes must dedup, exercising the
    // streaming-compare path against the already published record.
    assert_eq!(
        store
            .put_content_from_reader(payload.as_slice(), limit)
            .unwrap(),
        id
    );
    let mut records = 0;
    for fanout in fs::read_dir(store.root().join("cas")).unwrap() {
        records += fs::read_dir(fanout.unwrap().path()).unwrap().count();
    }
    assert_eq!(records, 1);
    assert!(temp_debris(&store.root().join("cas")).is_empty());
}

#[test]
fn streamed_write_dedups_against_differently_compressed_existing_record() {
    let git_dir = tempfile::tempdir().unwrap();
    let store = initialize(git_dir.path());
    let payload = pseudo_random(1024 * 1024 + 37);
    // The in-memory API uses zlib's default level; the streamed API uses a fast
    // level. Both are valid RFC 1950 records for the same content id.
    let existing = store.put_content(&payload).unwrap();
    let streamed = store
        .put_content_from_reader(payload.as_slice(), payload.len())
        .unwrap();
    assert_eq!(streamed, existing);
    let mut restored = Vec::new();
    store
        .read_content_to_writer(existing, &mut restored, payload.len())
        .unwrap();
    assert_eq!(restored, payload);
}

#[test]
fn streamed_limit_exceeded_cleans_the_temporary_file() {
    let git_dir = tempfile::tempdir().unwrap();
    let store = initialize(git_dir.path());
    let result = store.put_content_from_reader(io::repeat(b'x'), 1024);
    assert!(result.is_err(), "an unbounded reader must be refused");
    assert!(temp_debris(&store.root().join("cas")).is_empty());
}

/// A reader that produces `limit` bytes and then "grows" with more data.
struct GrowingReader {
    original: usize,
    extra: usize,
}

impl Read for GrowingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.original > 0 {
            let count = buf.len().min(self.original);
            buf[..count].fill(b'a');
            self.original -= count;
            return Ok(count);
        }
        if self.extra > 0 {
            let count = buf.len().min(self.extra);
            buf[..count].fill(b'b');
            self.extra -= count;
            return Ok(count);
        }
        Ok(0)
    }
}

#[test]
fn file_growing_during_streaming_is_refused() {
    let git_dir = tempfile::tempdir().unwrap();
    let store = initialize(git_dir.path());
    let result = store.put_content_from_reader(
        GrowingReader {
            original: 4096,
            extra: 4096,
        },
        4096,
    );
    assert!(
        result.is_err(),
        "a file growing past the limit must be refused"
    );
    assert!(temp_debris(&store.root().join("cas")).is_empty());
}

#[test]
fn truncated_and_trailing_streams_are_refused() {
    let git_dir = tempfile::tempdir().unwrap();
    let store = initialize(git_dir.path());
    let payload = b"compressed streaming payload";
    let id = store
        .put_content_from_reader(payload.as_slice(), payload.len())
        .unwrap();
    let path = record_path(&store, "cas", id);
    let compressed = fs::read(&path).unwrap();

    for end in 0..compressed.len() {
        fs::write(&path, &compressed[..end]).unwrap();
        let mut out = Vec::new();
        assert!(
            store
                .read_content_to_writer(id, &mut out, payload.len())
                .is_err(),
            "truncation at {end} must fail"
        );
    }
    let mut trailing = compressed.clone();
    trailing.push(0x2a);
    fs::write(&path, &trailing).unwrap();
    assert!(
        store
            .read_content_to_writer(id, &mut Vec::new(), payload.len())
            .is_err()
    );
    fs::write(&path, &compressed).unwrap();

    let mut out = Vec::new();
    store
        .read_content_to_writer(id, &mut out, payload.len())
        .unwrap();
    assert_eq!(out, payload);
}

fn captured_content_id(store: &RecoveryStore, view: ContentId, path: &[u8]) -> ContentId {
    store
        .read_view(view)
        .unwrap()
        .files
        .into_iter()
        .find(|file| file.path.as_slice() == path)
        .unwrap()
        .content
}

#[test]
fn corrupt_cas_mid_restore_never_publishes_a_worktree_file() {
    let dir = init_repo();
    let payload = pseudo_random(2 * 1024 * 1024 + 13);
    fs::write(dir.path().join("payload.bin"), &payload).unwrap();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let content = captured_content_id(&store, adopted.view_id, b"payload.bin");
    let cas_path = record_path(&store, "cas", content);
    let compressed = fs::read(&cas_path).unwrap();

    fs::remove_file(dir.path().join("payload.bin")).unwrap();
    let result = restore::apply_with_hook(&repo, adopted.view_id, |failpoint| {
        if matches!(failpoint, Failpoint::BeforeAction(_)) {
            // Corrupt the CAS after plan validation but before the worktree write.
            fs::write(&cas_path, &compressed[..compressed.len() / 2]).unwrap();
        }
        Ok(())
    });
    assert!(
        result.is_err(),
        "a corrupt CAS stream must refuse the restore"
    );
    assert!(!dir.path().join("payload.bin").exists());
    assert!(
        temp_debris(dir.path()).is_empty(),
        "no staged file may remain"
    );

    let recovery = RecoveryRepository::open(repo.git_dir()).unwrap();
    let outcome = transaction::rollback(&recovery).unwrap();
    assert!(matches!(
        outcome,
        transaction::RecoveryOutcome::RolledBack { .. }
    ));
    assert!(!dir.path().join("payload.bin").exists());
    assert!(temp_debris(dir.path()).is_empty());
}

#[test]
fn restore_and_undo_round_trip_streamed_bytes() {
    let dir = init_repo();
    let first = pseudo_random(1024 * 1024 + 7);
    let second = pseudo_random(1024 * 1024 + 9);
    fs::write(dir.path().join("data.bin"), &first).unwrap();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();

    fs::write(dir.path().join("data.bin"), &second).unwrap();
    let checkpoint = repo.checkpoint().unwrap();
    assert_ne!(checkpoint.view_id, adopted.view_id);

    restore::apply(&repo, adopted.view_id).unwrap();
    assert_eq!(fs::read(dir.path().join("data.bin")).unwrap(), first);

    undo::apply(&repo).unwrap();
    assert_eq!(fs::read(dir.path().join("data.bin")).unwrap(), second);

    undo::apply(&repo).unwrap();
    assert_eq!(fs::read(dir.path().join("data.bin")).unwrap(), first);
    let fsck = git_cmd(dir.path(), &["fsck", "--full", "--strict"]);
    assert!(
        fsck.status.success(),
        "git fsck: {}",
        String::from_utf8_lossy(&fsck.stderr)
    );
}

#[test]
fn streamed_rehydration_restores_a_pruned_blob() {
    let dir = init_repo();
    let blob = pseudo_random(4 * 1024 * 1024 + 11);
    fs::write(dir.path().join("big.bin"), &blob).unwrap();
    git(dir.path(), &["add", "big.bin"]);
    git(dir.path(), &["commit", "-q", "-m", "add big blob"]);
    let oid = git(dir.path(), &["rev-parse", "HEAD:big.bin"])
        .trim()
        .to_owned();
    let repo = LocalRepository::discover(dir.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();

    // Move live history away from the captured blob before removing it, so the
    // import performed by restore does not need the missing object.
    git(dir.path(), &["checkout", "--orphan", "wipe"]);
    git(dir.path(), &["rm", "-rfq", "."]);
    fs::write(dir.path().join("clean.txt"), b"clean\n").unwrap();
    git(dir.path(), &["add", "clean.txt"]);
    git(dir.path(), &["commit", "-q", "-m", "wipe"]);
    git(dir.path(), &["branch", "-D", "main"]);
    git(dir.path(), &["reflog", "expire", "--expire=now", "--all"]);
    let object_path = dir
        .path()
        .join(".git")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    fs::remove_file(&object_path).unwrap();
    assert!(!object_path.exists());

    restore::apply(&repo, adopted.view_id).unwrap();
    let output = git_cmd(dir.path(), &["cat-file", "blob", &oid]);
    assert!(output.status.success());
    assert_eq!(output.stdout, blob);
    assert!(object_path.exists());
    let fsck = git_cmd(dir.path(), &["fsck", "--full", "--strict"]);
    assert!(
        fsck.status.success(),
        "git fsck: {}",
        String::from_utf8_lossy(&fsck.stderr)
    );
}

#[test]
fn streamed_capture_restores_byte_safe_entries() {
    let dir = init_repo();
    let weird = OsStr::from_bytes(b"dir/bad\nname_\xff.txt");
    let leading = OsStr::from_bytes(b"-leading");
    let spaced = OsStr::from_bytes(b"space tab\t.txt");
    let exec = OsStr::from_bytes(b"run.sh");
    let link = OsStr::from_bytes(b"link");
    fs::create_dir(dir.path().join("dir")).unwrap();
    fs::write(dir.path().join(weird), pseudo_random(2 * 1024 * 1024 + 3)).unwrap();
    let leading_bytes = pseudo_random(4096 + 1);
    fs::write(dir.path().join(leading), &leading_bytes).unwrap();
    let spaced_bytes = b"tabs\tand spaces\n".to_vec();
    fs::write(dir.path().join(spaced), &spaced_bytes).unwrap();
    fs::write(dir.path().join(exec), b"#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(dir.path().join(exec), fs::Permissions::from_mode(0o755)).unwrap();
    symlink(
        OsStr::from_bytes(b"dir/bad\nname_\xff.txt"),
        dir.path().join(link),
    )
    .unwrap();

    let repo = LocalRepository::discover(dir.path()).unwrap();
    let adopted = repo.adopt(AdoptOptions::default()).unwrap();
    let store = RecoveryStore::open(repo.git_dir()).unwrap();
    let view = store.read_view(adopted.view_id).unwrap();
    assert_eq!(view.files.len(), 5);
    assert!(
        view.files
            .iter()
            .any(|file| file.path.as_slice() == b"run.sh")
    );

    for name in [weird, leading, spaced, exec, link] {
        fs::remove_file(dir.path().join(name)).unwrap();
    }
    restore::apply(&repo, adopted.view_id).unwrap();

    assert_eq!(
        fs::read(dir.path().join(weird)).unwrap().len(),
        2 * 1024 * 1024 + 3
    );
    assert_eq!(fs::read(dir.path().join(leading)).unwrap(), leading_bytes);
    assert_eq!(fs::read(dir.path().join(spaced)).unwrap(), spaced_bytes);
    assert_eq!(
        fs::symlink_metadata(dir.path().join(exec))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0o111
    );
    assert_eq!(
        fs::read_link(dir.path().join(link))
            .unwrap()
            .as_os_str()
            .as_bytes(),
        b"dir/bad\nname_\xff.txt"
    );
}
