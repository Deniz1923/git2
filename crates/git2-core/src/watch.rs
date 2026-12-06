//! Opt-in Linux `inotify` tree watcher (`git2 watch`) with fail-closed event ring
//! and owner-private Unix domain socket server (`<git_dir>/git2/watch.sock`).
//!
//! [`InotifyTree`] watches the worktree (skipping `.git/` except `.git/index` and
//! `.git/info/exclude`), recursively registers new subdirectories alongside an initial
//! child scan so files created in the race window are never lost, and maintains a bounded
//! 64,000-event ring keyed by `(epoch, seq)`. Kernel queue overflows (`QUEUE_OVERFLOW`)
//! and watch-limit exhaustion (`ENOSPC`) bump `epoch` and clear the ring so clients fall
//! back to a full scan cleanly.
//!
//! [`run_watch`] / [`run_watch_until`] run a single-threaded `rustix::event::poll` loop
//! multiplexing the non-blocking `inotify` descriptor and `.git/git2/watch.sock` (`0600`
//! permissions, `SO_PEERCRED` peer UID verification), answering `QUERY`, `STATUS`, and
//! `STOP` requests and recording debounced, rate-limited `git2:watch` checkpoints using
//! non-blocking advisory lock acquisition (`try_lock_optional`).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, BufRead as _, BufReader, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::net::Shutdown;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bstr::BString;
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags, add_watch, remove_watch};
use rustix::io::Errno;

use crate::recovery::RecoveryStore;
use crate::repository::LocalRepository;
use crate::{Error, Result};

/// Maximum buffered event entries in the `(epoch, seq)` ring before eviction / rescan.
pub const MAX_WATCH_EVENT_RING: usize = 64_000;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_SOCKET_LINE_BYTES: usize = 8192;
const POLL_SLICE: Duration = Duration::from_millis(25);
const FOREIGN_GIT_LOCKS: &[&str] = &[
    "index.lock",
    "HEAD.lock",
    "shallow.lock",
    "packed-refs.lock",
];

#[derive(Debug, Clone, PartialEq, Eq)]
enum WatchTarget {
    Workdir(BString),
    GitDir,
    GitInfoDir,
}

/// Delta query answer returned by [`InotifyTree::query_since`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InotifyDelta {
    /// No valid matching epoch/sequence window (stale token, overflow, or initial query); caller must full-scan.
    Full { token: String },
    /// Exact set of modified worktree-relative paths since `token`.
    Changed { token: String, paths: Vec<BString> },
}

/// Configuration for [`run_watch`] and [`run_watch_until`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchOptions {
    /// Idle settle window in milliseconds before recording a `git2:watch` checkpoint.
    pub debounce_ms: u64,
    /// Maximum automatic `git2:watch` checkpoints allowed in any rolling 60-second window.
    pub max_checkpoints_per_min: u32,
    /// When `true`, serve `fsmonitor` queries on `watch.sock` without recording automatic checkpoints.
    pub no_checkpoint: bool,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            debounce_ms: 500,
            max_checkpoints_per_min: 12,
            no_checkpoint: false,
        }
    }
}

/// Live status reported by [`watch_status`] over `<git_dir>/git2/watch.sock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub epoch: u64,
    pub checkpoints_recorded: u64,
    pub queries_served: u64,
    pub watch_count: usize,
}

/// Final counters returned when [`run_watch`] / [`run_watch_until`] exits cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WatchSummary {
    pub checkpoints_recorded: u64,
    pub queries_served: u64,
    pub overflows: u64,
}

/// Non-blocking Linux `inotify` watcher over a Git worktree and selective `.git` metadata.
pub struct InotifyTree {
    fd: OwnedFd,
    workdir: PathBuf,
    git_dir: PathBuf,
    wd_to_target: HashMap<i32, WatchTarget>,
    rel_to_wd: HashMap<BString, i32>,
    epoch: u64,
    next_seq: u64,
    oldest_seq: u64,
    overflows: u64,
    ring: VecDeque<(u64, BString)>,
}

