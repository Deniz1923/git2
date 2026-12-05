use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use git2_core::object::{GitOid, ObjectFormat};
use git2_core::reftable_support::{
    CompactionFailpoint, LogRecord, LogValue, RefEntry, RefStack, RefUpdate, RefValue, TableData,
    append_updates, append_updates_checked, compact_stack, compact_stack_with_hook, decode_table,
    encode_table, next_update_index, read_stack,
};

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

fn git_bytes(directory: &Path, args: &[&OsStr]) -> Vec<u8> {
    let output = command(directory, args);
    assert!(
        output.status.success(),
        "git {:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git(directory: &Path, args: &[&str]) -> Vec<u8> {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    git_bytes(directory, &args)
}

fn git_stdin(directory: &Path, args: &[&str], input: &[u8]) {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", AUTHOR_NAME)
        .env("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL)
        .env("GIT_COMMITTER_NAME", AUTHOR_NAME)
        .env("GIT_COMMITTER_EMAIL", AUTHOR_EMAIL)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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

fn head_oid(directory: &Path) -> String {
    String::from_utf8(git(directory, &["rev-parse", "HEAD"]))
        .unwrap()
        .trim_end()
        .to_owned()
}

fn common_dir(directory: &Path) -> std::path::PathBuf {
    directory.join(".git")
}

fn create_bulk_refs(directory: &Path, prefix: &str, count: usize, oid: &str) {
    let mut input = Vec::new();
    for index in 1..=count {
        input
            .extend_from_slice(format!("create refs/heads/{prefix}/{index:04} {oid}\n").as_bytes());
    }
    git_stdin(directory, &["update-ref", "--stdin"], &input);
}

fn our_ref_lines(stack: &RefStack) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in &stack.refs {
        if !name.as_slice().starts_with(b"refs/") {
            continue;
        }
        let (oid, peeled, symref) = match value {
            RefValue::Oid { oid, peeled } => (
                oid.to_hex().into_bytes(),
                peeled.map_or_else(Vec::new, |peeled| peeled.to_hex().into_bytes()),
                Vec::new(),
            ),
            RefValue::Symref(target) => (
                resolve_target(stack, target)
                    .map_or_else(Vec::new, |oid| oid.to_hex().into_bytes()),
                Vec::new(),
                target.as_slice().to_vec(),
            ),
        };
        out.extend_from_slice(name.as_slice());
        out.push(0);
        out.extend_from_slice(&oid);
        out.push(0);
        out.extend_from_slice(&peeled);
        out.push(0);
        out.extend_from_slice(&symref);
        out.push(b'\n');
    }
    out
}

fn resolve_target(stack: &RefStack, target: &bstr::BString) -> Option<GitOid> {
    let mut current = target.clone();
    for _ in 0..64 {
        match stack.refs.get(&current)? {
            RefValue::Oid { oid, .. } => return Some(*oid),
            RefValue::Symref(next) => current = next.clone(),
        }
    }
    None
}

fn git_ref_lines(directory: &Path) -> Vec<u8> {
    git(
        directory,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(objectname)%00%(*objectname)%00%(symref)",
        ],
    )
}

#[derive(Debug)]
struct GitLogEntry {
    new_oid: String,
    message: Vec<u8>,
    name: Vec<u8>,
    email: Vec<u8>,
    time: u64,
    tz_offset: i16,
}

fn parse_git_reflog(bytes: &[u8]) -> Vec<GitLogEntry> {
    let mut entries = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&[u8]> = line.split(|byte| *byte == 0).collect();
        assert_eq!(fields.len(), 5, "expected five reflog fields");
        let selector = fields[4];
        let open = selector
            .windows(2)
            .position(|window| window == b"@{")
            .unwrap();
        let close = selector.iter().rposition(|byte| *byte == b'}').unwrap();
        let stamp = &selector[open + 2..close];
        let split = stamp.iter().position(|byte| *byte == b' ').unwrap();
        let time = String::from_utf8_lossy(&stamp[..split])
            .parse::<u64>()
            .unwrap();
        let tz = &stamp[split + 1..];
        let sign = if tz[0] == b'-' { -1_i32 } else { 1 };
        let digits = i32::from(tz[1] - b'0') * 1000
            + i32::from(tz[2] - b'0') * 100
            + i32::from(tz[3] - b'0') * 10
            + i32::from(tz[4] - b'0');
        let tz_offset = i16::try_from(sign * digits).unwrap();
        entries.push(GitLogEntry {
            new_oid: String::from_utf8_lossy(fields[0]).into_owned(),
            message: fields[1].to_vec(),
            name: fields[2].to_vec(),
            email: fields[3].to_vec(),
            time,
            tz_offset,
        });
    }
    entries
}

