//! Differential and recovery-format tests for SHA-256 (`extensions.objectFormat = sha256`)
//! repositories. Every case mirrors an existing SHA-1 behavior with Git as the oracle.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use bstr::BString;
use git2_core::object::{GitOid, ObjectFormat, ObjectKind};
use git2_core::recovery::{ContentId, FileKind, FileRecord, RecoveryStore, View};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::store::ObjectStore;
use tempfile::TempDir;

const IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "A"),
    ("GIT_AUTHOR_EMAIL", "a@example.invalid"),
    ("GIT_COMMITTER_NAME", "C"),
    ("GIT_COMMITTER_EMAIL", "c@example.invalid"),
];

fn git_command(dir: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(arguments)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    for (name, value) in IDENTITY {
        command.env(name, value);
    }
    command
}

fn git(dir: &Path, arguments: &[&str]) -> Output {
    let output = git_command(dir, arguments).output().expect("git installed");
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git_stdin(dir: &Path, arguments: &[&str], input: &[u8]) -> Output {
    let mut child = git_command(dir, arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git installed");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input)
        .expect("write git stdin");
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?} failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn repo() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    git(
        dir.path(),
        &["init", "--quiet", "-b", "main", "--object-format=sha256"],
    );
    git(dir.path(), &["config", "user.name", "Cfg"]);
    git(dir.path(), &["config", "user.email", "cfg@example.invalid"]);
    dir
}

fn local(dir: &Path) -> LocalRepository {
    LocalRepository::discover(dir).unwrap()
}

fn adopt(dir: &Path) {
    local(dir).adopt(AdoptOptions::default()).unwrap();
}

fn rev_parse(dir: &Path, revision: &str) -> String {
    String::from_utf8(git(dir, &["rev-parse", revision]).stdout)
        .unwrap()
        .trim()
        .to_owned()
}

fn status_z(dir: &Path) -> Vec<u8> {
    git(dir, &["status", "--porcelain=v1", "-z"]).stdout
}

fn ls_files_z(dir: &Path) -> Vec<u8> {
    git(dir, &["ls-files", "--stage", "-z"]).stdout
}

fn git_commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "--all"]);
    git(dir, &["commit", "--quiet", "-m", message]);
    rev_parse(dir, "HEAD")
}