impl InotifyTree {
    /// Initialize a non-blocking `inotify` instance and watch `workdir` plus `.git` index/exclude metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if `inotify_init1` fails, the worktree root cannot be watched, or reading
    /// directory entries fails unexpectedly.
    pub fn open(workdir: &Path, git_dir: &Path) -> Result<Self> {
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)
            .map_err(|err| Error::Io(err.into()))?;
        let mut tree = Self {
            fd,
            workdir: workdir.to_path_buf(),
            git_dir: git_dir.to_path_buf(),
            wd_to_target: HashMap::new(),
            rel_to_wd: HashMap::new(),
            epoch: 1,
            next_seq: 1,
            oldest_seq: 1,
            overflows: 0,
            ring: VecDeque::new(),
        };
        tree.watch_workdir_tree(&BString::default(), false)?;
        tree.watch_git_metadata()?;
        Ok(tree)
    }

    /// Borrow the underlying non-blocking `inotify` file descriptor (for `poll`).
    #[must_use]
    pub fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }

    /// Current monotonic `(epoch, seq)` token string formatted as `"<epoch>:<seq>"`.
    #[must_use]
    pub fn current_token(&self) -> String {
        format!("{}:{}", self.epoch, self.next_seq.saturating_sub(1))
    }

    /// Current overflow/reset epoch counter.
    #[must_use]
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Cumulative overflow/reset count observed by this watcher.
    #[must_use]
    pub const fn overflow_count(&self) -> u64 {
        self.overflows
    }

    /// Number of currently active kernel watch descriptors.
    #[must_use]
    pub fn watch_count(&self) -> usize {
        self.wd_to_target.len()
    }

    /// Drain all currently pending kernel `inotify` events without blocking.
    ///
    /// Returns `true` when at least one relevant worktree/index/exclude change or overflow was observed.
    ///
    /// # Errors
    ///
    /// Returns an error on fatal read failure from the `inotify` file descriptor.
    pub fn drain_events(&mut self) -> Result<bool> {
        let mut buf = [const { MaybeUninit::uninit() }; 4096];
        let mut new_dirs: Vec<BString> = Vec::new();
        let mut removed_wds: Vec<i32> = Vec::new();
        let mut recorded: Vec<BString> = Vec::new();
        let mut overflow = false;

        {
            let mut reader = inotify::Reader::new(self.fd.as_fd(), &mut buf);
            loop {
                let event = match reader.next() {
                    Ok(ev) => ev,
                    Err(Errno::AGAIN) => break,
                    Err(err) => return Err(Error::Io(err.into())),
                };

                let flags = event.events();
                if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
                    overflow = true;
                    break;
                }

                let wd = event.wd();
                let Some(target) = self.wd_to_target.get(&wd) else {
                    continue;
                };
                let name = event.file_name().map(std::ffi::CStr::to_bytes);
                match target {
                    WatchTarget::GitDir => {
                        if name == Some(b"index") {
                            recorded.push(BString::from(".git/index"));
                        }
                    }
                    WatchTarget::GitInfoDir => {
                        if name == Some(b"exclude") {
                            recorded.push(BString::from(".git/info/exclude"));
                        }
                    }
                    WatchTarget::Workdir(dir_rel) => {
                        if flags.intersects(
                            ReadFlags::DELETE_SELF | ReadFlags::MOVE_SELF | ReadFlags::IGNORED,
                        ) {
                            removed_wds.push(wd);
                        }
                        let Some(name_bytes) = name.filter(|n| !n.is_empty()) else {
                            continue;
                        };
                        let rel = join_rel(dir_rel.as_slice(), name_bytes);
                        if rel.as_slice() == b".git" || rel.starts_with(b".git/") {
                            continue;
                        }
                        if flags.contains(ReadFlags::ISDIR) {
                            if flags.intersects(ReadFlags::CREATE | ReadFlags::MOVED_TO) {
                                new_dirs.push(rel.clone());
                            }
                            if flags.intersects(ReadFlags::DELETE | ReadFlags::MOVED_FROM) {
                                recorded.push(rel);
                            }
                        } else {
                            recorded.push(rel);
                        }
                    }
                }
            }
        }

        if overflow {
            self.mark_overflow();
            return Ok(true);
        }
        let dirty = !recorded.is_empty() || !new_dirs.is_empty();
        for path in recorded {
            self.push_event(path);
        }
        for wd in removed_wds {
            if let Some(WatchTarget::Workdir(rel)) = self.wd_to_target.remove(&wd) {
                self.rel_to_wd.remove(&rel);
            }
        }
        for dir_rel in new_dirs {
            self.watch_workdir_tree(&dir_rel, true)?;
        }
        Ok(dirty)
    }

    /// Answer a `QUERY <token>` request against the `(epoch, seq)` ring.
    #[must_use]
    pub fn query_since(&self, token: Option<&str>) -> InotifyDelta {
        let current = self.current_token();
        let Some(raw) = token.filter(|t| !t.is_empty()) else {
            return InotifyDelta::Full { token: current };
        };
        let Some((ep_s, seq_s)) = raw.split_once(':') else {
            return InotifyDelta::Full { token: current };
        };
        let (Ok(req_epoch), Ok(req_seq)) = (ep_s.parse::<u64>(), seq_s.parse::<u64>()) else {
            return InotifyDelta::Full { token: current };
        };
        let latest_seq = self.next_seq.saturating_sub(1);
        if req_epoch != self.epoch
            || req_seq > latest_seq
            || req_seq.saturating_add(1) < self.oldest_seq
        {
            return InotifyDelta::Full { token: current };
        }
        let mut dedup = BTreeSet::new();
        for (seq, path) in &self.ring {
            if *seq > req_seq {
                dedup.insert(path.clone());
            }
        }
        InotifyDelta::Changed {
            token: current,
            paths: dedup.into_iter().collect(),
        }
    }

    /// Force an epoch bump + ring clear (identical to kernel `IN_QUEUE_OVERFLOW` / `ENOSPC`).
    pub fn mark_overflow(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
        self.overflows = self.overflows.saturating_add(1);
        self.ring.clear();
        self.oldest_seq = self.next_seq;
    }

    fn push_event(&mut self, rel_path: BString) {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.ring.len() >= MAX_WATCH_EVENT_RING {
            let _ = self.ring.pop_front();
            if let Some((front_seq, _)) = self.ring.front() {
                self.oldest_seq = *front_seq;
            } else {
                self.oldest_seq = self.next_seq;
            }
        }
        self.ring.push_back((seq, rel_path));
    }

    fn watch_git_metadata(&mut self) -> Result<()> {
        let git_flags =
            WatchFlags::CREATE | WatchFlags::DELETE | WatchFlags::MOVED_TO | WatchFlags::MODIFY;
        match add_watch(self.fd.as_fd(), &self.git_dir, git_flags) {
            Ok(wd) => {
                self.wd_to_target.insert(wd, WatchTarget::GitDir);
            }
            Err(Errno::NOSPC) => self.mark_overflow(),
            Err(err) => return Err(Error::Io(err.into())),
        }
        let info_dir = self.git_dir.join("info");
        if info_dir.is_dir() {
            match add_watch(self.fd.as_fd(), &info_dir, git_flags) {
                Ok(wd) => {
                    self.wd_to_target.insert(wd, WatchTarget::GitInfoDir);
                }
                Err(Errno::NOSPC | Errno::NOENT | Errno::NOTDIR) => {
                    self.mark_overflow();
                }
                Err(err) => return Err(Error::Io(err.into())),
            }
        }
        Ok(())
    }

    fn watch_workdir_tree(&mut self, root_rel: &BString, record_children: bool) -> Result<()> {
        let flags = worktree_watch_flags();
        let mut queue = VecDeque::new();
        queue.push_back(root_rel.clone());

        while let Some(rel) = queue.pop_front() {
            let abs = if rel.is_empty() {
                self.workdir.clone()
            } else {
                self.workdir.join(OsStr::from_bytes(rel.as_slice()))
            };
            let Ok(meta) = fs::symlink_metadata(&abs) else {
                continue;
            };
            if !meta.is_dir() {
                continue;
            }

            if !self.rel_to_wd.contains_key(&rel) {
                match add_watch(self.fd.as_fd(), &abs, flags) {
                    Ok(wd) => {
                        self.rel_to_wd.insert(rel.clone(), wd);
                        self.wd_to_target
                            .insert(wd, WatchTarget::Workdir(rel.clone()));
                    }
                    Err(Errno::NOSPC) => {
                        self.mark_overflow();
                        return Ok(());
                    }
                    Err(Errno::NOENT | Errno::NOTDIR | Errno::ACCESS) => continue,
                    Err(err) => return Err(Error::Io(err.into())),
                }
            }

            let Ok(entries) = fs::read_dir(&abs) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let name_bytes = name.as_bytes();
                if rel.is_empty() && name_bytes == b".git" {
                    continue;
                }
                let child_rel = join_rel(rel.as_slice(), name_bytes);
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_dir() {
                    queue.push_back(child_rel);
                } else if record_children {
                    self.push_event(child_rel);
                }
            }
        }
        Ok(())
    }

    #[allow(dead_code)]
    fn unwatch(&mut self, wd: i32) {
        if let Some(WatchTarget::Workdir(rel)) = self.wd_to_target.remove(&wd) {
            self.rel_to_wd.remove(&rel);
            let _ = remove_watch(self.fd.as_fd(), wd);
        }
    }
}