fn trim_newlines(mut value: &[u8]) -> &[u8] {
    while value.last() == Some(&b'\n') {
        value = &value[..value.len() - 1];
    }
    value
}

fn compare_reflogs(directory: &Path, stack: &RefStack) {
    for (refname, entries) in &stack.logs {
        if refname.as_slice() != b"HEAD" && !stack.refs.contains_key(refname) {
            continue;
        }
        compare_one_reflog(directory, stack, refname, entries);
    }
}

fn compare_one_reflog(
    directory: &Path,
    stack: &RefStack,
    refname: &bstr::BString,
    entries: &[LogRecord],
) {
    let output = git_bytes(
        directory,
        &[
            OsStr::new("reflog"),
            OsStr::new("show"),
            OsStr::new("--date=raw"),
            OsStr::new("--format=%H%x00%gs%x00%gn%x00%ge%x00%gD"),
            OsStr::new(target_os(refname)),
        ],
    );
    let git_entries = parse_git_reflog(&output);
    assert_eq!(
        entries.len(),
        git_entries.len(),
        "reflog length for {refname:?}"
    );
    for (index, (ours, theirs)) in entries.iter().zip(&git_entries).enumerate() {
        let (old_oid, new_oid, name, email, time, tz_offset, message) = match &ours.value {
            LogValue::Update {
                old_oid,
                new_oid,
                name,
                email,
                time,
                tz_offset,
                message,
            } => (
                old_oid.to_hex(),
                new_oid.to_hex(),
                name.as_slice(),
                email.as_slice(),
                *time,
                *tz_offset,
                message.as_slice(),
            ),
            LogValue::Deletion => panic!("merged reflog contains a deletion"),
        };
        let expected_old = if index + 1 < entries.len() {
            match &entries[index + 1].value {
                LogValue::Update { new_oid, .. } => new_oid.to_hex(),
                LogValue::Deletion => panic!("merged reflog contains a deletion"),
            }
        } else {
            stack.format.zero().to_hex()
        };
        assert_eq!(
            old_oid, expected_old,
            "old oid for {refname:?} entry {index}"
        );
        assert_eq!(new_oid, theirs.new_oid, "new oid for {refname:?}");
        assert_eq!(name, theirs.name.as_slice(), "name for {refname:?}");
        assert_eq!(email, theirs.email.as_slice(), "email for {refname:?}");
        assert_eq!(time, theirs.time, "time for {refname:?}");
        assert_eq!(tz_offset, theirs.tz_offset, "tz for {refname:?}");
        assert_eq!(
            trim_newlines(message),
            trim_newlines(&theirs.message),
            "message for {refname:?}"
        );
    }
}

fn target_os(value: &bstr::BString) -> &OsStr {
    OsStr::from_bytes(value.as_slice())
}

fn reader_case(format: ObjectFormat) {
    let directory = init_repo(format);
    let oid = head_oid(directory.path());

    create_bulk_refs(directory.path(), "bulk", 1200, &oid);
    create_bulk_refs(directory.path(), "med", 100, &oid);
    git(
        directory.path(),
        &["update-ref", "-d", "refs/heads/bulk/0001"],
    );
    git(
        directory.path(),
        &["update-ref", "-d", "refs/heads/med/0001"],
    );

    git(directory.path(), &["tag", "-a", "-m", "tag message", "v1"]);
    git(directory.path(), &["tag", "light"]);
    git(
        directory.path(),
        &["symbolic-ref", "refs/heads/link", "refs/heads/main"],
    );
    git(
        directory.path(),
        &[
            "update-ref",
            "-m",
            "tab\tüñïcode message",
            "refs/heads/logged",
            &oid,
        ],
    );
    let non_utf8 = OsStr::from_bytes(b"refs/heads/nonutf8-\xff");
    let update = command(
        directory.path(),
        &[OsStr::new("update-ref"), non_utf8, OsStr::new(&oid)],
    );
    assert!(update.status.success());

    let stack = read_stack(&common_dir(directory.path())).unwrap();
    assert_eq!(stack.format, format);
    assert!(
        stack.tables.len() >= 3,
        "expected a multi-table stack, got {}",
        stack.tables.len()
    );
    assert!(
        !stack
            .refs
            .contains_key(bstr::BStr::new(b"refs/heads/bulk/0001"))
    );
    assert!(
        !stack
            .refs
            .contains_key(bstr::BStr::new(b"refs/heads/med/0001"))
    );
    assert_eq!(our_ref_lines(&stack), git_ref_lines(directory.path()));
    compare_reflogs(directory.path(), &stack);

    let peel = String::from_utf8(git(directory.path(), &["rev-parse", "refs/tags/v1^{}"]))
        .unwrap()
        .trim_end()
        .to_owned();
    match stack.refs.get(bstr::BStr::new(b"refs/tags/v1")).unwrap() {
        RefValue::Oid { peeled, .. } => {
            assert_eq!(peeled.unwrap().to_hex(), peel);
        }
        RefValue::Symref(_) => panic!("annotated tag decoded as symref"),
    }

    git(directory.path(), &["pack-refs", "--all"]);
    let compacted = read_stack(&common_dir(directory.path())).unwrap();
    assert_eq!(our_ref_lines(&compacted), git_ref_lines(directory.path()));
    compare_reflogs(directory.path(), &compacted);
}

