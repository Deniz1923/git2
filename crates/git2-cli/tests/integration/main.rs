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
mod commit_amend_cli;
#[cfg(unix)]
mod commit_log_cli;
#[cfg(unix)]
mod completion_cli;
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
mod log_rich_cli;
#[cfg(unix)]
mod mv_cli;
#[cfg(unix)]
mod network_cli;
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
#[cfg(unix)]
mod release_readiness;
#[cfg(all(unix, debug_assertions))]
mod reset_undo_cli;
#[cfg(all(unix, debug_assertions))]
mod restore_cli;
#[cfg(unix)]
mod rm_cli;
#[cfg(unix)]
mod scan_concurrency_cli;
#[cfg(unix)]
mod sha256_cli;
#[cfg(unix)]
mod signing_cli;
#[cfg(all(unix, debug_assertions))]
mod stage_cli;
#[cfg(unix)]
mod stash_cli;
#[cfg(unix)]
mod status_renames_cli;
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
mod worktree_cli;
