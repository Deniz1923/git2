#[cfg(unix)]
mod adoption;
#[cfg(unix)]
mod beyond_git;
#[cfg(unix)]
mod bisect;
#[cfg(unix)]
mod branch_switch_tag;
#[cfg(unix)]
mod clean;
mod codec_fuzz_smoke;
#[cfg(unix)]
mod commit_amend;
#[cfg(unix)]
mod commit_log;
#[cfg(unix)]
mod delegation;
#[cfg(unix)]
mod diff_rich;
#[cfg(unix)]
mod diff_show;
#[cfg(unix)]
mod editor;
#[cfg(unix)]
mod filters_lfs;
#[cfg(unix)]
mod fsmonitor_watch;
#[cfg(unix)]
mod history;
#[cfg(unix)]
mod hooks;
#[cfg(unix)]
mod init;
#[cfg(unix)]
mod linked_worktrees;
#[cfg(unix)]
mod log_rich;
#[cfg(unix)]
mod machine_cli;
#[cfg(unix)]
mod merge_engine;
#[cfg(unix)]
mod mv;
#[cfg(unix)]
mod native_mutating_plumbing;
#[cfg(unix)]
mod network;
mod object_interop;
#[cfg(unix)]
mod packed_cas;
#[cfg(unix)]
mod patch_mode;
#[cfg(unix)]
mod patch_stash_review;
#[cfg(unix)]
mod patches;
#[cfg(unix)]
mod pathspec;
#[cfg(unix)]
mod plumbing_native;
#[cfg(unix)]
mod protocol_traces;
#[cfg(unix)]
mod recovery_format;
#[cfg(unix)]
mod recovery_ux;
#[cfg(unix)]
mod reflog;
#[cfg(unix)]
mod reftable;
#[cfg(unix)]
mod reftable_review;
#[cfg(unix)]
mod reftable_worktrees;
#[cfg(unix)]
mod repack_maintenance;
#[cfg(unix)]
mod rerere;
#[cfg(unix)]
mod reset_undo;
#[cfg(unix)]
mod restore;
#[cfg(unix)]
mod retention;
#[cfg(unix)]
mod revparse;
#[cfg(unix)]
mod rm;
#[cfg(unix)]
mod scan_concurrency;
#[cfg(unix)]
mod sha256;
#[cfg(unix)]
mod shallow;
#[cfg(unix)]
mod signing;
#[cfg(unix)]
mod sparse_index;
#[cfg(unix)]
mod sparse_index_review;
#[cfg(unix)]
mod stage;
#[cfg(unix)]
mod stash;
#[cfg(unix)]
mod status_interop;
#[cfg(unix)]
mod status_renames;
#[cfg(unix)]
mod storage_gc;
#[cfg(unix)]
mod streaming;
#[cfg(unix)]
mod submodule;
#[cfg(unix)]
mod submodules_sparse;
#[cfg(unix)]
mod surgical_view;
#[cfg(unix)]
mod transaction;

#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::path::Path;
#[cfg(unix)]
use std::process::{Command, Stdio};

/// Deterministic xorshift generator shared by seeded property/fuzz tests.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(crate) fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

/// Write an executable script without ever holding a writable descriptor for it in this process.
///
/// A forked test thread could otherwise inherit that descriptor and make a later `exec` fail with
/// `ETXTBSY` until the forked process reaches its own `exec`.
#[cfg(unix)]
pub(crate) fn write_executable_script(path: &Path, body: &[u8]) {
    let mut child = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("spawn script writer for {}: {error}", path.display()));
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(body)
        .unwrap_or_else(|error| panic!("write script {}: {error}", path.display()));
    assert!(
        child.wait().expect("wait for script writer").success(),
        "script writer failed for {}",
        path.display()
    );
}