#[test]
fn sha1_reftable_stack_matches_git() {
    reader_case(ObjectFormat::Sha1);
}

#[test]
fn sha256_reftable_stack_matches_git() {
    reader_case(ObjectFormat::Sha256);
}

#[allow(clippy::too_many_lines)]
fn writer_case(format: ObjectFormat) {
    let directory = init_repo(format);
    let oid = head_oid(directory.path());
    let zero = format.zero();
    let commit_oid = format.parse_hex(oid.as_bytes()).unwrap();
    git(directory.path(), &["branch", "doomed"]);
    git(directory.path(), &["tag", "-a", "-m", "tag", "v1"]);
    let tag_hex = String::from_utf8(git(directory.path(), &["rev-parse", "refs/tags/v1"]))
        .unwrap()
        .trim_end()
        .to_owned();
    let peeled_hex = String::from_utf8(git(directory.path(), &["rev-parse", "refs/tags/v1^{}"]))
        .unwrap()
        .trim_end()
        .to_owned();
    let tag_oid = format.parse_hex(tag_hex.as_bytes()).unwrap();
    let peeled_oid = format.parse_hex(peeled_hex.as_bytes()).unwrap();

    let common = common_dir(directory.path());
    let before = read_stack(&common).unwrap();
    let next = next_update_index(&common).unwrap();
    assert_eq!(next, before.tables.last().unwrap().max_update_index + 1);

    let updates = vec![
        RefUpdate {
            name: bstr::BString::from("refs/heads/writer-oid"),
            value: Some(RefValue::Oid {
                oid: commit_oid,
                peeled: None,
            }),
        },
        RefUpdate {
            name: bstr::BString::from("refs/tags/writer-tag"),
            value: Some(RefValue::Oid {
                oid: tag_oid,
                peeled: Some(peeled_oid),
            }),
        },
        RefUpdate {
            name: bstr::BString::from("refs/heads/writer-sym"),
            value: Some(RefValue::Symref(bstr::BString::from("refs/heads/main"))),
        },
        RefUpdate {
            name: bstr::BString::from("refs/heads/doomed"),
            value: None,
        },
    ];
    let logs = vec![LogRecord {
        refname: bstr::BString::from("refs/heads/writer-oid"),
        update_index: 0,
        value: LogValue::Update {
            old_oid: zero,
            new_oid: commit_oid,
            name: bstr::BString::from("Writer Person"),
            email: bstr::BString::from("writer@example.invalid"),
            time: 1_700_000_000,
            tz_offset: -800,
            message: bstr::BString::from("writer üñïcode\tmessage\n"),
        },
    }];

    let appended = append_updates(&common, format, &updates, &logs).unwrap();
    assert_eq!(appended, next);
    let after = read_stack(&common).unwrap();
    assert_eq!(after.format, format);
    assert_eq!(
        after.refs.get(bstr::BStr::new(b"refs/heads/writer-oid")),
        Some(&RefValue::Oid {
            oid: commit_oid,
            peeled: None
        })
    );
    assert_eq!(
        after.refs.get(bstr::BStr::new(b"refs/tags/writer-tag")),
        Some(&RefValue::Oid {
            oid: tag_oid,
            peeled: Some(peeled_oid)
        })
    );
    assert_eq!(
        after.refs.get(bstr::BStr::new(b"refs/heads/writer-sym")),
        Some(&RefValue::Symref(bstr::BString::from("refs/heads/main")))
    );
    assert!(
        !after
            .refs
            .contains_key(bstr::BStr::new(b"refs/heads/doomed"))
    );
    assert_eq!(our_ref_lines(&after), git_ref_lines(directory.path()));
    compare_reflogs(directory.path(), &after);
    git(directory.path(), &["refs", "verify"]);
    git(directory.path(), &["fsck", "--full", "--strict"]);

    // Git appends after git2 and the reader still sees the combined stack.
    git(
        directory.path(),
        &["update-ref", "refs/heads/after-git", &oid],
    );
    let after_git = read_stack(&common).unwrap();
    assert!(
        after_git
            .refs
            .contains_key(bstr::BStr::new(b"refs/heads/after-git"))
    );
    assert_eq!(our_ref_lines(&after_git), git_ref_lines(directory.path()));
    assert!(next_update_index(&common).unwrap() > appended);

    // A second git2 append restores the deleted ref and removes the refs we added.
    let undo = vec![
        RefUpdate {
            name: bstr::BString::from("refs/heads/writer-oid"),
            value: None,
        },
        RefUpdate {
            name: bstr::BString::from("refs/tags/writer-tag"),
            value: None,
        },
        RefUpdate {
            name: bstr::BString::from("refs/heads/writer-sym"),
            value: None,
        },
        RefUpdate {
            name: bstr::BString::from("refs/heads/doomed"),
            value: Some(RefValue::Oid {
                oid: commit_oid,
                peeled: None,
            }),
        },
    ];
    append_updates(&common, format, &undo, &[]).unwrap();
    let restored = read_stack(&common).unwrap();
    assert!(
        !restored
            .refs
            .contains_key(bstr::BStr::new(b"refs/heads/writer-oid"))
    );
    assert_eq!(
        restored.refs.get(bstr::BStr::new(b"refs/heads/doomed")),
        Some(&RefValue::Oid {
            oid: commit_oid,
            peeled: None
        })
    );
    assert_eq!(our_ref_lines(&restored), git_ref_lines(directory.path()));
    git(directory.path(), &["refs", "verify"]);
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn sha1_git2_writer_round_trips_through_git() {
    writer_case(ObjectFormat::Sha1);
}

#[test]
fn sha256_git2_writer_round_trips_through_git() {
    writer_case(ObjectFormat::Sha256);
}

#[test]
fn append_refuses_a_foreign_lock_without_mutating_the_stack() {
    let directory = init_repo(ObjectFormat::Sha1);
    let common = common_dir(directory.path());
    let dir = common.join("reftable");
    let before_list = fs::read(dir.join("tables.list")).unwrap();
    let before_files = table_files(&dir);
    fs::write(dir.join("tables.list.lock"), b"foreign").unwrap();
    let error = append_updates(
        &common,
        ObjectFormat::Sha1,
        &[RefUpdate {
            name: bstr::BString::from("refs/heads/locked"),
            value: Some(RefValue::Oid {
                oid: ObjectFormat::Sha1.zero(),
                peeled: None,
            }),
        }],
        &[],
    )
    .unwrap_err();
    assert!(matches!(
        error,
        git2_core::Error::UnsupportedRepository(message)
            if message.contains("locked")
    ));
    assert_eq!(fs::read(dir.join("tables.list")).unwrap(), before_list);
    assert_eq!(table_files(&dir), before_files);
}

fn table_files(dir: &Path) -> Vec<OsString> {
    let mut files: Vec<OsString> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.as_bytes().ends_with(b".ref"))
        .collect();
    files.sort();
    files
}

