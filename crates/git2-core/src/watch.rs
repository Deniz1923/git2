//! Opt-in Linux `inotify` tree watcher (`git2 watch`) with fail-closed event ring.
//!
//! [`InotifyTree`] watches the worktree (skipping `.git/` except `.git/index` and
//! `.git/info/exclude`), recursively registers new subdirectories alongside an initial
//! child scan so files created in the race window are never lost, and maintains a bounded
//! 64,000-event ring keyed by `(epoch, seq)`. Kernel queue overflows (`IN_Q_OVERFLOW`)
//! and watch-limit exhaustion (`ENOSPC`) bump `epoch` and clear the ring so clients fall
//! back to a full scan cleanly.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use bstr::BString;
use rustix::fs::inotify::{
    self, CreateFlags, ReadFlags, WatchFlags, add_watch, remove_watch,
};
use rustix::io::Errno;

use crate::{Error, Result};

/// Maximum buffered event entries in the `(epoch, seq)` ring before eviction / rescan.
pub const MAX_WATCH_EVENT_RING: usize = 64_000;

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
    Changed {
        token: String,
        paths: Vec<BString>,
    },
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

    /// Force an epoch bump + ring clear (identical to kernel `IN_Q_OVERFLOW` / `ENOSPC`).
    pub fn mark_overflow(&mut self) {
        self.epoch = self.epoch.saturating_add(1);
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
        let git_flags = WatchFlags::CREATE | WatchFlags::DELETE | WatchFlags::MOVED_TO | WatchFlags::MODIFY;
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
                        self.wd_to_target.insert(wd, WatchTarget::Workdir(rel.clone()));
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

    /// Cleanly drop a stale watch descriptor if present.
    #[allow(dead_code)]
    fn unwatch(&mut self, wd: i32) {
        if let Some(WatchTarget::Workdir(rel)) = self.wd_to_target.remove(&wd) {
            self.rel_to_wd.remove(&rel);
            let _ = remove_watch(self.fd.as_fd(), wd);
        }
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
