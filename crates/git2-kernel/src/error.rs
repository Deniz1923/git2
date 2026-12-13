//! Pure error types returned by `git2-kernel`.

use alloc::string::String;
use core::fmt;

/// Category of safety or integrity violation detected by `git2-kernel`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelError {
    /// Input violates a repository or safety invariant (e.g. unsafe path, invalid tag name,
    /// policy cap exceeded, invalid state transition).
    Unsupported(String),
    /// Persisted recovery data is corrupt, truncated, non-canonical, or violates bounds.
    Corrupt(String),
}

impl fmt::Display for KernelError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(msg) | Self::Corrupt(msg) => f.write_str(msg),
        }
    }
}

/// Convenience result alias for `git2-kernel` operations.
pub type KernelResult<T> = core::result::Result<T, KernelError>;

/// Construct a [`KernelError::Corrupt`] without forcing CBMC to unwind `core::fmt` under Kani.
#[cfg(not(kani))]
macro_rules! k_corrupt {
    ($($arg:tt)*) => {
        $crate::error::KernelError::Corrupt(::alloc::format!($($arg)*))
    };
}

/// Construct a [`KernelError::Corrupt`] without forcing CBMC to unwind `core::fmt` under Kani.
#[cfg(kani)]
macro_rules! k_corrupt {
    ($($arg:tt)*) => {
        $crate::error::KernelError::Corrupt(::alloc::string::String::new())
    };
}

/// Construct a [`KernelError::Unsupported`] without forcing CBMC to unwind `core::fmt` under Kani.
#[cfg(not(kani))]
macro_rules! k_unsupported {
    ($($arg:tt)*) => {
        $crate::error::KernelError::Unsupported(::alloc::format!($($arg)*))
    };
}

/// Construct a [`KernelError::Unsupported`] without forcing CBMC to unwind `core::fmt` under Kani.
#[cfg(kani)]
macro_rules! k_unsupported {
    ($($arg:tt)*) => {
        $crate::error::KernelError::Unsupported(::alloc::string::String::new())
    };
}

pub(crate) use {k_corrupt, k_unsupported};