#[test]
fn append_refuses_invalid_input_before_mutating_the_stack() {
    let directory = init_repo(ObjectFormat::Sha1);
    let common = common_dir(directory.path());
    let dir = common.join("reftable");
    let before_list = fs::read(dir.join("tables.list")).unwrap();
    let before_files = table_files(&dir);

    let zero = ObjectFormat::Sha1.zero();
    let duplicate = bstr::BString::from("refs/heads/dup");
    let duplicate_updates = [
        RefUpdate {
            name: duplicate.clone(),
            value: Some(RefValue::Oid {
                oid: zero,
                peeled: None,
            }),
        },
        RefUpdate {
            name: duplicate,
            value: None,
        },
    ];
    assert!(append_updates(&common, ObjectFormat::Sha1, &duplicate_updates, &[]).is_err());
    assert!(
        append_updates(
            &common,
            ObjectFormat::Sha256,
            &[RefUpdate {
                name: bstr::BString::from("refs/heads/format"),
                value: None,
            }],
            &[],
        )
        .is_err()
    );
    assert!(
        append_updates(
            &common,
            ObjectFormat::Sha1,
            &[RefUpdate {
                name: bstr::BString::new(Vec::new()),
                value: None,
            }],
            &[],
        )
        .is_err()
    );
    assert!(append_updates(&common, ObjectFormat::Sha1, &[], &[]).is_err());

    assert_eq!(fs::read(dir.join("tables.list")).unwrap(), before_list);
    assert_eq!(table_files(&dir), before_files);
    assert!(!dir.join("tables.list.lock").exists());
}