struct WatchCleanupGuard {
    sock: PathBuf,
    pid: PathBuf,
    lock: PathBuf,
}

impl Drop for WatchCleanupGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.sock);
        let _ = fs::remove_file(&self.pid);
        let _ = fs::remove_file(&self.lock);
    }
}

/// Run the foreground `git2 watch` daemon until interrupted via [`watch_stop`].
///
/// # Errors
///
/// Returns an error if the repository is unsupported or unadopted, another live watcher is
/// already bound to `<git_dir>/git2/watch.sock`, or initializing `inotify`/socket fails.
pub fn run_watch(repo_path: &Path, options: WatchOptions) -> Result<WatchSummary> {
    let stop = Arc::new(AtomicBool::new(false));
    run_watch_until(repo_path, options, &stop)
}

/// Run the `git2 watch` daemon event loop until `stop` becomes `true` or `STOP` is received over `watch.sock`.
///
/// # Errors
///
/// Returns an error if the repository is unsupported or unadopted, another live watcher is
/// already running, or `inotify`/Unix socket initialization fails.
#[allow(clippy::too_many_lines)]
pub fn run_watch_until(
    repo_path: &Path,
    options: WatchOptions,
    stop: &Arc<AtomicBool>,
) -> Result<WatchSummary> {
    let repo = LocalRepository::discover(repo_path)?;
    let store = RecoveryStore::open(repo.git_dir())?;
    let sidecar_dir = repo.git_dir().join("git2");
    let sock_path = sidecar_dir.join("watch.sock");
    let pid_path = sidecar_dir.join("watch.pid");
    let lock_path = sidecar_dir.join("watch.lock");

    if fs::symlink_metadata(&sock_path).is_ok() {
        if connect_owner_socket(&sock_path).is_some() {
            return Err(Error::UnsupportedRepository(
                "a git2 watch daemon is already running for this repository (use `git2 watch --stop` to stop it)"
                    .to_owned(),
            ));
        }
        let _ = fs::remove_file(&sock_path);
        let _ = fs::remove_file(&pid_path);
    } else if fs::symlink_metadata(&pid_path).is_ok() {
        let _ = fs::remove_file(&pid_path);
    }

    let listener = UnixListener::bind(&sock_path)?;
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    fs::write(&pid_path, format!("{}\n", std::process::id()))?;
    fs::set_permissions(&pid_path, fs::Permissions::from_mode(0o600))?;
    let _cleanup = WatchCleanupGuard {
        sock: sock_path.clone(),
        pid: pid_path.clone(),
        lock: lock_path,
    };

    let mut tree = InotifyTree::open(repo.workdir(), repo.git_dir())?;
    let mut checkpoints_recorded: u64 = 0;
    let mut queries_served: u64 = 0;
    let mut pending_since: Option<Instant> = None;
    let mut checkpoint_times: VecDeque<Instant> = VecDeque::new();
    let debounce = Duration::from_millis(options.debounce_ms);

    while !stop.load(Ordering::Relaxed) {
        let timeout_dur = pending_since.map_or(POLL_SLICE, |since| {
            debounce.saturating_sub(since.elapsed()).min(POLL_SLICE)
        });
        let timeout_spec = duration_to_timespec(timeout_dur);

        let poll_res = {
            let tree_fd = tree.as_fd();
            let listener_fd = listener.as_fd();
            let mut fds = [
                PollFd::new(&tree_fd, PollFlags::IN),
                PollFd::new(&listener_fd, PollFlags::IN),
            ];
            poll(&mut fds, Some(&timeout_spec)).map(|_| (fds[0].revents(), fds[1].revents()))
        };

        let (tree_revents, listener_revents) = match poll_res {
            Ok(pair) => pair,
            Err(Errno::INTR) => {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                continue;
            }
            Err(err) => return Err(Error::Io(err.into())),
        };

        if tree_revents.contains(PollFlags::IN) && tree.drain_events()? && !options.no_checkpoint {
            pending_since = Some(Instant::now());
        }

        if listener_revents.contains(PollFlags::IN) {
            serve_pending_clients(
                &listener,
                &mut tree,
                stop,
                checkpoints_recorded,
                &mut queries_served,
            );
            if stop.load(Ordering::Relaxed) {
                break;
            }
        }

        if let Some(since) = pending_since
            && !options.no_checkpoint
            && since.elapsed() >= debounce
        {
            let now = Instant::now();
            while let Some(&front) = checkpoint_times.front() {
                if now.saturating_duration_since(front) >= Duration::from_secs(60) {
                    let _ = checkpoint_times.pop_front();
                } else {
                    break;
                }
            }
            if options.max_checkpoints_per_min == 0
                || checkpoint_times.len() >= options.max_checkpoints_per_min as usize
            {
                continue;
            }
            if !store.has_pending().unwrap_or(true)
                && !has_foreign_git_lock(repo.git_dir(), repo.common_dir())
                && let Ok(Some(_watch_activity)) = store.try_lock_watch_activity()
                && let Ok(Some(lock)) = store.try_lock_optional()
                && let Ok(fresh_repo) = LocalRepository::discover(repo_path)
            {
                if let Ok(outcome) = fresh_repo.record_watch_checkpoint_locked(&store, &lock) {
                    pending_since = None;
                    if outcome.changed {
                        checkpoints_recorded = checkpoints_recorded.saturating_add(1);
                        checkpoint_times.push_back(Instant::now());
                    }
                } else {
                    pending_since = Some(Instant::now());
                }
                drop(lock);
            }
        }
    }

    Ok(WatchSummary {
        checkpoints_recorded,
        queries_served,
        overflows: tree.overflow_count(),
    })
}

