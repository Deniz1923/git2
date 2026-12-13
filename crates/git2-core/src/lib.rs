//! Git-compatible local repository primitives and experimental recovery capture machinery.
//!
//! The crate is private to the git2 workspace. Its interfaces can evolve before 1.0, but its
//! on-disk Git writes must always remain compatible with ordinary Git. Recovery views can be
//! captured, inspected, and restored, with native `reset`, `undo`, `add`, `commit`, and `log`
//! building on the same verified local core.

#[cfg(unix)]
pub mod absorb;
#[cfg(unix)]
pub mod amend;
#[cfg(unix)]
pub mod bisect;
#[cfg(unix)]
pub(crate) mod bounded_cache;
#[cfg(unix)]
pub mod branch;
#[cfg(unix)]
pub mod checkout;
#[cfg(unix)]
pub mod clean;
pub mod color;
#[cfg(unix)]
pub mod commit;
#[cfg(unix)]
pub mod consistency;
pub mod context;
#[cfg(unix)]
pub mod delegate;
#[cfg(unix)]
pub mod diff;
#[cfg(unix)]
pub mod editor;
#[cfg(unix)]
pub mod filter;
#[cfg(unix)]
pub mod fsmonitor;
#[doc(hidden)]
pub mod fuzz_targets;
pub mod gc;
#[cfg(unix)]
pub mod history;
#[cfg(unix)]
pub mod hooks;
#[cfg(unix)]
pub mod init;
pub mod json;
#[cfg(unix)]
pub mod log;
mod log_graph;
#[cfg(unix)]
#[cfg(unix)]
pub mod merge_engine;
#[cfg(unix)]
pub mod migrate;
#[cfg(unix)]
pub mod mv;
#[cfg(unix)]
pub mod network;
pub mod object;
#[cfg(unix)]
pub mod oplog;
#[cfg(unix)]
pub(crate) mod options;
#[cfg(unix)]
pub mod patch;
#[cfg(unix)]
pub(crate) mod patch_codec;
#[cfg(unix)]
pub mod patches;
#[cfg(unix)]
pub mod paths;
#[cfg(unix)]
pub mod pathspec;
#[cfg(unix)]
pub mod plumbing;
#[cfg(unix)]
pub mod range_diff;
#[cfg(unix)]
pub mod rebase;
#[cfg(unix)]
pub mod recovery;
#[cfg(unix)]
pub mod rerere;
#[cfg(unix)]
pub mod restack;
#[cfg(unix)]
pub mod sequencer;
#[cfg(unix)]
pub mod split;
#[cfg(unix)]
pub mod squash;
#[cfg(unix)]
#[doc(hidden)]
pub mod recovery_pack_support {
    pub use crate::recovery::cdc::{CDC_AVG_SIZE, CDC_MAX_SIZE, CDC_MIN_SIZE, FastCdc};
    pub use crate::recovery::pack::{
        ChunkRecipe, DEFAULT_PACK_THRESHOLD_BYTES, MAX_CHUNKS_PER_RECIPE, PackCatalog, PackIndex,
        PackIndexEntry, PackLocation, PackLooseOutcome, PackedCasReader, open_packed_reader_at,
        write_pack_at,
    };
}
#[cfg(unix)]
pub mod redo;
#[cfg(unix)]
pub(crate) mod reftable;
#[cfg(unix)]
#[doc(hidden)]
pub mod reftable_support {
    pub use crate::reftable::{
        CompactionFailpoint, LogRecord, LogValue, RefEntry, RefStack, RefUpdate, RefValue,
        TableData, TableInfo, append_updates, append_updates_checked, compact_stack,
        compact_stack_with_hook, decode_table, encode_table, next_update_index, parse_reflog_line,
        read_stack, synthesize_head, synthesize_log, synthesize_ref_value, synthesize_refs,
    };
}
#[cfg(unix)]
pub mod reflog;
#[cfg(unix)]
pub(crate) mod refs;
#[cfg(unix)]
pub mod remote;
#[cfg(unix)]
pub mod repack;
#[cfg(unix)]
pub mod repository;
#[cfg(unix)]
pub mod reset;
#[cfg(unix)]
pub mod restore;
#[cfg(unix)]
pub mod restore_path;
#[cfg(unix)]
pub mod restore_view_path;
#[cfg(unix)]
pub mod retention;
#[cfg(unix)]
pub mod rm;
#[cfg(unix)]
pub mod shallow;
#[cfg(unix)]
pub mod show;
#[cfg(unix)]
pub mod sidecar;
#[cfg(unix)]
pub mod signing;
#[cfg(unix)]
pub(crate) mod sparse;
#[cfg(unix)]
pub mod stage;
#[cfg(unix)]
pub mod stash;
#[cfg(unix)]
pub mod statcache;
#[cfg(unix)]
pub mod status;
pub mod store;
#[cfg(unix)]
pub mod submodule;
#[cfg(unix)]
pub mod switch;
#[cfg(unix)]
pub mod tag;
pub mod trace;
#[cfg(unix)]
pub mod transaction;
#[cfg(unix)]
pub mod undo;
#[cfg(unix)]
pub mod verify;
#[cfg(unix)]
pub mod view_inspect;
#[cfg(unix)]
pub mod watch;
#[cfg(unix)]
pub mod worktree;

#[cfg(unix)]
pub use commit::CommitOptions;

#[cfg(unix)]
pub use refs::{RevisionSet, resolve_revision_oid, resolve_revision_set};

/// Structured details carried by [`Error::PendingTransaction`].
#[derive(Debug)]
pub struct PendingDetails {
    pub message: String,
    pub tx_id: Option<String>,
    pub phase: Option<String>,
    pub before_view: Option<String>,
    pub conflict_state: bool,
}

/// Structured details carried by [`Error::Diverged`].
#[derive(Debug)]
pub struct DivergedDetails {
    pub message: String,
    pub operation_id: String,
    pub expected_view: Option<String>,
    pub restore_view: String,
    pub scopes: Vec<String>,
    pub external_git: bool,
}

/// Structured details carried by [`Error::HorizonReached`].
#[derive(Debug)]
pub struct HorizonDetails {
    pub message: String,
    pub operation_id: String,
    pub restore_view: String,
}

/// Errors returned by the local repository core.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid Git object id: {0}")]
    InvalidOid(String),

    #[error("corrupt Git object: {0}")]
    CorruptObject(String),

    #[error("Git object {0} was not found")]
    ObjectNotFound(object::GitOid),

    #[error("unsupported repository: {0}")]
    UnsupportedRepository(String),

    #[error("corrupt git2 recovery data: {0}")]
    CorruptRecovery(String),

    #[error("{}", .0.message)]
    PendingTransaction(Box<PendingDetails>),

    #[error("{}", .0.message)]
    Diverged(Box<DivergedDetails>),

    #[error("{}", .0.message)]
    HorizonReached(Box<HorizonDetails>),

    #[error("gix error: {0}")]
    Gix(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<git2_kernel::KernelError> for Error {
    fn from(error: git2_kernel::KernelError) -> Self {
        match error {
            git2_kernel::KernelError::Unsupported(msg) => Self::UnsupportedRepository(msg),
            git2_kernel::KernelError::Corrupt(msg) => Self::CorruptRecovery(msg),
        }
    }
}
