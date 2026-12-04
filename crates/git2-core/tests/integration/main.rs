#[cfg(unix)]
mod adoption;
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
mod mv;
#[cfg(unix)]
mod network;
mod object_interop;
#[cfg(unix)]
mod patch_mode;
#[cfg(unix)]
mod patches;
#[cfg(unix)]
mod pathspec;
#[cfg(unix)]
mod protocol_traces;
#[cfg(unix)]
mod recovery_format;
#[cfg(unix)]
mod recovery_ux;
#[cfg(unix)]
mod reflog;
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
mod signing;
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