/// Inspect live status of `<git_dir>/git2/watch.sock` via `SO_PEERCRED`-verified `STATUS`.
///
/// # Errors
///
/// Returns an error if repository discovery fails.
pub fn watch_status(repo_path: &Path) -> Result<WatchStatus> {
    let repo = LocalRepository::discover_read_only(repo_path)?;
    let sock_path = repo.git_dir().join("git2").join("watch.sock");
    let Some(mut stream) = connect_owner_socket(&sock_path) else {
        return Ok(WatchStatus {
            running: false,
            pid: None,
            epoch: 0,
            checkpoints_recorded: 0,
            queries_served: 0,
            watch_count: 0,
        });
    };
    if stream.write_all(b"STATUS\n").is_err() {
        return Ok(WatchStatus {
            running: false,
            pid: None,
            epoch: 0,
            checkpoints_recorded: 0,
            queries_served: 0,
            watch_count: 0,
        });
    }
    let _ = stream.shutdown(Shutdown::Write);
    let mut response = String::new();
    let _ = (&mut stream)
        .take(MAX_SOCKET_LINE_BYTES as u64)
        .read_to_string(&mut response);
    Ok(parse_status_response(&response).unwrap_or(WatchStatus {
        running: false,
        pid: None,
        epoch: 0,
        checkpoints_recorded: 0,
        queries_served: 0,
        watch_count: 0,
    }))
}