#[test]
fn unlisted_tables_are_ignored_like_git() {
    let directory = init_repo(ObjectFormat::Sha1);
    let common = common_dir(directory.path());
    let dir = common.join("reftable");
    let before = read_stack(&common).unwrap();
    let next = next_update_index(&common).unwrap();
    let orphan = encode_table(&TableData {
        format: ObjectFormat::Sha1,
        min_update_index: next,
        max_update_index: next,
        refs: vec![git2_core::reftable_support::RefEntry {
            name: bstr::BString::from("refs/heads/orphan"),
            value: Some(RefValue::Oid {
                oid: ObjectFormat::Sha1.zero(),
                peeled: None,
            }),
            update_index: next,
        }],
        logs: Vec::new(),
    })
    .unwrap();
    fs::write(
        dir.join("0x0000000000ff-0x0000000000ff-deadbeef.ref"),
        orphan,
    )
    .unwrap();
    let after = read_stack(&common).unwrap();
    assert_eq!(after, before);
    assert_eq!(next_update_index(&common).unwrap(), next);
    assert_eq!(our_ref_lines(&after), git_ref_lines(directory.path()));
}

#[allow(clippy::too_many_lines)]
fn multi_block_writer_case(format: ObjectFormat) {
    let directory = init_repo(format);
    let oid = head_oid(directory.path());
    let zero = format.zero();
    let commit_oid = format.parse_hex(oid.as_bytes()).unwrap();
    let common = common_dir(directory.path());
    let mut updates = Vec::new();
    let mut logs = Vec::new();
    for index in 0..1200 {
        let name = bstr::BString::from(format!("refs/heads/many/{index:04}"));
        updates.push(RefUpdate {
            name: name.clone(),
            value: Some(RefValue::Oid {
                oid: commit_oid,
                peeled: None,
            }),
        });
        logs.push(LogRecord {
            refname: name,
            update_index: 0,
            value: LogValue::Update {
                old_oid: zero,
                new_oid: commit_oid,
                name: bstr::BString::from("Writer Person"),
                email: bstr::BString::from("writer@example.invalid"),
                time: 1_700_000_000,
                tz_offset: 300,
                message: bstr::BString::from("many\n"),
            },
        });
    }
    append_updates(&common, format, &updates, &logs).unwrap();
    let stack = read_stack(&common).unwrap();
    assert_eq!(our_ref_lines(&stack), git_ref_lines(directory.path()));
    let names = fs::read_to_string(common.join("reftable/tables.list")).unwrap();
    let table = names.lines().last().unwrap();
    let size = fs::metadata(common.join("reftable").join(table))
        .unwrap()
        .len();
    assert!(size > 4096, "multi-block table is only {size} bytes");
    let refname = bstr::BString::from("refs/heads/many/0000");
    compare_one_reflog(
        directory.path(),
        &stack,
        &refname,
        stack.logs.get(&refname).unwrap(),
    );
    git(directory.path(), &["refs", "verify"]);
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn sha1_git2_writer_emits_multiple_blocks_and_indexes() {
    multi_block_writer_case(ObjectFormat::Sha1);
}

#[test]
fn sha256_git2_writer_emits_multiple_blocks_and_indexes() {
    multi_block_writer_case(ObjectFormat::Sha256);
}

fn log_only_writer_case(format: ObjectFormat) {
    let directory = init_repo(format);
    let oid = head_oid(directory.path());
    let commit_oid = format.parse_hex(oid.as_bytes()).unwrap();
    let common = common_dir(directory.path());
    let refname = bstr::BString::from("refs/heads/main");
    let logs = vec![LogRecord {
        refname: refname.clone(),
        update_index: 0,
        value: LogValue::Update {
            old_oid: commit_oid,
            new_oid: commit_oid,
            name: bstr::BString::from("Writer Person"),
            email: bstr::BString::from("writer@example.invalid"),
            time: 1_700_000_000,
            tz_offset: 300,
            message: bstr::BString::from("log-only\n"),
        },
    }];
    append_updates(&common, format, &[], &logs).unwrap();
    let stack = read_stack(&common).unwrap();
    assert_eq!(our_ref_lines(&stack), git_ref_lines(directory.path()));
    compare_one_reflog(
        directory.path(),
        &stack,
        &refname,
        stack.logs.get(&refname).unwrap(),
    );
    git(directory.path(), &["refs", "verify"]);
    git(directory.path(), &["fsck", "--full", "--strict"]);
}

#[test]
fn sha1_git2_writer_log_only_table_is_readable_by_git() {
    log_only_writer_case(ObjectFormat::Sha1);
}

#[test]
fn sha256_git2_writer_log_only_table_is_readable_by_git() {
    log_only_writer_case(ObjectFormat::Sha256);
}

#[test]
fn corrupt_reftables_are_refused() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        let directory = init_repo(format);
        let oid = head_oid(directory.path());
        create_bulk_refs(directory.path(), "bulk", 50, &oid);
        let common = common_dir(directory.path());
        let table_name = fs::read_to_string(common.join("reftable/tables.list"))
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_owned();
        let bytes = fs::read(common.join("reftable").join(&table_name)).unwrap();
        let table = decode_table(&bytes).unwrap();
        assert!(!table.refs.is_empty());

        assert!(decode_table(&bytes[..bytes.len() - 1]).is_err());
        assert!(decode_table(&bytes[..10]).is_err());

        let mut bad_crc = bytes.clone();
        let last = bad_crc.len() - 1;
        bad_crc[last] ^= 0x01;
        assert!(decode_table(&bad_crc).is_err());

        let header_size = if bytes[4] == 1 { 24 } else { 28 };
        let block_len = (usize::from(bytes[header_size + 1]) << 16)
            | (usize::from(bytes[header_size + 2]) << 8)
            | usize::from(bytes[header_size + 3]);
        let restart_count =
            (usize::from(bytes[block_len - 2]) << 8) | usize::from(bytes[block_len - 1]);
        assert!(restart_count > 0);
        let restart_off = block_len - 2 - 3 * restart_count;
        let mut bad_restart = bytes.clone();
        bad_restart[restart_off..restart_off + 3].copy_from_slice(&[0xff, 0xff, 0xff]);
        assert!(decode_table(&bad_restart).is_err());
    }
}

