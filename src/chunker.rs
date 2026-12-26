//! Content-defined chunking wrapper around the `fastcdc` crate.
//!
//! Splits a stream into variable-size chunks using FastCDC so that insertions
//! only affect neighbouring chunks, enabling effective deduplication on
//! append/update workloads.

use crate::Error;
use fastcdc::v2020::StreamCDC;
use std::io::Read;

// CDC parameters (§3.1 of the plan): min = avg/4, avg = 1 MiB, max = 4 MiB.
pub const CHUNK_AVG: usize = 1 * 1024 * 1024;
pub const CHUNK_MIN: usize = CHUNK_AVG / 4;
pub const CHUNK_MAX: usize = 4 * 1024 * 1024;

/// A single content-defined chunk produced by the chunker.
#[derive(Debug, Clone)]
pub struct Chunk {
    /// Gear hash (fast, low-entropy fingerprint used for cut-point decisions).
    pub gear_hash: u64,
    /// Starting byte offset within the source stream.
    pub offset: u64,
    /// Chunk payload bytes.
    pub data: Vec<u8>,
}

/// Stream-chunks a `Read` source using FastCDC.
///
/// Yields chunks of between `CHUNK_MIN` and `CHUNK_MAX` bytes, with an average
/// near `CHUNK_AVG`. The same input always yields the same chunk boundaries.
pub struct Chunker<R: Read> {
    inner: StreamCDC<R>,
}

impl<R: Read> Chunker<R> {
    pub fn new(source: R) -> Self {
        Self {
            inner: StreamCDC::new(source, CHUNK_MIN, CHUNK_AVG, CHUNK_MAX),
        }
    }
}

impl<R: Read> Iterator for Chunker<R> {
    type Item = Result<Chunk, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.inner.next() {
            None => None,
            Some(Err(e)) => Some(Err(Error::format(format!("fastcdc: {}", e)))),
            Some(Ok(cd)) => Some(Ok(Chunk {
                gear_hash: cd.hash,
                offset: cd.offset,
                data: cd.data,
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn deterministic_boundaries() {
        let data: Vec<u8> = (0..100_000usize).map(|i| (i.wrapping_mul(7usize) % 251) as u8).collect();
        let chunks: Vec<Chunk> = Chunker::new(Cursor::new(data.clone()))
            .map(|r| r.unwrap())
            .collect();
        let chunks2: Vec<Chunk> = Chunker::new(Cursor::new(data))
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(chunks.len(), chunks2.len());
        for (a, b) in chunks.iter().zip(chunks2.iter()) {
            assert_eq!(a.offset, b.offset);
            assert_eq!(a.data.len(), b.data.len());
            assert_eq!(a.data, b.data);
        }
    }

    #[test]
    fn chunk_sizes_within_bounds() {
        let data: Vec<u8> = (0..5_000_000usize).map(|i| (i % 256) as u8).collect();
        let chunks: Vec<Chunk> = Chunker::new(Cursor::new(data))
            .map(|r| r.unwrap())
            .collect();
        assert!(!chunks.is_empty());
        for c in &chunks {
            assert!(c.data.len() >= CHUNK_MIN || c.offset + c.data.len() as u64 >= 5_000_000);
            assert!(c.data.len() <= CHUNK_MAX);
        }
        let total: usize = chunks.iter().map(|c| c.data.len()).sum();
        assert_eq!(total, 5_000_000);
    }

    #[test]
    fn empty_input_yields_no_chunks() {
        let chunks: Vec<Chunk> = Chunker::new(Cursor::new(Vec::<u8>::new()))
            .map(|r| r.unwrap())
            .collect();
        assert!(chunks.is_empty());
    }
}