/// Request a clean shutdown of the running watcher on `<git_dir>/git2/watch.sock`.
///
/// Returns `Ok(true)` if a live watcher acknowledged `STOP` (and cleans up any stale socket if
/// unreferenced), or `Ok(false)` when no watcher was active.
///
/// # Errors
///
/// Returns an error if repository discovery fails.
pub fn watch_stop(repo_path: &Path) -> Result<bool> {
    let repo = LocalRepository::discover_read_only(repo_path)?;
    let sidecar_dir = repo.git_dir().join("git2");
    let sock_path = sidecar_dir.join("watch.sock");
    let pid_path = sidecar_dir.join("watch.pid");
    let lock_path = sidecar_dir.join("watch.lock");

    if fs::symlink_metadata(&sock_path).is_err() {
        let _ = fs::remove_file(&pid_path);
        let _ = fs::remove_file(&lock_path);
        return Ok(false);
    }

    let Some(mut stream) = connect_owner_socket(&sock_path) else {
        let _ = fs::remove_file(&sock_path);
        let _ = fs::remove_file(&pid_path);
        let _ = fs::remove_file(&lock_path);
        return Ok(false);
    };

    if stream.write_all(b"STOP\n").is_err() {
        return Ok(false);
    }
    let _ = stream.shutdown(Shutdown::Write);
    let mut ack = [0_u8; 32];
    let _ = stream.read(&mut ack);

    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline && fs::symlink_metadata(&sock_path).is_ok() {
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(true)
}

fn serve_pending_clients(
    listener: &UnixListener,
    tree: &mut InotifyTree,
    stop: &Arc<AtomicBool>,
    checkpoints_recorded: u64,
    queries_served: &mut u64,
) {
    let euid = rustix::process::geteuid();
    loop {
        let stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        };
        let Ok(cred) = rustix::net::sockopt::socket_peercred(&stream) else {
            continue;
        };
        if cred.uid != euid {
            continue;
        }
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));
        let Ok(cloned) = stream.try_clone() else {
            continue;
        };
        let mut reader = BufReader::new(cloned);
        let mut line = String::new();
        if reader
            .by_ref()
            .take(MAX_SOCKET_LINE_BYTES as u64)
            .read_line(&mut line)
            .is_err()
        {
            continue;
        }
        let trimmed = line.trim();
        let mut writer = stream;
        if trimmed == "STOP" {
            let _ = writer.write_all(b"OK\n");
            let _ = writer.flush();
            let _ = writer.shutdown(Shutdown::Both);
            stop.store(true, Ordering::SeqCst);
            break;
        }
        if trimmed == "STATUS" {
            let status_line = format!(
                "OK pid={} epoch={} checkpoints={} queries={} watches={}\n",
                std::process::id(),
                tree.epoch(),
                checkpoints_recorded,
                *queries_served,
                tree.watch_count()
            );
            let _ = writer.write_all(status_line.as_bytes());
            let _ = writer.flush();
            let _ = writer.shutdown(Shutdown::Both);
            continue;
        }
        if trimmed == "QUERY" || trimmed.starts_with("QUERY ") {
            let _ = tree.drain_events();
            let token = trimmed.strip_prefix("QUERY ").map(str::trim);
            let reply = match tree.query_since(token) {
                InotifyDelta::Full { token } => format!("FULL {token}\0").into_bytes(),
                InotifyDelta::Changed { token, paths } => {
                    let mut buf = format!("DELTA {token}\0").into_bytes();
                    for path in paths {
                        buf.extend_from_slice(path.as_slice());
                        buf.push(0);
                    }
                    buf
                }
            };
            *queries_served = queries_served.saturating_add(1);
            let _ = writer.write_all(&reply);
            let _ = writer.flush();
            let _ = writer.shutdown(Shutdown::Both);
        }
    }
}

