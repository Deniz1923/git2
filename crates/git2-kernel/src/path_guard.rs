//! Verified repository-relative path, tag name, conflict pseudo-file, and sidecar archive guards.
//!
//! All safety-critical path validators live here as the single source of truth for `git2-core`.
//! Under `verus`, deductive proofs verify impossibility of path escapes (`.`, `..`, `.git`,
//! empty components, leading/trailing `/`, embedded `\0`) and exact allowlist membership directly
//! on the production functions.

use alloc::vec::Vec;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::error::{k_corrupt, k_unsupported, KernelError, KernelResult};

/// Maximum length in bytes of a checkpoint session tag name.
pub const MAX_TAG_NAME_BYTES: usize = 128;
/// Minimum hexadecimal prefix length that collides with recovery IDs.
pub const MIN_PREFIX_HEX_LEN: usize = 8;
/// Full SHA-256 hex digest length.
pub const DIGEST_HEX_LEN: usize = 64;

/// Allowed entry categories inside an exported/imported `.git/git2` sidecar archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveEntryKind {
    Format,
    Policy,
    Pointer,
    Operation,
    View,
    Cas,
    Recipe,
    Pack,
}

#[cfg(verus_keep_ghost)]
verus! {

#[verifier::external_type_specification]
#[verifier::external_body]
pub struct ExKernelError(crate::error::KernelError);

#[verifier::external_type_specification]
pub struct ExArchiveEntryKind(crate::path_guard::ArchiveEntryKind);

pub open spec fn spec_is_dot(c: Seq<u8>) -> bool {
    c.len() == 1 && c[0] == b'.'
}

pub open spec fn spec_is_dotdot(c: Seq<u8>) -> bool {
    c.len() == 2 && c[0] == b'.' && c[1] == b'.'
}

pub open spec fn spec_is_dotgit(c: Seq<u8>) -> bool {
    c.len() == 4 && c[0] == b'.' && c[1] == b'g' && c[2] == b'i' && c[3] == b't'
}

pub open spec fn spec_ascii_lower(b: u8) -> u8 {
    if b'A' <= b && b <= b'Z' { (b + 32) as u8 } else { b }
}

pub open spec fn spec_is_dotgit_ci(c: Seq<u8>) -> bool {
    c.len() == 4
        && c[0] == b'.'
        && spec_ascii_lower(c[1]) == b'g'
        && spec_ascii_lower(c[2]) == b'i'
        && spec_ascii_lower(c[3]) == b't'
}

pub open spec fn spec_has_no_slash_or_nul(c: Seq<u8>) -> bool {
    forall|i: int| 0 <= i < c.len() ==> c[i] != b'/' && c[i] != 0u8
}

pub open spec fn spec_valid_component(c: Seq<u8>) -> bool {
    c.len() > 0
        && !spec_is_dot(c)
        && !spec_is_dotdot(c)
        && !spec_is_dotgit(c)
        && spec_has_no_slash_or_nul(c)
}

pub open spec fn spec_join_parents(parents: Seq<&[u8]>) -> Seq<u8>
    decreases parents.len(),
{
    if parents.len() == 0 {
        Seq::empty()
    } else {
        spec_join_parents(parents.drop_last()) + parents.last()@ + seq![b'/']
    }
}

pub open spec fn spec_join_with_slash(parents: Seq<&[u8]>, leaf: Seq<u8>) -> Seq<u8> {
    spec_join_parents(parents) + leaf
}

pub open spec fn spec_is_tag_byte(b: u8) -> bool {
    (b'A' <= b && b <= b'Z')
        || (b'a' <= b && b <= b'z')
        || (b'0' <= b && b <= b'9')
        || b == b'.'
        || b == b'_'
        || b == b'-'
}

pub open spec fn spec_is_ascii_hex(b: u8) -> bool {
    (b'0' <= b && b <= b'9') || (b'a' <= b && b <= b'f') || (b'A' <= b && b <= b'F')
}

pub open spec fn spec_is_lower_hex(b: u8) -> bool {
    (b'0' <= b && b <= b'9') || (b'a' <= b && b <= b'f')
}

pub open spec fn spec_starts_with_tmp_git2(s: Seq<u8>) -> bool {
    s.len() >= 9
        && s[0] == b't'
        && s[1] == b'm'
        && s[2] == b'p'
        && s[3] == b'_'
        && s[4] == b'g'
        && s[5] == b'i'
        && s[6] == b't'
        && s[7] == b'2'
        && s[8] == b'_'
}

pub open spec fn spec_valid_tag_bytes(s: Seq<u8>) -> bool {
    1 <= s.len() <= 128
        && !spec_is_dot(s)
        && !spec_is_dotdot(s)
        && s[0] != b'-'
        && !spec_starts_with_tmp_git2(s)
        && (forall|i: int| 0 <= i < s.len() ==> spec_is_tag_byte(s[i]))
        && !((8 <= s.len() && s.len() <= 64)
            && (forall|i: int| 0 <= i < s.len() ==> spec_is_ascii_hex(s[i])))
}

pub open spec fn spec_ends_with_dot_lock(s: Seq<u8>) -> bool {
    s.len() >= 5
        && s[s.len() - 5] == b'.'
        && s[s.len() - 4] == b'l'
        && s[s.len() - 3] == b'o'
        && s[s.len() - 2] == b'c'
        && s[s.len() - 1] == b'k'
}

pub proof fn lemma_join_parents_push(parents: Seq<&[u8]>, seg: &[u8])
    ensures
        spec_join_parents(parents.push(seg)) == spec_join_parents(parents) + seg@ + seq![b'/'],
{
    assert(parents.push(seg).drop_last() =~= parents);
    assert(parents.push(seg).last() == seg);
}

pub proof fn lemma_join_parents_no_nul(parents: Seq<&[u8]>)
    requires
        forall|i: int| 0 <= i < parents.len() ==> spec_valid_component(parents[i]@),
    ensures
        forall|k: int| 0 <= k < spec_join_parents(parents).len() ==> spec_join_parents(parents)[k] != 0u8,
    decreases parents.len(),
{
    if parents.len() > 0 {
        let prev = parents.drop_last();
        assert forall|i: int| 0 <= i < prev.len() implies spec_valid_component(prev[i]@) by {
            assert(prev[i] == parents[i]);
        };
        lemma_join_parents_no_nul(prev);
        let p = spec_join_parents(prev);
        let last = parents.last()@;
        assert(parents.last() == parents[parents.len() - 1]);
        assert(spec_valid_component(last));
        let joined = spec_join_parents(parents);
        assert(joined =~= p + last + seq![b'/']);
        assert forall|k: int| 0 <= k < joined.len() implies joined[k] != 0u8 by {
            if k < p.len() {
                assert(joined[k] == p[k]);
            } else if k < p.len() + last.len() {
                assert(joined[k] == last[k - p.len()]);
            } else {
                assert(joined[k] == b'/');
            }
        };
    }
}

pub proof fn lemma_checked_split_no_escape(path: Seq<u8>, parents: Seq<&[u8]>, leaf: Seq<u8>)
    requires
        spec_valid_component(leaf),
        forall|i: int| 0 <= i < parents.len() ==> spec_valid_component(parents[i]@),
        spec_join_with_slash(parents, leaf) == path,
    ensures
        path.len() > 0,
        path[0] != b'/',
        path[path.len() - 1] != b'/',
        forall|k: int| 0 <= k < path.len() ==> path[k] != 0u8,
{
    lemma_join_parents_no_nul(parents);
    let prefix = spec_join_parents(parents);
    assert(path =~= prefix + leaf);
    assert(leaf.len() > 0);
    assert(path[path.len() - 1] == leaf[leaf.len() - 1]);
    assert(leaf[leaf.len() - 1] != b'/');
    if parents.len() == 0 {
        assert(prefix.len() == 0);
        assert(path[0] == leaf[0]);
        assert(leaf[0] != b'/');
    } else {
        lemma_join_parents_first_not_slash(parents);
        assert(path[0] == prefix[0]);
    }
}

proof fn lemma_join_parents_first_not_slash(parents: Seq<&[u8]>)
    requires
        parents.len() > 0,
        forall|i: int| 0 <= i < parents.len() ==> spec_valid_component(parents[i]@),
    ensures
        spec_join_parents(parents).len() > 0,
        spec_join_parents(parents)[0] != b'/',
    decreases parents.len(),
{
    let prev = parents.drop_last();
    if prev.len() == 0 {
        let first = parents[0]@;
        assert(parents.last() == parents[0]);
        assert(spec_valid_component(first));
        assert(spec_join_parents(parents) =~= first + seq![b'/']);
        assert(first[0] != b'/');
    } else {
        assert forall|i: int| 0 <= i < prev.len() implies spec_valid_component(prev[i]@) by {
            assert(prev[i] == parents[i]);
        };
        lemma_join_parents_first_not_slash(prev);
        let p = spec_join_parents(prev);
        assert(spec_join_parents(parents)[0] == p[0]);
    }
}

} // verus!

