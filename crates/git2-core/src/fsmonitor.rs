//! `fsmonitor` backend discovery and fail-closed incremental change queries.
//!
//! Queries filesystem monitors in strict priority order:
//! 1. Native `git2 watch` daemon socket (`<git_dir>/git2/watch.sock`, verified via `SO_PEERCRED`)
//! 2. Git `fsmonitor--daemon` IPC socket (`<git_dir>/fsmonitor--daemon/ipc` or `<common_dir>/fsmonitor--daemon/ipc`, verified via `SO_PEERCRED`)
//! 3. Trusted `core.fsmonitor` v2 hook (user/system/CLI config only; repo-local `.git/config` and worktree overrides are ignored for security)
//!
//! Any missing monitor, permission mismatch, timeout, overflow, `"/"` trivial response, or malformed payload
//! fails closed to [`FsMonitorDelta::FullScan`] so repository correctness never depends on a monitor.

use std::cell::Cell;
use std::ffi::OsStr;
use std::io::{self, Write as _};
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use bstr::{BStr, BString, ByteSlice as _};

use crate::repository::LocalRepository;

const WATCH_SOCKET_TIMEOUT: Duration = Duration::from_millis(500);
const HOOK_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_FSMONITOR_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOKEN_BYTES: usize = 4096;

/// Source tag stored in `statcache` v2 for the native `git2 watch` socket backend.
pub const SOURCE_GIT2_WATCH: &str = "git2-watch";
/// Source tag stored in `statcache` v2 for Git's builtin `fsmonitor--daemon` IPC backend.
pub const SOURCE_GIT_DAEMON: &str = "git-fsmonitor-daemon";
/// Source tag stored in `statcache` v2 for a trusted `core.fsmonitor` v2 hook.
pub const SOURCE_CORE_HOOK: &str = "core-fsmonitor-hook";

thread_local! {
    static ACCELERATED_CAPTURE_COUNT: Cell<usize> = const { Cell::new(0) };
}

/// Return the number of worktree regular files read/hashed from disk on the current thread
/// since [`reset_capture_read_count`].
#[must_use]
pub fn capture_read_count() -> u64 {
    crate::paths::capture_read_count()
}

/// Reset the current thread's worktree capture file-read counter.
pub fn reset_capture_read_count() {
    crate::paths::reset_capture_read_count();
}

/// Return how many times `try_capture_accelerated` succeeded on the current thread since
/// [`reset_accelerated_capture_count`].
#[must_use]
pub fn accelerated_capture_count() -> usize {
    ACCELERATED_CAPTURE_COUNT.with(Cell::get)
}

/// Reset the current thread's accelerated-capture counter.
pub fn reset_accelerated_capture_count() {
    ACCELERATED_CAPTURE_COUNT.with(|count| count.set(0));
}

pub(crate) fn record_accelerated_capture() {
    ACCELERATED_CAPTURE_COUNT.with(|count| count.set(count.get() + 1));
}

/// Returns `true` when `path` affects ignore/attribute/submodule/Git-index metadata
/// and must trigger a full scan rather than an incremental `fsmonitor` delta.
#[must_use]
pub(crate) fn is_fsmonitor_metadata_path(path: &[u8]) -> bool {
    path == b".gitignore"
        || path.ends_with(b"/.gitignore")
        || path == b".gitattributes"
        || path.ends_with(b"/.gitattributes")
        || path == b".gitmodules"
        || path == b".git/info/exclude"
        || path == b".git/index"
        || path == b".git"
        || path.starts_with(b".git/")
}

/// Delta returned by querying the active `fsmonitor` backend before a scan or capture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsMonitorDelta {
    /// Monitor unavailable, timed out, overflowed, or emitted a trivial `"/"` response.
    FullScan {
        source: Option<BString>,
        new_token: Option<BString>,
    },
    /// Incremental path set modified since the previous token.
    Changed {
        source: BString,
        new_token: BString,
        changed_paths: Vec<BString>,
    },
}