fn connect_owner_socket(socket_path: &Path) -> Option<UnixStream> {
    let euid = rustix::process::geteuid();
    let meta = fs::symlink_metadata(socket_path).ok()?;
    if meta.uid() != euid.as_raw() {
        return None;
    }
    let stream = UnixStream::connect(socket_path).ok()?;
    let cred = rustix::net::sockopt::socket_peercred(&stream).ok()?;
    if cred.uid != euid {
        return None;
    }
    let _ = stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT));
    Some(stream)
}

fn parse_status_response(raw: &str) -> Option<WatchStatus> {
    let line = raw.lines().next()?.strip_prefix("OK ")?;
    let mut pid = None;
    let mut epoch = 0_u64;
    let mut checkpoints_recorded = 0_u64;
    let mut queries_served = 0_u64;
    let mut watch_count = 0_usize;
    for part in line.split_whitespace() {
        let (k, v) = part.split_once('=')?;
        match k {
            "pid" => pid = v.parse().ok(),
            "epoch" => epoch = v.parse().ok()?,
            "checkpoints" => checkpoints_recorded = v.parse().ok()?,
            "queries" => queries_served = v.parse().ok()?,
            "watches" => watch_count = v.parse().ok()?,
            _ => {}
        }
    }
    Some(WatchStatus {
        running: true,
        pid,
        epoch,
        checkpoints_recorded,
        queries_served,
        watch_count,
    })
}