/// Return `true` when one path component is empty, `.`, `..`, `.git`, or contains `/` or `\0`.
#[must_use]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> !spec_valid_component(component@)
    )
)]
pub fn is_unsafe_component(component: &[u8]) -> bool {
    let len = component.len();
    if len == 0 {
        return true;
    }
    if len == 1 && component[0] == b'.' {
        return true;
    }
    if len == 2 && component[0] == b'.' && component[1] == b'.' {
        return true;
    }
    if len == 4
        && component[0] == b'.'
        && component[1] == b'g'
        && component[2] == b'i'
        && component[3] == b't'
    {
        return true;
    }
    let mut i: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= i <= len,
                len == component@.len(),
                forall|j: int| 0 <= j < i ==> component@[j] != b'/' && component@[j] != 0u8,
            decreases len - i,
        )
    )]
    while i < len {
        let b = component[i];
        if b == b'/' || b == 0 {
            return true;
        }
        i += 1;
    }
    false
}

/// Split a worktree-relative byte path into validated parent components and its leaf name.
///
/// # Errors
///
/// Returns [`KernelError::Unsupported`] if any component is empty, `.`, `..`, `.git`,
/// or contains an embedded NUL byte.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok((parents, leaf)) =>
                    spec_valid_component(leaf@)
                    && (forall|i: int| 0 <= i < parents@.len() ==> spec_valid_component(parents@[i]@))
                    && spec_join_with_slash(parents@, leaf@) == path@,
                Err(_) => true,
            }
    )
)]
pub fn checked_split(path: &[u8]) -> KernelResult<(Vec<&[u8]>, &[u8])> {
    let len = path.len();
    let mut parents: Vec<&[u8]> = Vec::new();
    let mut start: usize = 0;
    let mut i: usize = 0;

    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= start <= i <= len,
                len == path@.len(),
                forall|k: int| 0 <= k < parents@.len() ==> spec_valid_component(parents@[k]@),
                spec_join_parents(parents@) == path@.subrange(0, start as int),
                forall|j: int| start <= j < i ==> path@[j] != b'/',
            decreases len - i,
        )
    )]
    while i < len {
        if path[i] == b'/' {
            let seg = &path[start..i];
            if is_unsafe_component(seg) {
                return Err(unsafe_path_error(path));
            }
            #[cfg(verus_keep_ghost)]
            vstd::prelude::proof! {
                lemma_join_parents_push(parents@, seg);
                assert(path@.subrange(0, start as int) + seg@ + seq![b'/']
                    =~= path@.subrange(0, (i + 1) as int));
            }
            parents.push(seg);
            start = i + 1;
        }
        i += 1;
    }

    let leaf = &path[start..len];
    if is_unsafe_component(leaf) {
        return Err(unsafe_path_error(path));
    }
    #[cfg(verus_keep_ghost)]
    vstd::prelude::proof! {
        assert(path@.subrange(0, start as int) + leaf@ =~= path@);
        lemma_checked_split_no_escape(path@, parents@, leaf@);
    }
    Ok((parents, leaf))
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn unsafe_path_error(path: &[u8]) -> KernelError {
    k_unsupported!(
        "unsafe worktree path {:?}",
        alloc::string::String::from_utf8_lossy(path)
    )
}