/// Query configured `fsmonitor` backends, always failing closed to [`FsMonitorDelta::FullScan`].
#[must_use]
pub fn query_fsmonitor(repo: &LocalRepository, prev_token: Option<&BStr>) -> FsMonitorDelta {
    query_fsmonitor_with_source(repo, None, prev_token)
}

/// Query configured `fsmonitor` backends, passing `prev_token` only when querying `prev_source`.
#[must_use]
pub fn query_fsmonitor_with_source(
    repo: &LocalRepository,
    prev_source: Option<&BStr>,
    prev_token: Option<&BStr>,
) -> FsMonitorDelta {
    if repo.inner.config_snapshot().boolean("git2.fsmonitor") == Some(false) {
        return FsMonitorDelta::FullScan {
            source: None,
            new_token: None,
        };
    }

    let token_for = |backend: &str| -> Option<&BStr> {
        match prev_source {
            None => prev_token,
            Some(src) if src == backend.as_bytes() => prev_token,
            Some(_) => None,
        }
    };

    if let Some(delta) = query_watch_socket(repo.git_dir(), token_for(SOURCE_GIT2_WATCH)) {
        return delta;
    }

    if let Some(delta) = query_git_daemon_ipc(repo, token_for(SOURCE_GIT_DAEMON)) {
        return delta;
    }

    if let Some(cmd) = resolve_trusted_core_fsmonitor_hook(repo)
        && let Some(delta) = query_core_hook(repo, cmd.as_slice(), token_for(SOURCE_CORE_HOOK))
    {
        return delta;
    }

    FsMonitorDelta::FullScan {
        source: None,
        new_token: None,
    }
}

fn verify_peer_and_connect(socket_path: &Path) -> Option<UnixStream> {
    let euid = rustix::process::geteuid();
    let meta = std::fs::symlink_metadata(socket_path).ok()?;
    if meta.uid() != euid.as_raw() {
        return None;
    }
    let stream = UnixStream::connect(socket_path).ok()?;
    let cred = rustix::net::sockopt::socket_peercred(&stream).ok()?;
    if cred.uid != euid {
        return None;
    }
    let _ = stream.set_read_timeout(Some(WATCH_SOCKET_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WATCH_SOCKET_TIMEOUT));
    Some(stream)
}

fn read_to_end_bounded(mut reader: impl io::Read, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0_u8; 8192];
    loop {
        let n = reader.read(&mut buf).ok()?;
        if n == 0 {
            return Some(out);
        }
        if out.len().saturating_add(n) > max_bytes {
            return None;
        }
        out.extend_from_slice(&buf[..n]);
    }
}

fn query_watch_socket(git_dir: &Path, prev_token: Option<&BStr>) -> Option<FsMonitorDelta> {
    let sock_path = git_dir.join("git2").join("watch.sock");
    let mut stream = verify_peer_and_connect(&sock_path)?;

    let mut req = Vec::with_capacity(64);
    req.extend_from_slice(b"QUERY");
    if let Some(token) = prev_token
        && !token.is_empty()
        && token.len() <= MAX_TOKEN_BYTES
        && !token.contains(&b'\n')
        && !token.contains(&b'\0')
    {
        req.push(b' ');
        req.extend_from_slice(AsRef::<[u8]>::as_ref(token));
    }
    req.push(b'\n');
    stream.write_all(&req).ok()?;
    let _ = stream.shutdown(Shutdown::Write);

    let response = read_to_end_bounded(&mut stream, MAX_FSMONITOR_RESPONSE_BYTES)?;
    parse_watch_socket_response(&response)
}

fn parse_watch_socket_response(bytes: &[u8]) -> Option<FsMonitorDelta> {
    let source = BString::from(SOURCE_GIT2_WATCH);
    if let Some(rest) = bytes.strip_prefix(b"FULL ") {
        let token_end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        let token = &rest[..token_end];
        if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
            return None;
        }
        return Some(FsMonitorDelta::FullScan {
            source: Some(source),
            new_token: Some(BString::from(token)),
        });
    }
    if let Some(rest) = bytes.strip_prefix(b"DELTA ") {
        return parse_nul_v2_payload(source, rest);
    }
    None
}