fn has_foreign_git_lock(git_dir: &Path, common_dir: &Path) -> bool {
    for dir in [git_dir, common_dir] {
        for name in FOREIGN_GIT_LOCKS {
            if dir.join(name).exists() {
                return true;
            }
        }
    }
    false
}

fn duration_to_timespec(duration: Duration) -> Timespec {
    Timespec {
        tv_sec: i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        tv_nsec: i64::from(duration.subsec_nanos()),
    }
}

const fn worktree_watch_flags() -> WatchFlags {
    WatchFlags::CREATE
        .union(WatchFlags::DELETE)
        .union(WatchFlags::MODIFY)
        .union(WatchFlags::ATTRIB)
        .union(WatchFlags::MOVED_FROM)
        .union(WatchFlags::MOVED_TO)
        .union(WatchFlags::DELETE_SELF)
        .union(WatchFlags::MOVE_SELF)
        .union(WatchFlags::CLOSE_WRITE)
        .union(WatchFlags::DONT_FOLLOW)
}

fn join_rel(dir_rel: &[u8], name: &[u8]) -> BString {
    if dir_rel.is_empty() {
        BString::from(name)
    } else {
        let mut out = Vec::with_capacity(dir_rel.len() + 1 + name.len());
        out.extend_from_slice(dir_rel);
        out.push(b'/');
        out.extend_from_slice(name);
        BString::from(out)
    }
}