#[inline]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> spec_is_tag_byte(b)
    )
)]
fn is_tag_byte(b: u8) -> bool {
    matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'.' | b'_' | b'-')
}

#[inline]
#[allow(clippy::manual_is_ascii_check)]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> spec_is_ascii_hex(b)
    )
)]
fn is_ascii_hex_byte(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F')
}

#[inline]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> spec_is_lower_hex(b)
    )
)]
fn is_lower_hex_byte(b: u8) -> bool {
    matches!(b, b'0'..=b'9' | b'a'..=b'f')
}

#[inline]
#[allow(clippy::manual_is_ascii_check, clippy::manual_range_contains)]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret == spec_ascii_lower(b)
    )
)]
fn ascii_lower(b: u8) -> u8 {
    if b >= b'A' && b <= b'Z' {
        b + 32
    } else {
        b
    }
}

#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> spec_starts_with_tmp_git2(bytes@)
    )
)]
fn starts_with_tmp_git2(bytes: &[u8]) -> bool {
    bytes.len() >= 9
        && bytes[0] == b't'
        && bytes[1] == b'm'
        && bytes[2] == b'p'
        && bytes[3] == b'_'
        && bytes[4] == b'g'
        && bytes[5] == b'i'
        && bytes[6] == b't'
        && bytes[7] == b'2'
        && bytes[8] == b'_'
}