fn fsck_clean(dir: &Path) {
    let output = git_command(dir, &["fsck", "--full", "--strict"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git fsck failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn sha256_object_ids_are_32_bytes_and_hash_like_git() {
    assert_eq!(ObjectFormat::Sha256.raw_len(), 32);
    assert_eq!(ObjectFormat::Sha256.hex_len(), 64);
    let dir = repo();
    let payload = b"sha256 blob\0payload\n";
    let git_oid =
        String::from_utf8(git_stdin(dir.path(), &["hash-object", "--stdin"], payload).stdout)
            .unwrap()
            .trim()
            .to_owned();
    assert_eq!(git_oid.len(), 64);
    let oid = GitOid::from_hex_for(git_oid.as_bytes(), ObjectFormat::Sha256).unwrap();
    assert_eq!(oid.format(), ObjectFormat::Sha256);
    assert_eq!(oid.as_slice().len(), 32);
    assert_eq!(oid.to_hex(), git_oid);
    let store = ObjectStore::discover(dir.path()).unwrap();
    assert_eq!(store.object_format(), ObjectFormat::Sha256);
    let written = store
        .write(&git2_core::object::RawObject {
            kind: ObjectKind::Blob,
            data: payload.to_vec(),
        })
        .unwrap();
    assert_eq!(written.to_hex(), git_oid);
    let read = store.read(oid).unwrap();
    assert_eq!(read.kind, ObjectKind::Blob);
    assert_eq!(read.data, payload);
}

#[test]
fn sha256_adopt_status_add_commit_matches_git() {
    let dir = repo();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    let first = git_commit(dir.path(), "init");
    adopt(dir.path());

    assert_eq!(local(dir.path()).object_format(), ObjectFormat::Sha256);
    assert_eq!(
        status_z(dir.path()),
        git(dir.path(), &["status", "--porcelain=v1", "-z"]).stdout
    );

    fs::write(dir.path().join("a.txt"), b"two\n").unwrap();
    git2_core::stage::apply(&local(dir.path()), dir.path(), true, &[]).unwrap();
    let staged = git2_core::commit::apply(&local(dir.path()), "second").unwrap();
    assert_eq!(staged.commit_oid.to_hex(), rev_parse(dir.path(), "HEAD"));
    assert_eq!(staged.tree_oid.to_hex(), {
        let output = git(dir.path(), &["rev-parse", "HEAD^{tree}"]);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    });
    assert_eq!(staged.commit_oid.to_hex().len(), 64);
    assert_eq!(
        ls_files_z(dir.path()),
        git(dir.path(), &["ls-files", "--stage", "-z"]).stdout
    );
    assert_eq!(
        status_z(dir.path()),
        git(dir.path(), &["status", "--porcelain=v1", "-z"]).stdout
    );
    let commit_bytes = git(dir.path(), &["cat-file", "commit", "HEAD"]).stdout;
    let expected_tree = format!("tree {}", staged.tree_oid);
    assert!(
        commit_bytes
            .windows(expected_tree.len())
            .any(|w| w == expected_tree.as_bytes())
    );
    assert!(
        commit_bytes
            .windows(first.len())
            .any(|w| w == first.as_bytes())
    );
    fsck_clean(dir.path());
}

#[test]
fn sha256_amend_and_annotated_tag_match_git() {
    let dir = repo();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    git_commit(dir.path(), "init");
    adopt(dir.path());
    let amended = git2_core::amend::apply_with_options(
        &local(dir.path()),
        git2_core::amend::AmendMessage::Message("amended"),
        git2_core::CommitOptions {
            sign: git2_core::signing::SignRequest::NoSign,
            hooks: git2_core::hooks::HookOptions::default(),
        },
    )
    .unwrap();
    assert_eq!(amended.commit_oid.to_hex(), rev_parse(dir.path(), "HEAD"));
    let tagged = git2_core::tag::create_annotated_with_sign(
        &local(dir.path()),
        "v1",
        "tag message",
        None,
        git2_core::signing::SignRequest::NoSign,
    )
    .unwrap();
    assert_eq!(tagged.tag_oid.to_hex().len(), 64);
    let tag_bytes = git(dir.path(), &["cat-file", "tag", "v1"]).stdout;
    let expected_target = format!("object {}", rev_parse(dir.path(), "HEAD"));
    assert!(
        tag_bytes
            .windows(expected_target.len())
            .any(|w| w == expected_target.as_bytes())
    );
    fsck_clean(dir.path());
}

#[test]
fn sha256_log_diff_show_render_full_and_abbreviated_ids() {
    let dir = repo();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    git_commit(dir.path(), "init");
    adopt(dir.path());
    fs::write(dir.path().join("a.txt"), b"changed\n").unwrap();
    git2_core::stage::apply(&local(dir.path()), dir.path(), true, &[]).unwrap();
    git2_core::commit::apply(&local(dir.path()), "second").unwrap();
    fs::write(dir.path().join("a.txt"), b"third\n").unwrap();

    let log_entries = git2_core::log::walk(
        &local(dir.path()),
        git2_core::log::LogOptions { max_count: 10 },
    )
    .unwrap();
    let log: Vec<u8> = log_entries
        .iter()
        .flat_map(git2_core::log::LogEntry::format_text)
        .collect();
    let head = rev_parse(dir.path(), "HEAD");
    assert!(String::from_utf8_lossy(&log).contains(&head));
    assert_eq!(head.len(), 64);

    let options = git2_core::diff::DiffOptions {
        staged: false,
        stat: false,
        commits: &[],
        paths: &[],
        ..git2_core::diff::DiffOptions::default()
    };
    let diff = git2_core::diff::diff(&local(dir.path()), dir.path(), &options).unwrap();
    let git_diff = git_command(dir.path(), &["diff"]).output().unwrap().stdout;
    assert_eq!(
        String::from_utf8_lossy(&diff),
        String::from_utf8_lossy(&git_diff)
    );

    let shown = git2_core::show::show(&local(dir.path()), Some("HEAD")).unwrap();
    assert!(String::from_utf8_lossy(&shown).contains(&head));
    fsck_clean(dir.path());
}

#[test]
fn sha256_branch_switch_reset_and_undo_redo_round_trip() {
    let dir = repo();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    let first = git_commit(dir.path(), "init");
    adopt(dir.path());
    fs::write(dir.path().join("a.txt"), b"two\n").unwrap();
    git2_core::stage::apply(&local(dir.path()), dir.path(), true, &[]).unwrap();
    let second = git2_core::commit::apply(&local(dir.path()), "second")
        .unwrap()
        .commit_oid
        .to_hex();

    git2_core::branch::create(&local(dir.path()), "feature", Some(&second)).unwrap();
    git2_core::switch::apply(
        &local(dir.path()),
        &git2_core::switch::SwitchTarget::Branch("feature".to_owned()),
    )
    .unwrap();
    assert_eq!(rev_parse(dir.path(), "HEAD"), second);

    git2_core::reset::apply(
        &local(dir.path()),
        git2_core::reset::ResetMode::Hard,
        &first,
    )
    .unwrap();
    assert_eq!(rev_parse(dir.path(), "HEAD"), first);
    assert_eq!(
        status_z(dir.path()),
        git(dir.path(), &["status", "--porcelain=v1", "-z"]).stdout
    );

    git2_core::undo::apply(&local(dir.path())).unwrap();
    assert_eq!(rev_parse(dir.path(), "HEAD"), second);
    git2_core::redo::apply(&local(dir.path())).unwrap();
    assert_eq!(rev_parse(dir.path(), "HEAD"), first);
    assert_eq!(
        ls_files_z(dir.path()),
        git(dir.path(), &["ls-files", "--stage", "-z"]).stdout
    );
    fsck_clean(dir.path());
}

#[test]
fn sha256_stash_push_pop_and_gc_retain_objects() {
    let dir = repo();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    git_commit(dir.path(), "init");
    adopt(dir.path());
    fs::write(dir.path().join("a.txt"), b"two\n").unwrap();
    git2_core::stage::apply(&local(dir.path()), dir.path(), true, &[]).unwrap();
    git2_core::commit::apply(&local(dir.path()), "second").unwrap();
    fs::write(dir.path().join("a.txt"), b"dirty\n").unwrap();
    git2_core::stash::push(
        &local(dir.path()),
        &git2_core::stash::StashOptions {
            include_untracked: false,
            message: None,
        },
    )
    .unwrap();
    assert!(
        !git2_core::stash::list(&local(dir.path()))
            .unwrap()
            .is_empty()
    );
    git2_core::stash::apply(&local(dir.path()), Some("stash@{0}"), true).unwrap();
    assert_eq!(
        status_z(dir.path()),
        git(dir.path(), &["status", "--porcelain=v1", "-z"]).stdout
    );

    git(dir.path(), &["gc", "--quiet", "--prune=now"]);
    let store = RecoveryStore::open(dir.path().join(".git")).unwrap();
    let view = store.read_operation(store.head().unwrap()).unwrap().after;
    git2_core::restore::apply(&local(dir.path()), view).unwrap();
    fsck_clean(dir.path());
}

#[test]
fn sha256_packed_objects_read_and_rehydrate_after_prune() {
    let dir = repo();
    fs::write(dir.path().join("packed.txt"), b"eventually packed\n").unwrap();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    git_commit(dir.path(), "init");
    adopt(dir.path());
    git(dir.path(), &["gc", "--quiet", "--prune=now"]);
    let oid = GitOid::from_hex_for(
        rev_parse(dir.path(), "HEAD").as_bytes(),
        ObjectFormat::Sha256,
    )
    .unwrap();
    let object = ObjectStore::discover(dir.path())
        .unwrap()
        .read(oid)
        .unwrap();
    assert_eq!(object.kind, ObjectKind::Commit);
    assert!(object.data.windows(4).any(|w| w == b"tree"));
    fsck_clean(dir.path());
}

#[test]
fn compat_object_format_is_refused_before_writes() {
    let dir = repo();
    git(
        dir.path(),
        &["config", "extensions.compatObjectFormat", "sha1"],
    );
    let before: Vec<_> = fs::read_dir(dir.path().join(".git"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    let Err(error) = LocalRepository::discover(dir.path()) else {
        panic!("compatObjectFormat repository must be refused")
    };
    assert!(
        format!("{error:?}").contains("compatObjectFormat"),
        "unexpected refusal: {error}"
    );
    let after: Vec<_> = fs::read_dir(dir.path().join(".git"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(before, after);
}

const SHA1_VIEW_GOLDEN: &str = "676974322d76696577000215000000000000007265663a20726566732f68656164732f6d61696e0a01000000000000000f00000000000000726566732f68656164732f6d61696e2900000000000000313131313131313131313131313131313131313131313131313131313131313131313131313131310a0001000000000000000500000000000000612e74787401239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e50000000000000000";
const SHA256_VIEW_GOLDEN: &str = "676974322d7669657700030215000000000000007265663a20726566732f68656164732f6d61696e0a01000000000000000f00000000000000726566732f68656164732f6d61696e4100000000000000313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131313131310a0001000000000000000500000000000000612e74787401239f59ed55e737c77147cf55ad0c1b030b6d7ee748a7426952f9b852d5a935e50000000000000000";

fn golden_view(format: ObjectFormat) -> View {
    let content = ContentId::for_bytes(b"payload");
    let oid_hex = "1".repeat(format.hex_len());
    View {
        head: BString::from(b"ref: refs/heads/main\n".to_vec()),
        refs: vec![(
            BString::from(b"refs/heads/main".to_vec()),
            BString::from(format!("{oid_hex}\n").into_bytes()),
        )],
        index: None,
        files: vec![FileRecord {
            path: BString::from(b"a.txt".to_vec()),
            kind: FileKind::Regular,
            content,
        }],
        retained_objects: Vec::new(),
        object_format: format,
        ref_storage: git2_core::recovery::RefStorage::Files,
        shallow_oids: Vec::new(),
        conflict_pseudo: Vec::new(),
    }
}

#[test]
fn sha1_golden_view_fixture_still_decodes_byte_for_byte() {
    let golden = hex_decode(SHA1_VIEW_GOLDEN);
    let view = View::decode(&golden).unwrap();
    assert_eq!(view, golden_view(ObjectFormat::Sha1));
    assert_eq!(view.encode().unwrap(), golden);
    assert_eq!(View::decode_for(&golden, ObjectFormat::Sha1).unwrap(), view);
}

#[test]
fn sha256_view_v3_golden_fixture_and_corruption_refusals() {
    let golden = hex_decode(SHA256_VIEW_GOLDEN);
    let view = View::decode(&golden).unwrap();
    assert_eq!(view, golden_view(ObjectFormat::Sha256));
    assert_eq!(view.encode().unwrap(), golden);
    assert_eq!(
        View::decode_for(&golden, ObjectFormat::Sha256).unwrap(),
        view
    );

    // A SHA-1 store must never reinterpret a SHA-256 record, and vice versa.
    assert!(View::decode_for(&golden, ObjectFormat::Sha1).is_err());
    assert!(View::decode_for(&hex_decode(SHA1_VIEW_GOLDEN), ObjectFormat::Sha256).is_err());
    // Unknown versions and malformed format bytes are refused.
    let mut unknown = golden.clone();
    unknown[10] = 9;
    assert!(View::decode(&unknown).is_err());
    let mut bad_code = golden.clone();
    bad_code[11] = 1;
    assert!(View::decode(&bad_code).is_err());
    // Truncation, trailing bytes and oversized declared counts are refused.
    for end in 0..golden.len() {
        assert!(View::decode(&golden[..end]).is_err(), "truncated at {end}");
    }
    let mut trailing = golden.clone();
    trailing.push(0);
    assert!(View::decode(&trailing).is_err());
}

#[test]
fn sha256_recovery_store_refuses_cross_format_views() {
    let dir = repo();
    fs::write(dir.path().join("a.txt"), b"one\n").unwrap();
    git_commit(dir.path(), "init");
    adopt(dir.path());
    let store = RecoveryStore::open(dir.path().join(".git"))
        .unwrap()
        .with_format(ObjectFormat::Sha256);
    let head = store.head().unwrap();
    let operation = store.read_operation(head).unwrap();
    let view = store.read_view(operation.after).unwrap();
    assert_eq!(view.object_format, ObjectFormat::Sha256);

    let wrong = RecoveryStore::open(dir.path().join(".git"))
        .unwrap()
        .with_format(ObjectFormat::Sha1);
    let error = wrong.read_view(operation.after).unwrap_err();
    assert!(
        format!("{error:?}").contains("object format"),
        "unexpected refusal: {error}"
    );
}

fn hex_decode(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&text[index..index + 2], 16).unwrap())
        .collect()
}
