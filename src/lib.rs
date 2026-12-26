//! hz - a large-file-oriented archive format (v2, with v1 read-only support).
//!
//! Produces/reads `.hz` archives: content-defined chunks (FastCDC) compressed
//! with zstd, deduplicated via BLAKE3-256 hashes, with a zstd-compressed index
//! and a trailing footer. Optimised for large files with append/update,
//! deduplication, and bounded memory usage.

mod chunk;
mod chunker;
mod crc32c;
pub mod compact;
mod format;
mod karakuri;
mod reader;
mod writer;

pub use chunk::{Codec, blake3_hash, compress_chunk, decompress_chunk};
pub use compact::compact;
pub use crc32c::crc32c_new;
pub use format::{ChunkRef, Entry, Footer, HashAlgo, HeaderV2, Kind};
pub use karakuri::{compress as karakuri_compress, decompress as karakuri_decompress, Level};
pub use reader::Reader;
pub use writer::Writer;

use std::io;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum Error {
    #[error("io: {0}")]
    Io(#[from] io::Error),
    #[error("format: {0}")]
    Format(String),
    #[error("zstd: {0}")]
    Zstd(String),
    #[error("path traversal rejected: {0}")]
    PathTraversal(String),
    #[error("archive incomplete: missing footer")]
    Incomplete,
    #[error("checksum mismatch: {0}")]
    Checksum(String),
    #[error("unsupported codec {0}")]
    UnsupportedCodec(u8),
}

impl Error {
    pub fn format(s: impl Into<String>) -> Self {
        Error::Format(s.into())
    }
}
