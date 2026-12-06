//! Streaming and bounded RFC 1950 zlib CAS record readers and writers.

use std::io::{self, Read, Write};

use flate2::{Compression, Decompress, FlushDecompress, Status, write::ZlibEncoder};
use sha2::{Digest as _, Sha256};

use super::codec::{ContentId, MAX_CAS_BYTES, verify_id};
use super::disk::Directory;
use crate::{Error, Result};

/// Framing overhead allowed on disk for zlib-compressed CAS records.
pub(super) const CAS_ZLIB_OVERHEAD: usize = 1024 * 1024;
/// Chunk size used by the streaming CAS encoder and decoder.
pub(super) const CAS_STREAM_CHUNK: usize = 64 * 1024;

/// An incremental zlib decoder for one CAS record.
///
/// The decoder verifies the compressed-size bound, uncompressed limit, stream end,
/// trailing bytes, and the SHA-256 content id while handing decompressed chunks to a
/// caller. It implements [`Read`] so it can be fed to streaming consumers such as Git
/// loose-object rehydration.
pub(crate) struct CasReader<R> {
    source: R,
    decoder: Decompress,
    input: Vec<u8>,
    in_pos: usize,
    in_len: usize,
    output: Vec<u8>,
    out_pos: usize,
    out_len: usize,
    eof: bool,
    ended: bool,
    verified: bool,
    limit: usize,
    total_out: u64,
    compressed_len: u64,
    id: ContentId,
    hasher: Option<Sha256>,
}

impl<R: Read> CasReader<R> {
    pub(super) fn new(source: R, limit: usize, compressed_len: u64, id: ContentId) -> Self {
        Self {
            source,
            decoder: Decompress::new(true),
            input: vec![0_u8; CAS_STREAM_CHUNK],
            in_pos: 0,
            in_len: 0,
            output: vec![0_u8; CAS_STREAM_CHUNK],
            out_pos: 0,
            out_len: 0,
            eof: false,
            ended: false,
            verified: false,
            limit,
            total_out: 0,
            compressed_len,
            id,
            hasher: Some(Sha256::new()),
        }
    }

    /// Produce the next decompressed chunk, returning `0` at a verified stream end.
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.out_pos == self.out_len {
            if self.ended {
                return Ok(0);
            }
            loop {
                if self.in_pos == self.in_len && !self.eof {
                    self.in_len = self.source.read(&mut self.input)?;
                    self.in_pos = 0;
                    if self.in_len == 0 {
                        self.eof = true;
                    }
                }
                let before_in = self.decoder.total_in();
                let before_out = self.decoder.total_out();
                let status = self
                    .decoder
                    .decompress(
                        &self.input[self.in_pos..self.in_len],
                        &mut self.output,
                        FlushDecompress::None,
                    )
                    .map_err(|error| {
                        Error::CorruptRecovery(format!(
                            "corrupt compressed CAS content {}: {error}",
                            self.id
                        ))
                    })?;
                let consumed =
                    usize::try_from(self.decoder.total_in() - before_in).unwrap_or(usize::MAX);
                let produced =
                    usize::try_from(self.decoder.total_out() - before_out).unwrap_or(usize::MAX);
                self.in_pos += consumed;
                self.out_pos = 0;
                self.out_len = produced;
                self.total_out = self
                    .total_out
                    .checked_add(produced as u64)
                    .ok_or_else(|| self.limit_error())?;
                if self.total_out > self.limit as u64 {
                    return Err(self.limit_error());
                }
                if produced > 0 {
                    self.hasher
                        .as_mut()
                        .expect("hasher is taken only at stream end")
                        .update(&self.output[..produced]);
                }
                match status {
                    Status::StreamEnd => {
                        if self.decoder.total_in() != self.compressed_len {
                            return Err(Error::CorruptRecovery(format!(
                                "compressed CAS content {} has trailing bytes",
                                self.id
                            )));
                        }
                        let digest = self
                            .hasher
                            .take()
                            .expect("hasher is taken only once")
                            .finalize();
                        if digest.as_slice() != self.id.as_bytes() {
                            return Err(Error::CorruptRecovery(format!(
                                "recovery content {} has the wrong digest",
                                self.id
                            )));
                        }
                        self.verified = true;
                        self.ended = true;
                    }
                    Status::Ok | Status::BufError => {
                        if produced == 0 && consumed == 0 && self.eof {
                            return Err(Error::CorruptRecovery(format!(
                                "truncated compressed CAS content {}",
                                self.id
                            )));
                        }
                    }
                }
                if produced > 0 || self.ended {
                    break;
                }
            }
        }
        let count = buf.len().min(self.out_len - self.out_pos);
        buf[..count].copy_from_slice(&self.output[self.out_pos..self.out_pos + count]);
        self.out_pos += count;
        Ok(count)
    }

    fn limit_error(&self) -> Error {
        Error::CorruptRecovery(format!(
            "recovery content {} exceeds the {} byte limit",
            self.id, self.limit
        ))
    }

    /// Copy the verified, decompressed stream to `writer` and return its length.
    pub(super) fn copy_to<W: Write>(mut self, mut writer: W) -> Result<u64> {
        let mut chunk = vec![0_u8; CAS_STREAM_CHUNK];
        loop {
            let read = self.read_chunk(&mut chunk)?;
            if read == 0 {
                break;
            }
            writer.write_all(&chunk[..read])?;
        }
        if !self.verified {
            return Err(Error::CorruptRecovery(format!(
                "truncated compressed CAS content {}",
                self.id
            )));
        }
        Ok(self.total_out)
    }
}

