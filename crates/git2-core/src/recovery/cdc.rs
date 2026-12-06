//! Pure-Rust deterministic Gear-hash `FastCDC` content-defined chunker.
//!
//! Splits arbitrary byte streams into chunks bounded by [`CDC_MIN_SIZE`] (16 KiB),
//! [`CDC_AVG_SIZE`] (64 KiB), and [`CDC_MAX_SIZE`] (256 KiB) using normalized Gear
//! rolling hashing in a single reusable 256 KiB buffer.

use std::io::Read;

use crate::Result;

/// Minimum non-final `FastCDC` chunk length (16 KiB).
pub const CDC_MIN_SIZE: usize = 16 * 1024;
/// Target average `FastCDC` chunk length (64 KiB).
pub const CDC_AVG_SIZE: usize = 64 * 1024;
/// Maximum `FastCDC` chunk length (256 KiB).
pub const CDC_MAX_SIZE: usize = 256 * 1024;

/// 17-bit normalized mask used in `[CDC_MIN_SIZE, CDC_AVG_SIZE)`.
const MASK_S: u64 = 0x0001_d953_2a55_0000;
/// 15-bit normalized mask used in `[CDC_AVG_SIZE, CDC_MAX_SIZE]`.
const MASK_L: u64 = 0x0000_d953_2a51_0000;

/// Deterministic 256-entry Gear hash lookup table generated at compile time.
const GEAR_TABLE: [u64; 256] = generate_gear_table();

const fn generate_gear_table() -> [u64; 256] {
    let mut table = [0_u64; 256];
    let mut i = 0;
    while i < 256 {
        // SplitMix64 seeded deterministically per byte value for high bit diffusion.
        let mut x = (i as u64)
            .wrapping_add(1)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        table[i] = x ^ (x >> 31);
        i += 1;
    }
    table
}

/// Find the next `FastCDC` cut point within `window` (`1..=window.len()`).
///
/// The caller must ensure `!window.is_empty()`.
#[must_use]
pub(crate) fn find_cut_point(window: &[u8]) -> usize {
    let max_len = window.len().min(CDC_MAX_SIZE);
    if max_len <= CDC_MIN_SIZE {
        return max_len;
    }

    let mut hash: u64 = 0;
    let first_phase_end = max_len.min(CDC_AVG_SIZE);
    for (idx, &byte) in window[CDC_MIN_SIZE..first_phase_end].iter().enumerate() {
        hash = (hash << 1).wrapping_add(GEAR_TABLE[usize::from(byte)]);
        if (hash & MASK_S) == 0 {
            return CDC_MIN_SIZE + idx + 1;
        }
    }

    for (idx, &byte) in window[first_phase_end..max_len].iter().enumerate() {
        hash = (hash << 1).wrapping_add(GEAR_TABLE[usize::from(byte)]);
        if (hash & MASK_L) == 0 {
            return first_phase_end + idx + 1;
        }
    }

    max_len
}

/// Streaming `FastCDC` chunker operating in bounded `O(CDC_MAX_SIZE)` memory.
pub struct FastCdc<R> {
    reader: R,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    eof: bool,
}

impl<R: Read> FastCdc<R> {
    /// Create a new streaming `FastCDC` chunker wrapping `reader`.
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            buf: vec![0_u8; CDC_MAX_SIZE],
            pos: 0,
            len: 0,
            eof: false,
        }
    }

    /// Read the next content-defined chunk into `out`, returning `false` at EOF.
    ///
    /// Existing contents of `out` are cleared while preserving its capacity.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if reading from the underlying stream fails.
    pub fn read_chunk(&mut self, out: &mut Vec<u8>) -> Result<bool> {
        out.clear();
        self.fill_window()?;
        if self.pos == self.len {
            return Ok(false);
        }
        let cut = find_cut_point(&self.buf[self.pos..self.len]);
        out.extend_from_slice(&self.buf[self.pos..self.pos + cut]);
        self.pos += cut;
        Ok(true)
    }

    /// Yield the next content-defined chunk as an owned `Vec<u8>`, or `None` at EOF.
    #[allow(dead_code)]
    pub(crate) fn next_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        let mut out = Vec::new();
        if self.read_chunk(&mut out)? {
            Ok(Some(out))
        } else {
            Ok(None)
        }
    }

    fn fill_window(&mut self) -> Result<()> {
        if self.pos > 0 {
            let remaining = self.len - self.pos;
            if remaining > 0 {
                self.buf.copy_within(self.pos..self.len, 0);
            }
            self.pos = 0;
            self.len = remaining;
        }
        while !self.eof && self.len < CDC_MAX_SIZE {
            let read = self.reader.read(&mut self.buf[self.len..])?;
            if read == 0 {
                self.eof = true;
                break;
            }
            self.len += read;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_masks_have_expected_bit_counts() {
        assert_eq!(MASK_S.count_ones(), 17);
        assert_eq!(MASK_L.count_ones(), 15);
        assert_eq!(MASK_S & 0xffff, 0);
        assert_eq!(MASK_L & 0xffff, 0);
    }

    #[test]
    fn cut_point_handles_empty_tail_and_max_bounds() {
        let small = vec![0xab_u8; 512];
        assert_eq!(find_cut_point(&small), 512);
        let max = vec![0xcd_u8; CDC_MAX_SIZE + 128];
        let cut = find_cut_point(&max);
        assert!((CDC_MIN_SIZE..=CDC_MAX_SIZE).contains(&cut));
    }
}
