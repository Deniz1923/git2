//! Bounded binary framing primitives (checked arithmetic and panic-free slice slicing).

use alloc::vec::Vec;
use core::mem::size_of;

#[cfg(verus_keep_ghost)]
use vstd::prelude::*;

use crate::error::{k_corrupt, KernelError, KernelResult};

/// Safety cap on any declared record count.
pub const MAX_RECORDS: usize = 10_000_000;
/// Largest single byte field inside a recovery record.
pub const MAX_FIELD_BYTES: usize = 16 * 1024 * 1024;
/// Largest whole view or plan record.
pub const MAX_VIEW_BYTES: usize = 64 * 1024 * 1024;
/// Largest whole operation or control record.
pub const MAX_OPERATION_BYTES: usize = 1024 * 1024;
/// Largest single content-addressed payload (1 GiB).
pub const MAX_CAS_BYTES: usize = 1024 * 1024 * 1024;

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn overflow_error() -> KernelError {
    KernelError::Corrupt("the encoded record size overflows".into())
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn field_limit_error(len: usize, noun: &str) -> KernelError {
    k_corrupt!("the {noun} field is {len} bytes, above the {MAX_FIELD_BYTES} byte field limit")
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn count_overflow_error(noun: &str) -> KernelError {
    k_corrupt!("the {noun} count overflows the record size")
}

#[cfg_attr(verus_keep_ghost, verifier::external_body)]
fn count_remaining_error(
    count: usize,
    required: usize,
    remaining: usize,
    noun: &str,
) -> KernelError {
    k_corrupt!("the {noun} count {count} needs {required} bytes but only {remaining} remain")
}

/// Add two encoded sizes, refusing overflow before allocation.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if `total + addend` overflows `usize`.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok(sum) => sum as int == total as int + addend as int,
                Err(_) => total as int + addend as int > usize::MAX as int,
            }
    )
)]
pub fn add_sizes(total: usize, addend: usize) -> KernelResult<usize> {
    if addend > usize::MAX - total {
        Err(overflow_error())
    } else {
        Ok(total + addend)
    }
}

/// Validate one field's byte length against [`MAX_FIELD_BYTES`].
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if `len > MAX_FIELD_BYTES`.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok(v) => v == len && v <= 16_777_216,
                Err(_) => len > 16_777_216,
            }
    )
)]
pub fn checked_field(len: usize, noun: &str) -> KernelResult<usize> {
    if len > 16_777_216 {
        return Err(field_limit_error(len, noun));
    }
    Ok(len)
}

/// Refuse a declared count whose minimum encoding cannot fit in `remaining` bytes.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if `count * entry_bytes` overflows or exceeds `remaining`.
#[cfg_attr(
    verus_keep_ghost,
    verus_spec(ret =>
        ensures
            match ret {
                Ok(()) => (count as int) * (entry_bytes as int) <= remaining as int,
                Err(_) => (count as int) * (entry_bytes as int) > remaining as int,
            }
    )
)]
pub fn check_count(
    count: usize,
    entry_bytes: usize,
    remaining: usize,
    noun: &str,
) -> KernelResult<()> {
    if entry_bytes == 0 {
        #[cfg(verus_keep_ghost)]
        vstd::prelude::proof! {
            assert((count as int) * (entry_bytes as int) == 0) by (nonlinear_arith)
                requires entry_bytes == 0;
        }
        return Ok(());
    }
    if count > usize::MAX / entry_bytes {
        #[cfg(verus_keep_ghost)]
        vstd::prelude::proof! {
            assert((count as int) * (entry_bytes as int) > remaining as int) by (nonlinear_arith)
                requires
                    entry_bytes > 0,
                    count > usize::MAX / entry_bytes,
                    remaining <= usize::MAX;
        }
        return Err(count_overflow_error(noun));
    }
    #[cfg(verus_keep_ghost)]
    vstd::prelude::proof! {
        assert((count as int) * (entry_bytes as int) <= usize::MAX as int) by (nonlinear_arith)
            requires
                entry_bytes > 0,
                count <= usize::MAX / entry_bytes;
    }
    let required = count * entry_bytes;
    if required > remaining {
        return Err(count_remaining_error(count, required, remaining, noun));
    }
    Ok(())
}

/// Append a little-endian `u64` count to `output`.
pub fn write_count(output: &mut Vec<u8>, count: usize) {
    output.extend_from_slice(&(count as u64).to_le_bytes());
}

/// Append a length-prefixed byte slice to `output`.
pub fn write_bytes(output: &mut Vec<u8>, bytes: &[u8]) {
    output.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    output.extend_from_slice(bytes);
}

/// Read a little-endian `u64` count bounded by [`MAX_RECORDS`].
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on truncation, platform overflow, or exceeding `MAX_RECORDS`.
pub fn read_count(input: &mut &[u8]) -> KernelResult<usize> {
    let count = read_u64(input)?;
    let count = usize::try_from(count)
        .map_err(|_| KernelError::Corrupt("record count does not fit this platform".into()))?;
    if count > MAX_RECORDS {
        return Err(k_corrupt!("record count {count} exceeds safety limit"));
    }
    Ok(count)
}