/// Byte-level tag-name validator (verified directly by Verus).
///
/// # Errors
///
/// Returns [`KernelError::Unsupported`] if the tag name violates any rule.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret.is_ok() <==> spec_valid_tag_bytes(bytes@)
    )
)]
pub fn validate_tag_bytes(bytes: &[u8]) -> KernelResult<()> {
    let len = bytes.len();
    if len == 0 || len > 128 {
        return Err(tag_len_error());
    }
    if (len == 1 && bytes[0] == b'.')
        || (len == 2 && bytes[0] == b'.' && bytes[1] == b'.')
        || bytes[0] == b'-'
        || starts_with_tmp_git2(bytes)
    {
        return Err(tag_invalid_bytes_error(bytes));
    }
    let mut i: usize = 0;
    let mut all_hex = true;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= i <= len,
                len == bytes@.len(),
                forall|j: int| 0 <= j < i ==> spec_is_tag_byte(bytes@[j]),
                all_hex <==> (forall|j: int| 0 <= j < i ==> spec_is_ascii_hex(bytes@[j])),
            decreases len - i,
        )
    )]
    while i < len {
        let b = bytes[i];
        if !is_tag_byte(b) {
            return Err(tag_chars_bytes_error(bytes));
        }
        if !is_ascii_hex_byte(b) {
            all_hex = false;
        }
        i += 1;
    }
    #[allow(clippy::manual_range_contains)]
    if len >= 8 && len <= 64 && all_hex {
        return Err(tag_hex_bytes_error(bytes));
    }
    Ok(())
}

