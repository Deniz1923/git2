#![cfg(unix)]

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::Duration;

const BIG_FILE_MIB: usize = 512;
const PEAK_RSS_LIMIT_KIB: u64 = 128 * 1024;

/// A temporary directory under Cargo's target tmpdir (a real disk, not RAM).
struct BigDir(PathBuf);

impl BigDir {
    fn new(tag: &str) -> Self {
        let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("git2-streaming-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for BigDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(directory: &Path, arguments: &[&str]) -> Output {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "git2 test")
        .env("GIT_AUTHOR_EMAIL", "git2@example.invalid")
        .env("GIT_COMMITTER_NAME", "git2 test")
        .env("GIT_COMMITTER_EMAIL", "git2@example.invalid")
        .output()
        .expect("Git must be installed for CLI tests");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn git2_command(directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_git2"));
    command.args(arguments).current_dir(directory);
    command
}

fn git2(directory: &Path, arguments: &[&str]) -> Output {
    git2_command(directory, arguments)
        .output()
        .expect("run git2")
}

/// Peak resident set size (`VmHWM`, in KiB) sampled from `/proc` while a child runs.
fn peak_rss_kib(pid: u32) -> u64 {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return 0;
    };
    for line in status.lines() {
        if let Some(value) = line.strip_prefix("VmHWM:") {
            return value
                .split_whitespace()
                .next()
                .and_then(|number| number.parse().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn git2_with_peak_rss(directory: &Path, arguments: &[&str]) -> (Output, u64) {
    let mut child = git2_command(directory, arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn git2");
    let pid = child.id();
    let mut peak = 0;
    loop {
        peak = peak.max(peak_rss_kib(pid));
        match child.try_wait().expect("poll git2") {
            Some(_) => break,
            None => sleep(Duration::from_millis(5)),
        }
    }
    let output = child.wait_with_output().expect("collect git2 output");
    (output, peak)
}

/// Write deterministic, poorly compressible bytes in 1 MiB chunks.
fn write_big_file(path: &Path) {
    let mut file = File::create(path).unwrap();
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut chunk = vec![0_u8; 1024 * 1024];
    for _ in 0..BIG_FILE_MIB {
        for word in chunk.as_chunks_mut::<8>().0 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            word.copy_from_slice(&state.to_le_bytes());
        }
        file.write_all(&chunk).unwrap();
    }
    file.sync_all().unwrap();
}

fn view_id_from_adopt(output: &Output) -> String {
    assert!(
        output.status.success(),
        "git2 adopt failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout.clone()).unwrap();
    let id = stdout.split_whitespace().last().unwrap().to_owned();
    assert_eq!(id.len(), 64, "unexpected view id in {stdout:?}");
    id
}

#[test]
fn capturing_and_restoring_a_512_mib_file_stays_bounded() {
    let directory = BigDir::new("512mib");
    git(directory.0.as_path(), &["init", "--quiet", "-b", "main"]);
    let big = directory.0.as_path().join("big.bin");
    write_big_file(&big);
    let expected_hash =
        String::from_utf8(git(directory.0.as_path(), &["hash-object", "big.bin"]).stdout)
            .unwrap()
            .trim()
            .to_owned();

    let (adopt, adopt_peak) =
        git2_with_peak_rss(directory.0.as_path(), &["adopt", "--max-file-mib", "1024"]);
    let view = view_id_from_adopt(&adopt);
    assert!(
        adopt_peak < PEAK_RSS_LIMIT_KIB,
        "adopt peaked at {adopt_peak} KiB, above the {PEAK_RSS_LIMIT_KIB} KiB limit"
    );

    fs::remove_file(&big).unwrap();
    let (restore, restore_peak) =
        git2_with_peak_rss(directory.0.as_path(), &["restore", "--view", &view]);
    assert!(
        restore.status.success(),
        "git2 restore failed: {}",
        String::from_utf8_lossy(&restore.stderr)
    );
    assert!(
        restore_peak < PEAK_RSS_LIMIT_KIB,
        "restore peaked at {restore_peak} KiB, above the {PEAK_RSS_LIMIT_KIB} KiB limit"
    );
    let restored_hash =
        String::from_utf8(git(directory.0.as_path(), &["hash-object", "big.bin"]).stdout)
            .unwrap()
            .trim()
            .to_owned();
    assert_eq!(
        restored_hash, expected_hash,
        "restored bytes must hash-match"
    );
    assert_eq!(
        fs::metadata(&big).unwrap().len(),
        BIG_FILE_MIB as u64 * 1024 * 1024
    );

    let (undo, undo_peak) = git2_with_peak_rss(directory.0.as_path(), &["undo"]);
    assert!(
        undo.status.success(),
        "git2 undo failed: {}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert!(
        undo_peak < PEAK_RSS_LIMIT_KIB,
        "undo peaked at {undo_peak} KiB, above the {PEAK_RSS_LIMIT_KIB} KiB limit"
    );
    assert!(!big.exists(), "undo must restore the pre-restore absence");
    fs::remove_dir_all(directory.0.as_path()).ok();
}

#[test]
fn streaming_policy_flag_refuses_out_of_range_values() {
    let directory = tempfile::tempdir().unwrap();
    git(directory.path(), &["init", "--quiet"]);
    fs::write(directory.path().join("small.txt"), b"small\n").unwrap();
    let output = git2(directory.path(), &["adopt", "--max-file-mib", "1025"]);
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("1 GiB implementation cap"),
        "unexpected error: {error}"
    );
    assert!(!directory.path().join(".git/git2").exists());
}
