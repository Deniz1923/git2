//! Debug-only failpoint hook helpers for crash-recovery testing.
//!
//! Release builds always compile to no-op hooks and never honor test failpoint
//! environment variables.

#[cfg(all(unix, debug_assertions))]
use std::io;

#[cfg(unix)]
use git2_core::gc;
#[cfg(all(unix, debug_assertions))]
use git2_core::{Error, transaction::Failpoint};

#[cfg(unix)]
pub(crate) fn gc_failpoint_hook() -> impl FnMut(gc::CollectionFailpoint) -> git2_core::Result<()> {
    #[cfg(debug_assertions)]
    {
        let spec = std::env::var("GIT2_GC_FAILPOINT").ok();
        move |point| {
            let Some(raw) = spec.as_deref() else {
                return Ok(());
            };
            let raw = raw.strip_prefix("io:").unwrap_or(raw);
            let matches = match point {
                gc::CollectionFailpoint::AfterHorizon => raw == "after_horizon",
                gc::CollectionFailpoint::AfterNewPackWritten => raw == "after_new_pack_written",
                gc::CollectionFailpoint::BeforeDelete(index) => {
                    raw.strip_prefix("before_delete:") == Some(index.to_string().as_str())
                }
                gc::CollectionFailpoint::AfterDelete(index) => {
                    raw.strip_prefix("after_delete:") == Some(index.to_string().as_str())
                }
                gc::CollectionFailpoint::AfterOldPackRemoved => raw == "after_old_pack_removed",
                gc::CollectionFailpoint::AfterComplete => raw == "after_complete",
            };
            if matches {
                return Err(git2_core::Error::Io(io::Error::other(format!(
                    "injected gc failpoint {raw}"
                ))));
            }
            Ok(())
        }
    }
    #[cfg(not(debug_assertions))]
    {
        |_| Ok(())
    }
}

// Release builds never honor GIT2_TEST_FAILPOINT.
#[cfg(all(unix, not(debug_assertions)))]
pub(crate) fn test_failpoint_hook()
-> impl FnMut(git2_core::transaction::Failpoint) -> git2_core::Result<()> {
    |_| Ok(())
}

#[cfg(all(unix, debug_assertions))]
pub(crate) fn test_failpoint_hook() -> impl FnMut(Failpoint) -> git2_core::Result<()> {
    let spec = std::env::var("GIT2_TEST_FAILPOINT").ok();
    move |fp| {
        let Some(raw) = spec.as_deref() else {
            return Ok(());
        };
        let (mode, tag) = if let Some(tag) = raw.strip_prefix("abort:") {
            ("abort", tag)
        } else if let Some(tag) = raw.strip_prefix("io:") {
            ("io", tag)
        } else {
            return Ok(());
        };
        if failpoint_matches(tag, fp) {
            match mode {
                "abort" => std::process::abort(),
                "io" => {
                    return Err(Error::Io(io::Error::other(format!(
                        "injected failpoint {tag}"
                    ))));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

#[cfg(all(unix, debug_assertions))]
fn failpoint_matches(tag: &str, fp: Failpoint) -> bool {
    match fp {
        Failpoint::BeforeRestorePlan => tag == "before_restore_plan",
        Failpoint::BeforePendingWrite => tag == "before_pending_write",
        Failpoint::AfterPrepare => tag == "after_prepare",
        Failpoint::BeforeLockPublish(idx) => {
            tag.strip_prefix("before_lock_publish:") == Some(idx.to_string().as_str())
        }
        Failpoint::AfterLockPublish(idx) => {
            tag.strip_prefix("after_lock_publish:") == Some(idx.to_string().as_str())
        }
        Failpoint::BeforeAction(idx) => {
            tag.strip_prefix("before_action:") == Some(idx.to_string().as_str())
        }
        Failpoint::AfterAction(idx) => {
            tag.strip_prefix("after_action:") == Some(idx.to_string().as_str())
        }
        Failpoint::BeforeFinalize => tag == "before_finalize",
        Failpoint::AfterOperationWrite => tag == "after_operation_write",
        Failpoint::AfterHeadSelection => tag == "after_head_selection",
        Failpoint::BeforePendingCleanup => tag == "before_pending_cleanup",
        Failpoint::RecoverAfterOperationWrite => tag == "recover_after_operation_write",
        Failpoint::RecoverAfterHeadSelection => tag == "recover_after_head_selection",
    }
}