#[test]
fn decoded_tables_round_trip_through_the_encoder() {
    let directory = init_repo(ObjectFormat::Sha1);
    let oid = head_oid(directory.path());
    create_bulk_refs(directory.path(), "bulk", 1200, &oid);
    git(directory.path(), &["tag", "-a", "-m", "tag", "v1"]);
    git(
        directory.path(),
        &["symbolic-ref", "refs/heads/link", "refs/heads/main"],
    );
    let common = common_dir(directory.path());
    let name = fs::read_to_string(common.join("reftable/tables.list"))
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned();
    let bytes = fs::read(common.join("reftable").join(name)).unwrap();
    let decoded = decode_table(&bytes).unwrap();
    let encoded = encode_table(&decoded).unwrap();
    let reparsed = decode_table(&encoded).unwrap();
    assert_eq!(reparsed, decoded);
}

fn main_log(oid: GitOid, time: u64, message: &str) -> LogRecord {
    LogRecord {
        refname: bstr::BString::from("refs/heads/main"),
        update_index: 0,
        value: LogValue::Update {
            old_oid: oid,
            new_oid: oid,
            name: bstr::BString::from("Compaction Test"),
            email: bstr::BString::from("compaction@example.invalid"),
            time,
            tz_offset: 0,
            message: bstr::BString::from(format!("{message}\n")),
        },
    }
}