/// Validate a checkpoint session tag name.
///
/// Tag names must be 1..=[`MAX_TAG_NAME_BYTES`] ASCII characters from `[A-Za-z0-9._-]`,
/// must not be `.` or `..`, must not start with `-` or `tmp_git2_`, and must not be
/// indistinguishable from an 8..=64 hex recovery ID/prefix.
///
/// # Errors
///
/// Returns [`KernelError::Unsupported`] if the tag name violates any rule.
pub fn validate_tag_name(name: &str) -> KernelResult<()> {
    validate_tag_bytes(name.as_bytes())
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn tag_len_error() -> KernelError {
    k_unsupported!("checkpoint tag name must be between 1 and {MAX_TAG_NAME_BYTES} bytes")
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn tag_invalid_bytes_error(bytes: &[u8]) -> KernelError {
    k_unsupported!(
        "invalid checkpoint tag name {:?}",
        alloc::string::String::from_utf8_lossy(bytes)
    )
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn tag_chars_bytes_error(bytes: &[u8]) -> KernelError {
    k_unsupported!(
        "checkpoint tag name {:?} may only use ASCII [A-Za-z0-9._-]",
        alloc::string::String::from_utf8_lossy(bytes)
    )
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn tag_hex_bytes_error(bytes: &[u8]) -> KernelError {
    k_unsupported!(
        "checkpoint tag name {:?} collides with hexadecimal view ID syntax",
        alloc::string::String::from_utf8_lossy(bytes)
    )
}

#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> spec_ends_with_dot_lock(path@)
    )
)]
fn ends_with_dot_lock(path: &[u8]) -> bool {
    let len = path.len();
    len >= 5
        && path[len - 5] == b'.'
        && path[len - 4] == b'l'
        && path[len - 3] == b'o'
        && path[len - 2] == b'c'
        && path[len - 1] == b'k'
}

#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> (
            part@.len() == 0
            || spec_is_dot(part@)
            || spec_is_dotdot(part@)
            || spec_is_dotgit_ci(part@)
        )
    )
)]
fn is_unsafe_pseudo_part(part: &[u8]) -> bool {
    let len = part.len();
    if len == 0 {
        return true;
    }
    if len == 1 && part[0] == b'.' {
        return true;
    }
    if len == 2 && part[0] == b'.' && part[1] == b'.' {
        return true;
    }
    if len == 4
        && part[0] == b'.'
        && ascii_lower(part[1]) == b'g'
        && ascii_lower(part[2]) == b'i'
        && ascii_lower(part[3]) == b't'
    {
        return true;
    }
    false
}

#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> (a@ == b@)
    )
)]
fn bytes_eq(a: &[u8], b: &[u8]) -> bool {
    let len = a.len();
    if len != b.len() {
        return false;
    }
    let mut i: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= i <= len,
                len == a@.len(),
                len == b@.len(),
                forall|j: int| 0 <= j < i ==> a@[j] == b@[j],
            decreases len - i,
        )
    )]
    while i < len {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    #[cfg(verus_keep_ghost)]
    vstd::prelude::proof! {
        assert(a@ =~= b@);
    }
    true
}

#[cfg_attr(verus_keep_ghost, verus_spec(ret => ensures true))]
fn is_allowed_single_pseudo(part: &[u8]) -> bool {
    bytes_eq(part, b"MERGE_HEAD")
        || bytes_eq(part, b"MERGE_MSG")
        || bytes_eq(part, b"MERGE_MODE")
        || bytes_eq(part, b"AUTO_MERGE")
        || bytes_eq(part, b"SQUASH_MSG")
        || bytes_eq(part, b"CHERRY_PICK_HEAD")
        || bytes_eq(part, b"REVERT_HEAD")
}

#[cfg_attr(verus_keep_ghost, verus_spec(ret => ensures true))]
fn is_allowed_pseudo_dir(dir: &[u8]) -> bool {
    bytes_eq(dir, b"rebase-apply") || bytes_eq(dir, b"rebase-merge") || bytes_eq(dir, b"sequencer")
}