/// Read a length-prefixed byte field bounded by [`MAX_FIELD_BYTES`].
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on truncation or length exceeding `MAX_FIELD_BYTES`.
pub fn read_bytes(input: &mut &[u8]) -> KernelResult<Vec<u8>> {
    let length = read_u64(input)?;
    let length = usize::try_from(length)
        .map_err(|_| KernelError::Corrupt("field length does not fit this platform".into()))?;
    if length > MAX_FIELD_BYTES {
        return Err(k_corrupt!("field length {length} exceeds safety limit"));
    }
    Ok(take_required(input, length, "byte field")?.to_vec())
}

/// Read a little-endian `u64`.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on truncation.
pub fn read_u64(input: &mut &[u8]) -> KernelResult<u64> {
    let bytes = take_required(input, size_of::<u64>(), "integer")?;
    let mut value = [0_u8; size_of::<u64>()];
    value.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(value))
}

/// Read a little-endian `u32`.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on truncation.
pub fn read_u32(input: &mut &[u8], noun: &str) -> KernelResult<u32> {
    let bytes = take_required(input, size_of::<u32>(), noun)?;
    let mut value = [0_u8; size_of::<u32>()];
    value.copy_from_slice(bytes);
    Ok(u32::from_le_bytes(value))
}

/// Read a fixed number of borrowed bytes.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on truncation.
pub fn read_fixed_bytes<'a>(
    input: &mut &'a [u8],
    length: usize,
    noun: &str,
) -> KernelResult<&'a [u8]> {
    take_required(input, length, noun)
}

/// Read a fixed-size byte array `[u8; N]`.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on truncation.
pub fn read_fixed<const N: usize>(input: &mut &[u8], noun: &str) -> KernelResult<[u8; N]> {
    let mut bytes = [0_u8; N];
    bytes.copy_from_slice(take_required(input, N, noun)?);
    Ok(bytes)
}

/// Read a single byte.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] on truncation.
pub fn take_byte(input: &mut &[u8]) -> KernelResult<u8> {
    Ok(take_required(input, 1, "marker")?[0])
}

/// Take exactly `length` bytes or return a `truncated <noun>` error.
///
/// # Errors
///
/// Returns [`KernelError::Corrupt`] if fewer than `length` bytes remain.
pub fn take_required<'a>(
    input: &mut &'a [u8],
    length: usize,
    noun: &str,
) -> KernelResult<&'a [u8]> {
    take_exact(input, length).ok_or_else(|| k_corrupt!("truncated {noun}"))
}

/// Advance `*input` by `length` bytes and return the prefix, or `None` if fewer than `length` remain.
#[must_use]
pub fn take_exact<'a>(input: &mut &'a [u8], length: usize) -> Option<&'a [u8]> {
    if length > input.len() {
        return None;
    }
    let (head, tail) = input.split_at(length);
    *input = tail;
    Some(head)
}

/// Allocate a `Vec` with capacity hint `cap` in production while avoiding symbolic-size
/// `malloc` blowup in CBMC under Kani.
#[must_use]
pub(crate) fn vec_with_cap<T>(cap: usize) -> Vec<T> {
    #[cfg(kani)]
    {
        let _ = cap;
        Vec::new()
    }
    #[cfg(not(kani))]
    {
        Vec::with_capacity(cap)
    }
}

/// Pure byte scan avoiding `core::slice::memchr` pointer-alignment intrinsics during model checking.
#[must_use]
pub(crate) fn contains_byte(slice: &[u8], needle: u8) -> bool {
    let mut i = 0;
    while i < slice.len() {
        if slice[i] == needle {
            return true;
        }
        i += 1;
    }
    false
}

/// Loop-free byte equality for fixed-size record magic headers (up to 16 bytes).
///
/// Avoids `<builtin-library-memcmp>` loops during Kani bounded model checking so
/// tight unwinding bounds cover collection loops without multiplying SAT size.
#[must_use]
pub(crate) fn magic_eq(a: &[u8], b: &[u8]) -> bool {
    let n = a.len();
    if n != b.len() {
        return false;
    }
    (n == 0 || a[0] == b[0])
        && (n <= 1 || a[1] == b[1])
        && (n <= 2 || a[2] == b[2])
        && (n <= 3 || a[3] == b[3])
        && (n <= 4 || a[4] == b[4])
        && (n <= 5 || a[5] == b[5])
        && (n <= 6 || a[6] == b[6])
        && (n <= 7 || a[7] == b[7])
        && (n <= 8 || a[8] == b[8])
        && (n <= 9 || a[9] == b[9])
        && (n <= 10 || a[10] == b[10])
        && (n <= 11 || a[11] == b[11])
        && (n <= 12 || a[12] == b[12])
        && (n <= 13 || a[13] == b[13])
        && (n <= 14 || a[14] == b[14])
        && (n <= 15 || a[15] == b[15])
        && (n <= 16 || a[16..] == b[16..])
}
