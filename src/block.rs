//! Block (de)compression with integrity verification.
//!
//! Each block is either stored raw (codec = 0) or zstd-compressed (codec = 1).
//! The block header carries `xxh64` of the *raw* payload so corruption is
//! detected before decompression returns data to the caller.

use crate::{Error, format::{CODEC_NONE, CODEC_ZSTD}};
use xxhash_rust::xxh64::xxh64;

const ZSTD_LEVEL: i32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    None,
    Zstd,
}

impl Codec {
    pub fn from_byte(b: u8) -> Result<Self, Error> {
        match b {
            CODEC_NONE => Ok(Codec::None),
            CODEC_ZSTD => Ok(Codec::Zstd),
            b => Err(Error::UnsupportedCodec(b)),
        }
    }

    pub fn as_byte(self) -> u8 {
        match self {
            Codec::None => CODEC_NONE,
            Codec::Zstd => CODEC_ZSTD,
        }
    }
}

/// Compress or pass through a single block of raw bytes.
///
/// Returns `(payload, codec, raw_len, xxh64_of_raw)`. When compression does not
/// reduce the size, the block is stored raw (codec = None) to avoid expansion.
pub fn compress_block(raw: &[u8]) -> Result<(Vec<u8>, Codec, u32, u64), Error> {
    let raw_len = raw.len() as u32;
    let hash = xxh64(raw, 0);

    let compressed = zstd::stream::encode_all(raw, ZSTD_LEVEL)?;
    if compressed.len() < raw.len() {
        Ok((compressed, Codec::Zstd, raw_len, hash))
    } else {
        Ok((raw.to_vec(), Codec::None, raw_len, hash))
    }
}

/// Decompress (or pass through) a block, verifying its xxh64 against `expected`.
pub fn decompress_block(
    payload: &[u8],
    codec: Codec,
    raw_len: u32,
    expected_xxh64: u64,
) -> Result<Vec<u8>, Error> {
    let raw = match codec {
        Codec::None => payload.to_vec(),
        #[allow(clippy::redundant_slicing)]
        Codec::Zstd => zstd::stream::decode_all(&payload[..]).map_err(|e| Error::Zstd(e.to_string()))?,
    };

    if raw.len() != raw_len as usize {
        return Err(Error::Format(format!(
            "block raw length mismatch: expected {}, got {}",
            raw_len,
            raw.len()
        )));
    }

    let hash = xxh64(&raw, 0);
    if hash != expected_xxh64 {
        return Err(Error::Checksum(format!(
            "block xxh64 mismatch: expected {:016x}, got {:016x}",
            expected_xxh64, hash
        )));
    }

    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_roundtrip() {
        let data: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        let (payload, codec, raw_len, hash) = compress_block(&data).unwrap();
        assert_eq!(raw_len, data.len() as u32);
        let out = decompress_block(&payload, codec, raw_len, hash).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn incompressible_stored_raw() {
        // Deterministic high-entropy-ish data: zstd should not shrink it.
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut data = Vec::with_capacity(4096);
        for _ in 0..4096 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            data.push((state >> 32) as u8);
        }
        let (payload, codec, raw_len, hash) = compress_block(&data).unwrap();
        assert_eq!(codec, Codec::None);
        assert_eq!(payload.len(), data.len());
        assert_eq!(raw_len, data.len() as u32);
        let out = decompress_block(&payload, codec, raw_len, hash).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn checksum_mismatch_detected() {
        let data = b"hello world";
        let (payload, codec, raw_len, _) = compress_block(data).unwrap();
        let result = decompress_block(&payload, codec, raw_len, 0xdead_beef);
        assert!(result.is_err());
    }

    #[test]
    fn empty_block() {
        let data: Vec<u8> = vec![];
        let (payload, codec, raw_len, hash) = compress_block(&data).unwrap();
        let out = decompress_block(&payload, codec, raw_len, hash).unwrap();
        assert!(out.is_empty());
    }
}