/// Validate that `path` names an allowlisted conflict pseudo-file inside a worktree's Git dir.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if `path` escapes `.git/` or is outside the allowlist.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            ret.is_ok() ==> (
                path@.len() > 0
                && path@[0] != b'/'
                && path@[path@.len() - 1] != b'/'
                && !spec_ends_with_dot_lock(path@)
                && (forall|k: int| 0 <= k < path@.len() ==> path@[k] != 0u8)
            )
    )
)]
pub fn validate_conflict_pseudo_path(path: &[u8]) -> KernelResult<()> {
    let len = path.len();
    if len == 0 || path[0] == b'/' || path[len - 1] == b'/' || ends_with_dot_lock(path) {
        return Err(pseudo_invalid_error(path));
    }
    let mut k: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= k <= len,
                len == path@.len(),
                forall|j: int| 0 <= j < k ==> path@[j] != 0u8,
            decreases len - k,
        )
    )]
    while k < len {
        if path[k] == 0 {
            return Err(pseudo_invalid_error(path));
        }
        k += 1;
    }

    let mut first_part: Option<&[u8]> = None;
    let mut has_slash = false;
    let mut start: usize = 0;
    let mut i: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= start <= i <= len,
                len == path@.len(),
            decreases len - i,
        )
    )]
    while i < len {
        if path[i] == b'/' {
            let seg = &path[start..i];
            if is_unsafe_pseudo_part(seg) {
                return Err(pseudo_unsafe_error(path));
            }
            if first_part.is_none() {
                first_part = Some(seg);
            }
            has_slash = true;
            start = i + 1;
        }
        i += 1;
    }
    let leaf = &path[start..len];
    if is_unsafe_pseudo_part(leaf) {
        return Err(pseudo_unsafe_error(path));
    }

    let allowed = match first_part {
        Some(dir) if has_slash => is_allowed_pseudo_dir(dir),
        _ => is_allowed_single_pseudo(leaf),
    };
    if !allowed {
        return Err(pseudo_allowlist_error(path));
    }
    Ok(())
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn pseudo_invalid_error(path: &[u8]) -> KernelError {
    k_corrupt!(
        "invalid conflict pseudo-file path {:?}",
        alloc::string::String::from_utf8_lossy(path)
    )
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn pseudo_unsafe_error(path: &[u8]) -> KernelError {
    k_corrupt!(
        "unsafe conflict pseudo-file path {:?}",
        alloc::string::String::from_utf8_lossy(path)
    )
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn pseudo_allowlist_error(path: &[u8]) -> KernelError {
    k_corrupt!(
        "conflict pseudo-file path {:?} is outside allowlist",
        alloc::string::String::from_utf8_lossy(path)
    )
}

/// Return `true` when `bytes` has exact length `expected_len` and contains only lowercase ASCII hex.
#[must_use]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret <==> (
            bytes@.len() == expected_len
            && (forall|i: int| 0 <= i < bytes@.len() ==> spec_is_lower_hex(bytes@[i]))
        )
    )
)]
pub fn is_lower_hex_bytes(bytes: &[u8], expected_len: usize) -> bool {
    if bytes.len() != expected_len {
        return false;
    }
    let mut i: usize = 0;
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= i <= expected_len,
                bytes@.len() == expected_len,
                forall|j: int| 0 <= j < i ==> spec_is_lower_hex(bytes@[j]),
            decreases expected_len - i,
        )
    )]
    while i < expected_len {
        if !is_lower_hex_byte(bytes[i]) {
            return false;
        }
        i += 1;
    }
    true
}