fn query_git_daemon_ipc(
    repo: &LocalRepository,
    prev_token: Option<&BStr>,
) -> Option<FsMonitorDelta> {
    for candidate in [
        repo.git_dir().join("fsmonitor--daemon").join("ipc"),
        repo.common_dir().join("fsmonitor--daemon").join("ipc"),
    ] {
        if let Some(mut stream) = verify_peer_and_connect(&candidate) {
            let token_bytes = prev_token.map_or(&[][..], AsRef::<[u8]>::as_ref);
            if token_bytes.len() > MAX_TOKEN_BYTES {
                return None;
            }
            let mut body = Vec::with_capacity(token_bytes.len() + 1);
            body.extend_from_slice(token_bytes);
            body.push(0);
            if write_pkt_data(&mut stream, &body).is_err() || stream.write_all(b"0000").is_err() {
                return None;
            }
            let _ = stream.shutdown(Shutdown::Write);
            let payload = read_pkt_lines_until_flush(&mut stream, MAX_FSMONITOR_RESPONSE_BYTES)?;
            return parse_nul_v2_payload(BString::from(SOURCE_GIT_DAEMON), &payload);
        }
    }
    None
}

fn write_pkt_data(writer: &mut impl io::Write, data: &[u8]) -> io::Result<()> {
    let total = data.len() + 4;
    if total > 65_520 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pkt-line too large",
        ));
    }
    let header = format!("{total:04x}");
    writer.write_all(header.as_bytes())?;
    writer.write_all(data)
}

fn read_pkt_lines_until_flush(reader: &mut impl io::Read, max_bytes: usize) -> Option<Vec<u8>> {
    let mut payload = Vec::new();
    let mut header = [0_u8; 4];
    loop {
        if reader.read_exact(&mut header).is_err() {
            return None;
        }
        let hex = std::str::from_utf8(&header).ok()?;
        let len = usize::from_str_radix(hex, 16).ok()?;
        if len == 0 {
            return Some(payload);
        }
        if len < 4 {
            return None;
        }
        let data_len = len - 4;
        if payload.len().saturating_add(data_len) > max_bytes {
            return None;
        }
        let start = payload.len();
        payload.resize(start + data_len, 0);
        if reader.read_exact(&mut payload[start..]).is_err() {
            return None;
        }
    }
}

/// Resolve `core.fsmonitor` hook command when trusted (non-repo-local).
///
/// Matches Git's provenance model (`filter.rs`): any `core.fsmonitor` hook defined in
/// `Source::Local` or `Source::Worktree` is ignored without spawning, failing closed to
/// [`FsMonitorDelta::FullScan`]. Values matching boolean `"true"`/`"false"` select Git's
/// builtin daemon mode rather than an external hook command and are skipped here.
fn resolve_trusted_core_fsmonitor_hook(repo: &LocalRepository) -> Option<BString> {
    let config = repo.inner.config_snapshot();
    let sections = config.sections_by_name("core")?;
    let mut effective: Option<(BString, bool)> = None;
    for section in sections {
        let Some(raw) = section.body().value("fsmonitor") else {
            continue;
        };
        let is_local = matches!(
            section.meta().source,
            gix::config::Source::Local | gix::config::Source::Worktree
        );
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case(b"true")
            || trimmed.eq_ignore_ascii_case(b"false")
            || trimmed.eq_ignore_ascii_case(b"yes")
            || trimmed.eq_ignore_ascii_case(b"no")
            || trimmed.eq_ignore_ascii_case(b"on")
            || trimmed.eq_ignore_ascii_case(b"off")
            || trimmed == b"0"
            || trimmed == b"1"
        {
            effective = None;
            continue;
        }
        effective = Some((BString::from(trimmed), is_local));
    }
    match effective {
        Some((cmd, false)) => Some(cmd),
        _ => None,
    }
}