impl<R: Read> Read for CasReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_chunk(buf).map_err(|error| match error {
            Error::Io(cause) => cause,
            other => io::Error::new(io::ErrorKind::InvalidData, other.to_string()),
        })
    }
}

pub(super) fn stream_record_too_large(id: ContentId, limit: u64) -> Error {
    Error::CorruptRecovery(format!(
        "recovery record {id} exceeds the {limit} byte limit"
    ))
}

/// Compare two compressed CAS records by streaming their decompressed bytes in lockstep.
pub(super) fn verify_cas_equal(
    existing: &Directory,
    name: &str,
    temp: &Directory,
    temp_name: &str,
    limit: usize,
    id: ContentId,
) -> Result<()> {
    let existing_file = existing.open_regular_read(name)?;
    let temp_file = temp.open_regular_read(temp_name)?;
    let existing_len = existing_file.metadata()?.len();
    let temp_len = temp_file.metadata()?.len();
    let compressed_limit = (limit as u64).saturating_add(CAS_ZLIB_OVERHEAD as u64);
    if existing_len > compressed_limit || temp_len > compressed_limit {
        return Err(stream_record_too_large(id, compressed_limit));
    }
    let mut left = CasReader::new(existing_file.take(existing_len), limit, existing_len, id);
    let mut right = CasReader::new(temp_file.take(temp_len), limit, temp_len, id);
    verify_readers_equal(&mut left, &mut right, name)
}

/// Compare two verified streaming readers in lockstep without retaining payloads in memory.
pub(super) fn verify_readers_equal<L: Read, R: Read>(
    left: &mut L,
    right: &mut R,
    name: &str,
) -> Result<()> {
    let mut left_buf = vec![0_u8; CAS_STREAM_CHUNK];
    let mut right_buf = vec![0_u8; CAS_STREAM_CHUNK];
    loop {
        // One decoder call can produce a different number of bytes for the same
        // content depending on the compression level or chunking used on disk, so fill
        // each comparison buffer to capacity before comparing fixed-size windows.
        let left_read = fill_chunk_read(left, &mut left_buf)?;
        let right_read = fill_chunk_read(right, &mut right_buf)?;
        if left_read != right_read || left_buf[..left_read] != right_buf[..right_read] {
            return Err(Error::CorruptRecovery(format!(
                "immutable record {name} has unexpected content"
            )));
        }
        if left_read == 0 {
            return Ok(());
        }
    }
}

/// Fill `buf` from `reader` across as many `read()` calls as needed, or until EOF.
fn fill_chunk_read<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let read = reader.read(&mut buf[filled..])?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

pub(super) fn compress_cas(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes)?;
    Ok(encoder.finish()?)
}

pub(super) fn decompress_cas(compressed: &[u8], limit: usize, id: ContentId) -> Result<Vec<u8>> {
    let mut decoder = Decompress::new(true);
    let mut output = Vec::new();
    let mut chunk = [0_u8; 16 * 1024];
    loop {
        let consumed = usize::try_from(decoder.total_in()).unwrap_or(usize::MAX);
        let input = compressed.get(consumed..).unwrap_or(&[]);
        let before_in = decoder.total_in();
        let before_out = decoder.total_out();
        let status = decoder
            .decompress(input, &mut chunk, FlushDecompress::None)
            .map_err(|error| {
                Error::CorruptRecovery(format!("corrupt compressed CAS content {id}: {error}"))
            })?;
        let produced = usize::try_from(decoder.total_out() - before_out).unwrap_or(usize::MAX);
        let new_len = output.len().checked_add(produced).ok_or_else(|| {
            Error::CorruptRecovery(format!(
                "recovery content {id} exceeds the {limit} byte limit"
            ))
        })?;
        if new_len > limit {
            return Err(Error::CorruptRecovery(format!(
                "recovery content {id} exceeds the {limit} byte limit"
            )));
        }
        output.extend_from_slice(&chunk[..produced]);
        match status {
            Status::StreamEnd => {
                if decoder.total_in() != compressed.len() as u64 {
                    return Err(Error::CorruptRecovery(format!(
                        "compressed CAS content {id} has trailing bytes"
                    )));
                }
                return Ok(output);
            }
            Status::Ok | Status::BufError => {
                if decoder.total_in() == before_in && produced == 0 {
                    return Err(Error::CorruptRecovery(format!(
                        "truncated compressed CAS content {id}"
                    )));
                }
            }
        }
    }
}

pub(super) fn read_cas_entry(
    dir: &Directory,
    name: &str,
    id: ContentId,
    limit: usize,
) -> Result<Vec<u8>> {
    let limit = limit.min(MAX_CAS_BYTES);
    let compressed_limit = limit.saturating_add(CAS_ZLIB_OVERHEAD);
    let compressed = dir.read(name, compressed_limit)?;
    let bytes = decompress_cas(&compressed, limit, id)?;
    verify_id(id, &bytes, "content")?;
    Ok(bytes)
}