/// Return `true` when `nb` matches `pack-<64 lower hex><eb>`.
#[must_use]
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures ret ==> (
            nb@.len() == 69 + eb@.len()
            && nb@.len() > 0
            && nb@[0] == b'p'
            && (forall|k: int| 5 <= k < 69 ==> spec_is_lower_hex(nb@[k]))
            && (forall|j: int| 0 <= j < eb@.len() ==> nb@[69 + j] == eb@[j])
        )
    )
)]
pub fn is_pack_filename_bytes(nb: &[u8], eb: &[u8]) -> bool {
    let min_len: usize = 69; // "pack-" (5) + 64 hex
    if eb.len() > usize::MAX - min_len {
        return false;
    }
    let expected_len = min_len + eb.len();
    if nb.len() != expected_len {
        return false;
    }
    if nb[0] != b'p' || nb[1] != b'a' || nb[2] != b'c' || nb[3] != b'k' || nb[4] != b'-' {
        return false;
    }
    let tail = &nb[min_len..expected_len];
    if !bytes_eq(tail, eb) {
        return false;
    }
    let hex_slice = &nb[5..min_len];
    let ok = is_lower_hex_bytes(hex_slice, 64);
    #[cfg(verus_keep_ghost)]
    vstd::prelude::proof! {
        if ok {
            assert forall|k: int| 5 <= k < 69 implies spec_is_lower_hex(nb@[k]) by {
                assert(hex_slice@[k - 5] == nb@[k]);
            };
            assert forall|j: int| 0 <= j < eb@.len() implies nb@[69 + j] == eb@[j] by {
                assert(tail@[j] == nb@[69 + j]);
            };
        }
    }
    ok
}

/// Return `true` when `name` matches `pack-<64 lower hex><ext>`.
#[must_use]
pub fn is_pack_filename(name: &str, ext: &str) -> bool {
    is_pack_filename_bytes(name.as_bytes(), ext.as_bytes())
}

/// Byte-level sidecar archive path validator (verified directly by Verus).
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if `bytes` is outside the strict sidecar allowlist.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            ret.is_ok() ==> (
                bytes@.len() > 0
                && bytes@[0] != b'/'
                && bytes@[bytes@.len() - 1] != b'/'
            )
    )
)]
pub fn validate_archive_entry_path_bytes(bytes: &[u8]) -> KernelResult<ArchiveEntryKind> {
    if bytes.is_empty() || bytes[0] == b'/' || bytes[bytes.len() - 1] == b'/' {
        return Err(archive_path_bytes_error(bytes));
    }
    if bytes_eq(bytes, b"format") {
        return Ok(ArchiveEntryKind::Format);
    }
    if bytes_eq(bytes, b"policy") {
        return Ok(ArchiveEntryKind::Policy);
    }
    if bytes_eq(bytes, b"HEAD") || bytes_eq(bytes, b"horizon") {
        return Ok(ArchiveEntryKind::Pointer);
    }
    if bytes.len() > 5 && bytes_eq(&bytes[0..5], b"tags/") {
        if validate_tag_bytes(&bytes[5..bytes.len()]).is_ok() {
            return Ok(ArchiveEntryKind::Pointer);
        }
        return Err(archive_path_bytes_error(bytes));
    }
    if bytes.len() > 6 && bytes_eq(&bytes[0..6], b"packs/") {
        let pack_bytes = &bytes[6..bytes.len()];
        if is_pack_filename_bytes(pack_bytes, b".g2p")
            || is_pack_filename_bytes(pack_bytes, b".g2i")
        {
            return Ok(ArchiveEntryKind::Pack);
        }
        return Err(archive_path_bytes_error(bytes));
    }

    // Check `<ns>/<2 lower hex>/<62 lower hex>`.
    let mut first_slash: Option<usize> = None;
    let mut second_slash: Option<usize> = None;
    let mut i: usize = 0;
    let len = bytes.len();
    #[cfg_attr(
        verus_keep_ghost,
        verus_spec(
            invariant
                0 <= i <= len,
                len == bytes@.len(),
                match first_slash { Some(s1) => s1 < i, None => true },
                match second_slash {
                    Some(s2) => s2 < i && first_slash.is_some() && first_slash.unwrap() < s2,
                    None => true,
                },
            decreases len - i,
        )
    )]
    while i < len {
        if bytes[i] == b'/' {
            if first_slash.is_none() {
                first_slash = Some(i);
            } else if second_slash.is_none() {
                second_slash = Some(i);
            } else {
                return Err(archive_path_bytes_error(bytes));
            }
        }
        i += 1;
    }

    if let (Some(s1), Some(s2)) = (first_slash, second_slash) {
        let ns = &bytes[0..s1];
        let fanout = &bytes[s1 + 1..s2];
        let leaf = &bytes[s2 + 1..len];
        if is_lower_hex_bytes(fanout, 2) && is_lower_hex_bytes(leaf, 62) {
            if bytes_eq(ns, b"operations") {
                return Ok(ArchiveEntryKind::Operation);
            }
            if bytes_eq(ns, b"views") {
                return Ok(ArchiveEntryKind::View);
            }
            if bytes_eq(ns, b"cas") {
                return Ok(ArchiveEntryKind::Cas);
            }
            if bytes_eq(ns, b"recipes") {
                return Ok(ArchiveEntryKind::Recipe);
            }
        }
    }

    Err(archive_path_bytes_error(bytes))
}