fn auto_compaction_case(format: ObjectFormat) {
    let directory = init_repo(format);
    let repo = directory.path();
    let oid_hex = head_oid(repo);
    let oid = format.parse_hex(oid_hex.as_bytes()).unwrap();
    let common = common_dir(repo);
    let baseline = read_stack(&common).unwrap();
    let baseline_refs = baseline.refs.clone();
    let baseline_main_logs = baseline
        .logs
        .get(bstr::BStr::new(b"refs/heads/main"))
        .map_or(0, Vec::len);

    // One large table makes the later single-record tables form a compactor suffix rather
    // than always merging back into the initial table.
    let mut updates = Vec::new();
    for index in 0..100 {
        updates.push(RefUpdate {
            name: bstr::BString::from(format!("refs/heads/compact/{index:03}")),
            value: Some(RefValue::Oid { oid, peeled: None }),
        });
    }
    append_updates_checked(
        &common,
        format,
        &[],
        &updates,
        &[main_log(oid, 1_700_000_000, "bulk create")],
    )
    .unwrap();

    // 300 further ref updates: one deletion (tombstone) and one no-op main update each.
    for index in 0..150 {
        append_updates_checked(
            &common,
            format,
            &[],
            &[RefUpdate {
                name: bstr::BString::from(format!("refs/heads/compact/{index:03}")),
                value: None,
            }],
            &[main_log(oid, 1_700_000_001 + index * 2, "delete compact")],
        )
        .unwrap();
        append_updates_checked(
            &common,
            format,
            &[],
            &[RefUpdate {
                name: bstr::BString::from("refs/heads/main"),
                value: Some(RefValue::Oid { oid, peeled: None }),
            }],
            &[main_log(oid, 1_700_000_002 + index * 2, "refresh main")],
        )
        .unwrap();
    }

    let stack = read_stack(&common).unwrap();
    assert!(
        stack.tables.len() <= 64,
        "auto-compaction left {} tables",
        stack.tables.len()
    );
    assert_eq!(stack.refs, baseline_refs);
    assert_eq!(
        stack
            .logs
            .get(bstr::BStr::new(b"refs/heads/main"))
            .map_or(0, Vec::len),
        baseline_main_logs + 301
    );
    assert_eq!(our_ref_lines(&stack), git_ref_lines(repo));
    compare_reflogs(repo, &stack);
    git(repo, &["refs", "verify"]);
    git(repo, &["fsck", "--full", "--strict"]);

    // Git appending after git2 compacted must still merge into the same stack.
    git(repo, &["update-ref", "refs/heads/git-after", &oid_hex]);
    let after_git = read_stack(&common).unwrap();
    assert!(
        after_git
            .refs
            .contains_key(bstr::BStr::new(b"refs/heads/git-after"))
    );
    assert_eq!(our_ref_lines(&after_git), git_ref_lines(repo));

    // And git2 appending (and compacting) after Git keeps reading the combined stack.
    append_updates(
        &common,
        format,
        &[RefUpdate {
            name: bstr::BString::from("refs/heads/git2-after"),
            value: Some(RefValue::Oid { oid, peeled: None }),
        }],
        &[],
    )
    .unwrap();
    let combined = read_stack(&common).unwrap();
    assert!(
        combined
            .refs
            .contains_key(bstr::BStr::new(b"refs/heads/git2-after"))
    );
    assert_eq!(our_ref_lines(&combined), git_ref_lines(repo));
    git(repo, &["refs", "verify"]);
    git(repo, &["fsck", "--full", "--strict"]);
}

#[test]
fn sha1_auto_compaction_bounds_stack_and_preserves_history() {
    auto_compaction_case(ObjectFormat::Sha1);
}

#[test]
fn sha256_auto_compaction_bounds_stack_and_preserves_history() {
    auto_compaction_case(ObjectFormat::Sha256);
}

fn write_manual_table(
    dir: &Path,
    name: &str,
    format: ObjectFormat,
    update_index: u64,
    refname: &str,
    oid: GitOid,
) {
    let bytes = encode_table(&TableData {
        format,
        min_update_index: update_index,
        max_update_index: update_index,
        refs: vec![RefEntry {
            name: bstr::BString::from(refname),
            value: Some(RefValue::Oid { oid, peeled: None }),
            update_index,
        }],
        logs: vec![LogRecord {
            refname: bstr::BString::from(refname),
            update_index,
            value: LogValue::Update {
                old_oid: format.zero(),
                new_oid: oid,
                name: bstr::BString::from("Compaction Test"),
                email: bstr::BString::from("compaction@example.invalid"),
                time: update_index,
                tz_offset: 0,
                message: bstr::BString::from(format!("manual {update_index}\n")),
            },
        }],
    })
    .unwrap();
    fs::write(dir.join(name), bytes).unwrap();
}

#[test]
fn compaction_keeps_a_log_deletion_while_an_older_table_holds_the_key() {
    let directory = init_repo(ObjectFormat::Sha1);
    let repo = directory.path();
    let oid_hex = head_oid(repo);
    let oid = ObjectFormat::Sha1.parse_hex(oid_hex.as_bytes()).unwrap();
    let common = common_dir(repo);
    let refname = "refs/heads/log-deleted";

    // A large table holds the log entry, so later single-record tables form a compactable
    // suffix that does not include this table.
    let mut updates = Vec::new();
    for index in 0..100 {
        updates.push(RefUpdate {
            name: bstr::BString::from(format!("refs/heads/bulk/{index:03}")),
            value: Some(RefValue::Oid { oid, peeled: None }),
        });
    }
    updates.push(RefUpdate {
        name: bstr::BString::from(refname),
        value: Some(RefValue::Oid { oid, peeled: None }),
    });
    append_updates(
        &common,
        ObjectFormat::Sha1,
        &updates,
        &[main_log(oid, 1_700_100_000, "log delete base")],
    )
    .unwrap();
    let key =
        read_stack(&common).unwrap().logs[bstr::BStr::new(b"refs/heads/main")][0].update_index;

    // Two small tables after the large one; the second carries the deletion for `key`.
    append_updates_checked(
        &common,
        ObjectFormat::Sha1,
        &[],
        &[RefUpdate {
            name: bstr::BString::from("refs/heads/other"),
            value: Some(RefValue::Oid { oid, peeled: None }),
        }],
        &[],
    )
    .unwrap();
    append_updates_checked(
        &common,
        ObjectFormat::Sha1,
        &[],
        &[RefUpdate {
            name: bstr::BString::from("refs/heads/other-two"),
            value: Some(RefValue::Oid { oid, peeled: None }),
        }],
        &[LogRecord {
            refname: bstr::BString::from("refs/heads/main"),
            update_index: key,
            value: LogValue::Deletion,
        }],
    )
    .unwrap();

    let stack = read_stack(&common).unwrap();
    assert!(
        !stack
            .logs
            .get(bstr::BStr::new(b"refs/heads/main"))
            .is_some_and(|entries| entries.iter().any(|entry| entry.update_index == key))
    );
    // The compacted suffix kept the deletion because the older large table still holds `key`.
    let list_bytes = fs::read_to_string(common.join("reftable/tables.list")).unwrap();
    let last_table = list_bytes.lines().last().unwrap();
    let table = decode_table(&fs::read(common.join("reftable").join(last_table)).unwrap()).unwrap();
    assert!(table.logs.iter().any(|log| {
        log.refname.as_slice() == b"refs/heads/main"
            && log.update_index == key
            && matches!(log.value, LogValue::Deletion)
    }));
    git(repo, &["refs", "verify"]);
    git(repo, &["fsck", "--full", "--strict"]);
}