fn query_core_hook(
    repo: &LocalRepository,
    command: &[u8],
    prev_token: Option<&BStr>,
) -> Option<FsMonitorDelta> {
    let token_arg = prev_token.map_or(&[][..], AsRef::<[u8]>::as_ref);
    if token_arg.contains(&0) {
        return None;
    }

    let mut script = Vec::with_capacity(command.len() + 16);
    script.extend_from_slice(command);
    script.extend_from_slice(b" \"$1\" \"$2\"");

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(OsStr::from_bytes(&script))
        .arg("sh")
        .arg("2")
        .arg(OsStr::from_bytes(token_arg))
        .process_group(0)
        .current_dir(repo.workdir())
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    crate::context::anchor_inherited_git_environment(&mut cmd);

    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (done_tx, done_rx) = mpsc::channel();
    let reader_handle = std::thread::spawn(move || {
        let out = read_to_end_bounded(stdout, MAX_FSMONITOR_RESPONSE_BYTES);
        let _ = done_tx.send(());
        out
    });

    let status: ExitStatus = wait_child_with_timeout(&mut child, &done_rx, HOOK_TIMEOUT)?;
    let output = reader_handle.join().ok().flatten()?;
    if !status.success() {
        return None;
    }
    parse_nul_v2_payload(BString::from(SOURCE_CORE_HOOK), &output)
}

fn wait_child_with_timeout(
    child: &mut Child,
    done_rx: &mpsc::Receiver<()>,
    timeout: Duration,
) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            kill_child_group(child);
            let _ = child.wait();
            return None;
        }
        match done_rx.recv_timeout(remaining.min(Duration::from_millis(10))) {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                if let Ok(Some(status)) = child.try_wait() {
                    return Some(status);
                }
                let final_wait = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(final_wait.min(Duration::from_millis(2)));
            }
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

fn kill_child_group(child: &mut Child) {
    if let Ok(raw_pid) = i32::try_from(child.id())
        && let Some(pid) = rustix::process::Pid::from_raw(raw_pid)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
}

/// Parse `<new_token>\0<path1>\0...` (used by `core.fsmonitor` v2, `fsmonitor--daemon`, and `DELTA`).
///
/// Any `"/"` path triggers a trivial [`FsMonitorDelta::FullScan`] while still preserving `new_token`
/// so the subsequent capture seeds `statcache` v2 with the monitor's latest clock.
pub(crate) fn parse_nul_v2_payload(source: BString, payload: &[u8]) -> Option<FsMonitorDelta> {
    let first_nul = payload.iter().position(|&b| b == 0)?;
    let new_token = &payload[..first_nul];
    if new_token.is_empty() || new_token.len() > MAX_TOKEN_BYTES {
        return None;
    }
    let token = BString::from(new_token);
    let mut changed_paths = Vec::new();
    let mut trivial_full = false;
    for raw_path in payload[first_nul + 1..].split(|&b| b == 0) {
        if raw_path.is_empty() {
            continue;
        }
        if raw_path == b"/" {
            trivial_full = true;
            break;
        }
        changed_paths.push(BString::from(raw_path));
    }
    if trivial_full {
        return Some(FsMonitorDelta::FullScan {
            source: Some(source),
            new_token: Some(token),
        });
    }
    Some(FsMonitorDelta::Changed {
        source,
        new_token: token,
        changed_paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_v2_trivial_root_preserves_token() {
        let delta = parse_nul_v2_payload(BString::from(SOURCE_CORE_HOOK), b"tok99\0/\0").unwrap();
        assert_eq!(
            delta,
            FsMonitorDelta::FullScan {
                source: Some(BString::from(SOURCE_CORE_HOOK)),
                new_token: Some(BString::from("tok99")),
            }
        );
    }

    #[test]
    fn parse_v2_preserves_non_utf8_paths() {
        let mut raw = Vec::from(&b"clock-7\0"[..]);
        raw.extend_from_slice(b"dir/\xff_raw.txt\0second.txt\0");
        let delta = parse_nul_v2_payload(BString::from(SOURCE_CORE_HOOK), &raw).unwrap();
        assert_eq!(
            delta,
            FsMonitorDelta::Changed {
                source: BString::from(SOURCE_CORE_HOOK),
                new_token: BString::from("clock-7"),
                changed_paths: vec![
                    BString::from(b"dir/\xff_raw.txt".as_slice()),
                    BString::from("second.txt"),
                ],
            }
        );
    }
}
