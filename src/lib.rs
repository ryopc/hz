//! hz - a large-file-oriented archive format (v1).
//!
//! Produces/reads `.hz` archives: sequential compressed blocks with a zstd
//! compressed index and a trailing footer. Optimised for large files with
//! parallel (de)compression and partial entry extraction.

mod block;
mod format;
mod reader;
mod writer;

pub use block::Codec;
pub use format::{Footer, Header, IndexEntry, Kind};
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
    #[error("xxhash: {0}")]
    XxHash(String),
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
