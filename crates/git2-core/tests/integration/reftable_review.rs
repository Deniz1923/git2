//! Permanent regressions for the R3 reftable review.
//!
//! Each case covers a bug that the review proved with a failing test.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output};

use flate2::Compression;
use flate2::write::ZlibEncoder;
use git2_core::Error;
use git2_core::object::{GitOid, ObjectFormat};
use git2_core::recovery::{RefStorage, View};
use git2_core::reftable_support::{
    LogRecord, LogValue, RefStack, TableData, append_updates, decode_table, parse_reflog_line,
    read_stack, synthesize_log,
};
use git2_core::repository::{AdoptOptions, LocalRepository};
use git2_core::transaction::RecoveryRepository;

const AUTHOR_NAME: &str = "Reftable Test";
const AUTHOR_EMAIL: &str = "reftable@example.invalid";

fn command(directory: &Path, args: &[&OsStr]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .output()
        .unwrap()
}

fn git(directory: &Path, args: &[&str]) -> Vec<u8> {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let output = command(directory, &args);
    assert!(
        output.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_with_env(directory: &Path, args: &[&str], env: &[(&str, &str)]) -> Vec<u8> {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let output = Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn init_repo(format: ObjectFormat) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let object_format = match format {
        ObjectFormat::Sha1 => "sha1",
        ObjectFormat::Sha256 => "sha256",
    };
    git(
        directory.path(),
        &[
            "init",
            "--quiet",
            "-b",
            "main",
            "--ref-format=reftable",
            &format!("--object-format={object_format}"),
        ],
    );
    git(directory.path(), &["config", "user.name", AUTHOR_NAME]);
    git(directory.path(), &["config", "user.email", AUTHOR_EMAIL]);
    fs::write(directory.path().join("file.txt"), b"base\n").unwrap();
    git(directory.path(), &["add", "file.txt"]);
    git(directory.path(), &["commit", "--quiet", "-m", "initial"]);
    directory
}

fn common_dir(directory: &Path) -> std::path::PathBuf {
    directory.join(".git")
}

fn head_oid(directory: &Path) -> String {
    String::from_utf8(git(directory, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim_end()
        .to_owned()
}

fn log_update(oid: GitOid, message: &[u8]) -> LogValue {
    LogValue::Update {
        old_oid: oid,
        new_oid: oid,
        name: bstr::BString::from(AUTHOR_NAME),
        email: bstr::BString::from(AUTHOR_EMAIL),
        time: 1_700_000_000,
        tz_offset: 300,
        message: bstr::BString::from(message),
    }
}

/// A table with enough log blocks forces a multi-level log index. Git reads it, but
/// `read_stack`/`decode_table` walk past the last log block into the first index level and
/// reject the table as corrupt.
#[test]
fn multi_level_log_index_can_be_read_back() {
    let directory = init_repo(ObjectFormat::Sha1);
    let common = common_dir(directory.path());
    let oid = ObjectFormat::Sha1
        .parse_hex(head_oid(directory.path()).as_bytes())
        .unwrap();
    let mut logs = Vec::new();
    for _ in 0..100_000_u32 {
        logs.push(LogRecord {
            refname: bstr::BString::from("refs/heads/main"),
            update_index: 0,
            value: log_update(oid, b"message\n"),
        });
    }
    append_updates(&common, ObjectFormat::Sha1, &[], &logs).unwrap();

    // Real Git accepts the table we just wrote.
    git(directory.path(), &["refs", "verify"]);
    git(directory.path(), &["reflog", "show", "refs/heads/main"]);

    let names = fs::read_to_string(common.join("reftable/tables.list")).unwrap();
    let name = names.lines().last().unwrap();
    let bytes = fs::read(common.join("reftable").join(name)).unwrap();
    let decoded = decode_table(&bytes).expect("Git accepted this table; git2 must decode it");
    assert_eq!(decoded.logs.len(), logs.len());
}

/// Git encodes reflog timezones as the signed HHMM integer (for example `+0230` is stored as
/// `230`). `synthesize_log` treats the stored integer as minutes, so Git's own logs are
/// re-rendered as the wrong timezone.
#[test]
fn synthesized_reflog_timezone_matches_git() {
    let directory = init_repo(ObjectFormat::Sha1);
    git_with_env(
        directory.path(),
        &["commit", "--quiet", "--allow-empty", "-m", "offset"],
        &[
            ("GIT_AUTHOR_DATE", "@1700000000 +0230"),
            ("GIT_COMMITTER_DATE", "@1700000000 +0230"),
        ],
    );
    let stack = read_stack(&common_dir(directory.path())).unwrap();
    let log = synthesize_log(&stack, b"HEAD").unwrap();
    let text = String::from_utf8_lossy(&log);
    assert!(
        text.contains(" 1700000000 +0230\t"),
        "Git wrote +0230; git2 synthesized {text:?}"
    );
}

/// A reflog line written by git2 must be read back by Git with the same timezone it was given.
#[test]
fn timezone_written_to_reftable_matches_git() {
    let directory = init_repo(ObjectFormat::Sha1);
    let common = common_dir(directory.path());
    let oid = head_oid(directory.path());
    let value = parse_reflog_line(
        format!(
            "0000000000000000000000000000000000000000 {oid} {AUTHOR_NAME} <{AUTHOR_EMAIL}> 1700000000 +0300\tcommit: tz\n"
        )
        .as_bytes(),
    )
    .unwrap();
    append_updates(
        &common,
        ObjectFormat::Sha1,
        &[],
        &[LogRecord {
            refname: bstr::BString::from("refs/heads/main"),
            update_index: 0,
            value,
        }],
    )
    .unwrap();
    let shown = String::from_utf8(git(
        directory.path(),
        &["reflog", "show", "--date=raw", "refs/heads/main"],
    ))
    .unwrap();
    let first = shown.lines().next().unwrap();
    assert!(
        first.contains("+0300"),
        "Git displays the stored offset; git2 stored a value Git renders as {first:?}"
    );
}

/// Log records may exceed the writer's block size (log blocks are variable size). A long
/// commit subject must not make the append fail.
#[test]
fn long_reflog_message_is_appended() {
    let directory = init_repo(ObjectFormat::Sha1);
    let common = common_dir(directory.path());
    let oid = ObjectFormat::Sha1
        .parse_hex(head_oid(directory.path()).as_bytes())
        .unwrap();
    let message = vec![b'x'; 5_000];
    let result = append_updates(
        &common,
        ObjectFormat::Sha1,
        &[],
        &[LogRecord {
            refname: bstr::BString::from("refs/heads/main"),
            update_index: 0,
            value: log_update(oid, &message),
        }],
    );
    assert!(
        result.is_ok(),
        "Git accepts a multi-kilobyte reflog message: {result:?}"
    );
    let stack = read_stack(&common).unwrap();
    let log = synthesize_log(&stack, b"refs/heads/main").unwrap();
    assert!(log.len() >= message.len());
}

fn test_crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffff_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn test_put_varint(out: &mut Vec<u8>, mut value: u64) {
    let mut buffer = [0_u8; 10];
    let mut position = buffer.len() - 1;
    buffer[position] = (value & 0x7f) as u8;
    while {
        value >>= 7;
        value != 0
    } {
        value -= 1;
        position -= 1;
        buffer[position] = 0x80 | (value & 0x7f) as u8;
    }
    out.extend_from_slice(&buffer[position..]);
}

fn test_put_be24(out: &mut Vec<u8>, value: usize) {
    let bytes = u32::try_from(value).unwrap().to_be_bytes();
    out.extend_from_slice(&bytes[1..]);
}

/// A crafted log record claiming a `usize::MAX` message length must be refused as corrupt
/// instead of panicking on `position + length`.
#[test]
fn crafted_log_message_length_overflow_is_rejected() {
    let mut header = Vec::new();
    header.extend_from_slice(b"REFT");
    header.push(1);
    test_put_be24(&mut header, 0);
    header.extend_from_slice(&1_u64.to_be_bytes());
    header.extend_from_slice(&1_u64.to_be_bytes());

    let mut payload = Vec::new();
    let mut key = b"refs/heads/main".to_vec();
    key.push(0);
    key.extend_from_slice(&(!1_u64).to_be_bytes());
    test_put_varint(&mut payload, 0);
    test_put_varint(&mut payload, (u64::try_from(key.len()).unwrap() << 3) | 1);
    payload.extend_from_slice(&key);
    payload.extend_from_slice(&[0_u8; 20]);
    payload.extend_from_slice(&[0_u8; 20]);
    test_put_varint(&mut payload, 0);
    test_put_varint(&mut payload, 0);
    test_put_varint(&mut payload, 1);
    payload.extend_from_slice(&[0_u8; 2]);
    test_put_varint(&mut payload, u64::MAX);
    let restart = header.len() + 4;
    test_put_be24(&mut payload, restart);
    payload.extend_from_slice(&1_u16.to_be_bytes());

    let block_len = header.len() + 4 + payload.len();
    let mut file = header.clone();
    file.push(b'g');
    test_put_be24(&mut file, block_len);
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder.write_all(&payload).unwrap();
    file.extend_from_slice(&encoder.finish().unwrap());

    let mut footer = header;
    footer.extend_from_slice(&[0_u8; 40]);
    let crc = test_crc32(&footer);
    footer.extend_from_slice(&crc.to_be_bytes());
    file.extend_from_slice(&footer);

    let error = decode_table(&file).unwrap_err();
    assert!(
        matches!(error, Error::CorruptObject(ref message) if message.contains("overflow")),
        "expected a corrupt-object overflow error, got {error:?}"
    );
}

/// A symlinked `reftable/` directory must be refused on read just like on write.
#[test]
fn symlinked_reftable_directory_is_refused_on_read() {
    let directory = init_repo(ObjectFormat::Sha1);
    let common = common_dir(directory.path());
    let real = common.join("reftable-real");
    fs::rename(common.join("reftable"), &real).unwrap();
    std::os::unix::fs::symlink(&real, common.join("reftable")).unwrap();
    let error = read_stack(&common).unwrap_err();
    assert!(
        matches!(error, Error::UnsupportedRepository(ref message) if message.contains("real directory")),
        "expected the symlink to be refused, got {error:?}"
    );
}

/// `ref_storage_from_config` must follow `include.path` the way repository discovery does.
#[test]
fn included_config_selects_the_same_storage_as_discovery() {
    let directory = init_repo(ObjectFormat::Sha1);
    let path = directory.path();
    LocalRepository::discover(path)
        .unwrap()
        .adopt(AdoptOptions::default())
        .unwrap();
    git(path, &["config", "--unset", "extensions.refStorage"]);
    let included = path.join(".git/included.config");
    fs::write(&included, b"[extensions]\n\trefStorage = reftable\n").unwrap();
    git(
        path,
        &["config", "include.path", included.to_str().unwrap()],
    );

    let discovered = LocalRepository::discover(path).unwrap();
    assert_eq!(discovered.ref_storage(), RefStorage::Reftable);
    let recovery = RecoveryRepository::open(path).unwrap();
    assert_eq!(recovery.ref_storage(), discovered.ref_storage());
}

/// Format-4 views exist only for reftable; a v4 header declaring the files backend is
/// non-canonical and must be refused instead of reinterpreted as a files view.
#[test]
fn v4_view_with_files_storage_is_rejected() {
    let view = View {
        head: bstr::BString::from(b"ref: refs/heads/main\n".to_vec()),
        refs: Vec::new(),
        index: None,
        files: Vec::new(),
        retained_objects: Vec::new(),
        object_format: ObjectFormat::Sha1,
        ref_storage: RefStorage::Reftable,
        shallow_oids: Vec::new(),
        conflict_pseudo: Vec::new(),
    };
    let mut bytes = view.encode().unwrap();
    assert_eq!(&bytes[..11], b"git2-view\0\x04");
    bytes[12] = 0; // files-backed views are always encoded as v2/v3
    let error = View::decode(&bytes).unwrap_err();
    assert!(
        matches!(error, Error::CorruptRecovery(ref message) if message.contains("non-canonical")),
        "expected a non-canonical header refusal, got {error:?}"
    );
}

/// A zero-new-oid rename deletion is a reflog slot even though `log -g` does not print it.
#[test]
fn zero_new_oid_rename_deletion_is_synthesized_as_a_slot() {
    let format = ObjectFormat::Sha1;
    let oid = format
        .parse_hex(b"1111111111111111111111111111111111111111")
        .unwrap();
    let zero = format.zero();
    let message = bstr::BString::from("Branch: renamed refs/heads/old to refs/heads/new\n");
    let table = TableData {
        format,
        min_update_index: 1,
        max_update_index: 2,
        refs: Vec::new(),
        logs: vec![
            LogRecord {
                refname: bstr::BString::from("refs/heads/new"),
                update_index: 1,
                value: LogValue::Update {
                    old_oid: oid,
                    new_oid: zero,
                    name: bstr::BString::from(AUTHOR_NAME),
                    email: bstr::BString::from(AUTHOR_EMAIL),
                    time: 1_700_000_000,
                    tz_offset: 300,
                    message: message.clone(),
                },
            },
            LogRecord {
                refname: bstr::BString::from("refs/heads/new"),
                update_index: 2,
                value: LogValue::Update {
                    old_oid: zero,
                    new_oid: oid,
                    name: bstr::BString::from(AUTHOR_NAME),
                    email: bstr::BString::from(AUTHOR_EMAIL),
                    time: 1_700_000_000,
                    tz_offset: 300,
                    message,
                },
            },
        ],
    };
    let decoded =
        decode_table(&git2_core::reftable_support::encode_table(&table).unwrap()).unwrap();
    let mut logs: BTreeMap<bstr::BString, Vec<LogRecord>> = BTreeMap::new();
    for log in decoded.logs {
        logs.entry(log.refname.clone()).or_default().push(log);
    }
    let stack = RefStack {
        format: decoded.format,
        refs: BTreeMap::new(),
        logs,
        tables: Vec::new(),
    };
    let synthesized = synthesize_log(&stack, b"refs/heads/new").unwrap();
    let text = String::from_utf8_lossy(&synthesized);
    assert_eq!(text.lines().count(), 2, "{text:?}");
    let mut lines = text.lines();
    let deletion = lines.next().unwrap();
    let creation = lines.next().unwrap();
    assert!(deletion.contains("Branch: renamed"), "{text:?}");
    assert_eq!(
        deletion.split(' ').nth(1).unwrap(),
        zero.to_hex(),
        "{text:?}"
    );
    assert_ne!(
        creation.split(' ').nth(1).unwrap(),
        zero.to_hex(),
        "{text:?}"
    );
}