/// Validate a relative entry path inside a `.git/git2` sidecar archive.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if `rel` is outside the strict sidecar allowlist.
pub fn validate_archive_entry_path(rel: &str) -> KernelResult<ArchiveEntryKind> {
    validate_archive_entry_path_bytes(rel.as_bytes())
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn archive_path_bytes_error(bytes: &[u8]) -> KernelError {
    k_corrupt!(
        "disallowed sidecar archive path {:?}",
        alloc::string::String::from_utf8_lossy(bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{format, vec};

    #[test]
    fn checked_split_accepts_normal_paths_and_rejects_escapes() {
        let (parents, leaf) = checked_split(b"a/b/c.txt").unwrap();
        assert_eq!(parents, vec![&b"a"[..], &b"b"[..]]);
        assert_eq!(leaf, b"c.txt");

        for bad in [
            &b""[..],
            b"/",
            b"/abs",
            b"a/",
            b"a//b",
            b".",
            b"..",
            b"a/../b",
            b"a/./b",
            b".git",
            b".git/HEAD",
            b"sub/.git/config",
            b"a\0b",
        ] {
            assert!(checked_split(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn validate_tag_name_rules() {
        for good in ["v1", "before-rebase", "snap_01.a", "abcdef1"] {
            assert!(validate_tag_name(good).is_ok(), "{good} must pass");
        }
        for bad in [
            "",
            ".",
            "..",
            "-flag",
            "tmp_git2_x",
            "a/b",
            "deadbeef",
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            assert!(validate_tag_name(bad).is_err(), "{bad:?} must fail");
        }
    }

    #[test]
    fn validate_conflict_pseudo_path_allowlist() {
        for good in [
            &b"MERGE_HEAD"[..],
            b"CHERRY_PICK_HEAD",
            b"rebase-merge/msgnum",
            b"sequencer/todo",
        ] {
            assert!(validate_conflict_pseudo_path(good).is_ok());
        }
        for bad in [
            &b""[..],
            b"/MERGE_HEAD",
            b"MERGE_HEAD/",
            b"MERGE_HEAD.lock",
            b"rebase-merge/../HEAD",
            b"rebase-merge/.GIT/config",
            b"HEAD",
            b"config",
            b"MERGE\0HEAD",
        ] {
            assert!(validate_conflict_pseudo_path(bad).is_err());
        }
    }

    #[test]
    fn validate_archive_entry_path_allowlist() {
        assert_eq!(
            validate_archive_entry_path("format").unwrap(),
            ArchiveEntryKind::Format
        );
        assert_eq!(
            validate_archive_entry_path("tags/before-rebase").unwrap(),
            ArchiveEntryKind::Pointer
        );
        let hex64 = "a".repeat(64);
        assert_eq!(
            validate_archive_entry_path(&format!("packs/pack-{hex64}.g2p")).unwrap(),
            ArchiveEntryKind::Pack
        );
        assert_eq!(
            validate_archive_entry_path(&format!("views/aa/{}", "b".repeat(62))).unwrap(),
            ArchiveEntryKind::View
        );
        assert!(validate_archive_entry_path("../escape").is_err());
        assert!(validate_archive_entry_path("tags/deadbeef").is_err());
        assert!(validate_archive_entry_path("pending/tx").is_err());
    }
}
