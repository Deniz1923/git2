#[cfg(unix)]
mod beyond_git_cli;
#[cfg(unix)]
mod bisect_cli;
#[cfg(unix)]
mod branch_switch_tag_cli;
#[cfg(unix)]
mod checkout_cli;
#[cfg(unix)]
mod clean_cli;
#[cfg(unix)]
mod cli;
#[cfg(unix)]
mod color_pager_cli;
#[cfg(unix)]
mod commit_amend_cli;
#[cfg(unix)]
mod commit_log_cli;
#[cfg(unix)]
mod completion_cli;
#[cfg(unix)]
mod conflict_cli;
#[cfg(unix)]
mod conflict_lifecycle_cli;
#[cfg(unix)]
mod conflict_review_cli;
#[cfg(all(unix, debug_assertions))]
mod crash_recovery;
#[cfg(unix)]
mod diff_show_cli;
mod editor_cli;
#[cfg(unix)]
mod global_options_cli;
#[cfg(unix)]
mod history_cli;
#[cfg(unix)]
mod hooks_cli;
#[cfg(unix)]
mod init_cli;
#[cfg(unix)]
mod json_cli;
#[cfg(unix)]
mod linked_worktrees_cli;
#[cfg(unix)]
mod log_reflog_cli;
#[cfg(unix)]
mod log_review_cli;
#[cfg(unix)]
mod log_rich_cli;
#[cfg(unix)]
mod mv_cli;
#[cfg(unix)]
mod network_cli;
#[cfg(unix)]
mod packed_cas_cli;
#[cfg(unix)]
mod patch_mode_cli;
mod patches_cli;
#[cfg(unix)]
mod plumbing_cli;
#[cfg(unix)]
mod range_diff_cli;
#[cfg(unix)]
mod rebase_interactive_cli;
#[cfg(all(unix, debug_assertions))]
mod recovery_ux_cli;
#[cfg(unix)]
mod reflog_cli;
#[cfg(all(unix, debug_assertions))]
mod reftable_cli;
#[cfg(all(unix, debug_assertions))]
mod reftable_review_cli;
#[cfg(unix)]
mod release_readiness;
#[cfg(unix)]
mod rerere_cli;
#[cfg(all(unix, debug_assertions))]
mod reset_undo_cli;
#[cfg(all(unix, debug_assertions))]
mod restore_cli;
#[cfg(unix)]
mod rm_cli;
#[cfg(unix)]
mod rollback_safety_cli;
#[cfg(unix)]
mod scan_concurrency_cli;
#[cfg(unix)]
mod sha256_cli;
#[cfg(unix)]
mod shallow_filters_cli;
#[cfg(unix)]
mod show_branch_submodule_cli;
#[cfg(unix)]
mod signing_cli;
#[cfg(unix)]
mod sparse_index_cli;
#[cfg(all(unix, debug_assertions))]
mod stage_cli;
#[cfg(unix)]
mod stash_cli;
#[cfg(unix)]
mod status_formats_cli;
#[cfg(unix)]
mod status_renames_cli;
#[cfg(unix)]
mod status_review_cli;
#[cfg(unix)]
mod storage_gc_cli;
#[cfg(unix)]
mod streaming_cli;
#[cfg(unix)]
mod submodule_cli;
#[cfg(all(unix, debug_assertions))]
mod submodules_sparse_cli;
#[cfg(unix)]
mod surgical_view_cli;
#[cfg(unix)]
mod watch_cli;
#[cfg(unix)]
mod worktree_cli;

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
