//! Parsing, validation, and canonical formatting for Git shallow boundary files.
//!
//! Git stores shallow commit grafts in `<common_dir>/shallow` as newline-terminated
//! lowercase hexadecimal object IDs. Recovery views record those sorted OIDs so object
//! retention stops cleanly at shallow grafts and transactional restores can recreate
//! `<common_dir>/shallow` byte-for-byte.

use std::collections::BTreeSet;
use std::path::Path;

use crate::object::{Commit, GitOid, ObjectFormat};
use crate::paths::CheckedRoot;
use crate::recovery::MAX_FIELD_BYTES;
use crate::{Error, Result};

/// Parse and validate `<common_dir>/shallow` bytes, returning strictly ascending OIDs.
///
/// An empty byte slice parses to an empty vector. Non-empty inputs must end with a
/// single trailing `\n`, contain no blank lines or zero OIDs, match `format`'s exact
/// hex width, and contain no duplicate OIDs.
///
/// # Errors
///
/// Returns [`Error::CorruptObject`] if any line is malformed, duplicated, zero, or
/// uses the wrong object-format width.
pub fn parse_shallow_bytes(bytes: &[u8], format: ObjectFormat) -> Result<Vec<GitOid>> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let Some(body) = bytes.strip_suffix(b"\n") else {
        return Err(Error::CorruptObject(
            "shallow file is missing trailing newline".to_owned(),
        ));
    };
    let mut oids = Vec::new();
    for line in body.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            return Err(Error::CorruptObject(
                "shallow file contains an empty line".to_owned(),
            ));
        }
        let oid = GitOid::from_hex_for(line, format)
            .map_err(|error| Error::CorruptObject(format!("invalid shallow OID: {error}")))?;
        if oid.is_zero() {
            return Err(Error::CorruptObject(
                "shallow file contains an all-zero object ID".to_owned(),
            ));
        }
        oids.push(oid);
    }
    oids.sort_unstable();
    for pair in oids.windows(2) {
        if pair[0] == pair[1] {
            return Err(Error::CorruptObject(format!(
                "shallow file contains duplicate object ID {}",
                pair[0]
            )));
        }
    }
    Ok(oids)
}

/// Format a set of shallow graft OIDs into canonical sorted `<common_dir>/shallow` bytes.
#[must_use]
pub fn format_shallow_bytes(oids: &[GitOid]) -> Vec<u8> {
    let mut sorted = oids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut out = Vec::new();
    for oid in sorted {
        out.extend_from_slice(oid.to_hex().as_bytes());
        out.push(b'\n');
    }
    out
}

/// Read and validate `<common_dir>/shallow` without following symlinks.
///
/// Returns `Ok(None)` when `<common_dir>/shallow` does not exist.
///
/// # Errors
///
/// Returns an error if `<common_dir>/shallow` is a symlink, exceeds field size bounds,
/// cannot be read, or fails shallow-file validation.
pub fn read_shallow_file(
    common_dir: &Path,
    format: ObjectFormat,
) -> Result<Option<(Vec<u8>, Vec<GitOid>)>> {
    let root = CheckedRoot::open(common_dir)?;
    let Some(bytes) = root.read_file_raw(b"shallow", MAX_FIELD_BYTES as u64)? else {
        return Ok(None);
    };
    let oids = parse_shallow_bytes(&bytes, format)?;
    Ok(Some((bytes, oids)))
}

/// Read `<common_dir>/shallow` into a `BTreeSet` for fast graft lookup (empty if absent).
///
/// # Errors
///
/// Returns an error if `<common_dir>/shallow` is unsafe or malformed.
pub(crate) fn read_shallow_set(
    common_dir: &Path,
    format: ObjectFormat,
) -> Result<BTreeSet<GitOid>> {
    let Some((_, oids)) = read_shallow_file(common_dir, format)? else {
        return Ok(BTreeSet::new());
    };
    Ok(oids.into_iter().collect())
}

/// Return the effective parents of `commit`, stopping at any OID present in `shallow`.
#[must_use]
pub(crate) fn effective_parents<'a>(
    oid: GitOid,
    commit: &'a Commit,
    shallow: &BTreeSet<GitOid>,
) -> &'a [GitOid] {
    if shallow.contains(&oid) {
        &[]
    } else {
        &commit.parents
    }
}