#[test]
fn compaction_skips_a_foreign_lock_and_survives_a_publish_failpoint() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        compaction_failpoint_case(format);
    }
}

fn compaction_failpoint_case(format: ObjectFormat) {
    let directory = init_repo(format);
    let repo = directory.path();
    let oid = format.parse_hex(head_oid(repo).as_bytes()).unwrap();
    let common = common_dir(repo);
    let dir = common.join("reftable");
    let next = next_update_index(&common).unwrap();
    let names = ["fp-a", "fp-b", "fp-c"];
    let mut table_names = Vec::new();
    for (offset, name) in names.iter().enumerate() {
        let update_index = next + u64::try_from(offset).unwrap();
        let table_name = format!("0x{update_index:012x}-0x{update_index:012x}-{offset:08x}.ref");
        write_manual_table(
            &dir,
            &table_name,
            format,
            update_index,
            &format!("refs/heads/{name}"),
            oid,
        );
        table_names.push(table_name);
    }
    let mut list = fs::read(dir.join("tables.list")).unwrap();
    for table_name in &table_names {
        list.extend_from_slice(table_name.as_bytes());
        list.push(b'\n');
    }
    fs::write(dir.join("tables.list"), &list).unwrap();

    let before = read_stack(&common).unwrap();
    let before_list = fs::read(dir.join("tables.list")).unwrap();
    let before_files = table_files(&dir);

    // A foreign lock makes compaction skip without changing any durable state, and without
    // running the publication hook.
    fs::write(dir.join("tables.list.lock"), b"foreign\n").unwrap();
    assert!(
        !compact_stack_with_hook(&common, |_| panic!(
            "compaction must not start under a lock"
        ))
        .unwrap()
    );
    assert_eq!(fs::read(dir.join("tables.list")).unwrap(), before_list);
    assert_eq!(table_files(&dir), before_files);
    fs::remove_file(dir.join("tables.list.lock")).unwrap();

    // A failure after publishing the compacted table but before renaming tables.list leaves the
    // old list and a readable stack; the unlisted table is simply ignored.
    let error = compact_stack_with_hook(&common, |point| {
        assert_eq!(point, CompactionFailpoint::AfterTablePublish);
        Err(git2_core::Error::Io(std::io::Error::other(
            "injected compaction failpoint",
        )))
    })
    .unwrap_err();
    assert!(error.to_string().contains("injected compaction failpoint"));
    assert_eq!(fs::read(dir.join("tables.list")).unwrap(), before_list);
    assert_eq!(read_stack(&common).unwrap(), before);
    assert!(table_files(&dir).len() > before_files.len());
    assert_eq!(our_ref_lines(&before), git_ref_lines(repo));
    git(repo, &["refs", "verify"]);
    git(repo, &["fsck", "--full", "--strict"]);

    // Retrying after the simulated crash succeeds and preserves every logical value.
    assert!(compact_stack(&common).unwrap());
    let after = read_stack(&common).unwrap();
    assert_eq!(after.refs, before.refs);
    assert_eq!(after.logs, before.logs);
    assert!(after.tables.len() < before.tables.len());
    assert_eq!(our_ref_lines(&after), git_ref_lines(repo));
    compare_reflogs(repo, &after);
    git(repo, &["refs", "verify"]);
    git(repo, &["fsck", "--full", "--strict"]);
}
