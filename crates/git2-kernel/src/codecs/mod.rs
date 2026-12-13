//! Pure, bounded binary codecs for `git2` recovery, transaction, and packed-CAS formats.
//!
//! Every framing primitive and binary record encoder/decoder lives here as the single source
//! of truth for `git2-core`. Framing bounds math is verified with Verus (`#[cfg(verus_keep_ghost)]`),
//! and every decoder and encode/decode round-trip is bounded-model-checked for panic-freedom,
//! overflow-freedom, and canonicality with Kani (`#[cfg(kani)]`).

pub mod framing;
#[cfg(kani)]
mod kani_proofs;
pub mod pack;
pub mod recovery;
pub mod transaction;

use crate::error::{k_corrupt, KernelResult};

/// Fixed 32-byte SHA-256 digest used across recovery records.
pub type Digest32 = [u8; 32];

/// Raw SHA-1 OID byte length.
pub const SHA1_OID_LEN: usize = 20;
/// Raw SHA-256 OID byte length.
pub const SHA256_OID_LEN: usize = 32;
/// Fixed SHA-256 recovery content digest length.
pub const DIGEST_LEN: usize = 32;

/// Git object hash format carried in versioned recovery records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KernelObjectFormat {
    Sha1,
    Sha256,
}

impl KernelObjectFormat {
    #[must_use]
    pub const fn raw_len(self) -> usize {
        match self {
            Self::Sha1 => SHA1_OID_LEN,
            Self::Sha256 => SHA256_OID_LEN,
        }
    }

    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Sha1 => 1,
            Self::Sha256 => 2,
        }
    }

    /// Decode a persisted object-format tag byte.
    ///
    /// # Errors
    ///
    /// Returns [`crate::KernelError::Corrupt`] for unknown codes.
    pub fn from_code(code: u8) -> KernelResult<Self> {
        match code {
            1 => Ok(Self::Sha1),
            2 => Ok(Self::Sha256),
            other => Err(k_corrupt!("unknown Git object format code {other}")),
        }
    }
}

/// Pure representation of a Git object ID (20 bytes for SHA-1, 32 bytes for SHA-256).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KernelOid {
    pub format: KernelObjectFormat,
    pub bytes: [u8; SHA256_OID_LEN],
}

impl KernelOid {
    /// Construct a [`KernelOid`] from raw bytes matching `format`.
    ///
    /// # Errors
    ///
    /// Returns [`crate::KernelError::Corrupt`] if `raw.len() != format.raw_len()`.
    pub fn from_raw(raw: &[u8], format: KernelObjectFormat) -> KernelResult<Self> {
        let len = format.raw_len();
        if raw.len() != len {
            return Err(k_corrupt!(
                "invalid raw object id length {}, expected {len}",
                raw.len()
            ));
        }
        let mut bytes = [0_u8; SHA256_OID_LEN];
        bytes[..len].copy_from_slice(raw);
        Ok(Self { format, bytes })
    }

    /// Return the active raw bytes (20 for SHA-1, 32 for SHA-256).
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.bytes[..self.format.raw_len()]
    }

    /// Return `true` if all active bytes are zero.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.as_slice().iter().all(|&b| b == 0)
    }
}

impl core::cmp::Ord for KernelOid {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.format
            .cmp(&other.format)
            .then_with(|| self.as_slice().cmp(other.as_slice()))
    }
}

impl core::cmp::PartialOrd for KernelOid {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// On-disk Git reference backend stored in view v4+.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelRefStorage {
    Files,
    Reftable,
}

impl KernelRefStorage {
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Files => 0,
            Self::Reftable => 1,
        }
    }

    /// Decode a persisted reference-storage code byte.
    ///
    /// # Errors
    ///
    /// Returns [`crate::KernelError::Corrupt`] for unknown codes.
    pub fn from_code(code: u8) -> KernelResult<Self> {
        match code {
            0 => Ok(Self::Files),
            1 => Ok(Self::Reftable),
            other => Err(k_corrupt!("invalid view reference-storage code {other}")),
        }
    }
}

/// Captured working-copy entry kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KernelFileKind {
    Regular,
    Executable,
    Symlink,
}

impl KernelFileKind {
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Regular => 1,
            Self::Executable => 2,
            Self::Symlink => 3,
        }
    }

    /// Decode a persisted file-kind byte.
    ///
    /// # Errors
    ///
    /// Returns [`crate::KernelError::Corrupt`] for unknown codes.
    pub fn from_code(code: u8) -> KernelResult<Self> {
        match code {
            1 => Ok(Self::Regular),
            2 => Ok(Self::Executable),
            3 => Ok(Self::Symlink),
            _ => Err(k_corrupt!("unknown captured file kind {code}")),
        }
    }
}
