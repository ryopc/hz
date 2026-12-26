//! Chunk (de)compression with BLAKE3 integrity verification.
//!
//! Each chunk is either stored raw (codec = 0) or zstd-compressed (codec = 1).
//! The chunk header carries a BLAKE3-256 hash of the *raw* payload, which serves
//! both as the deduplication key and as corruption detection.

use crate::{format::*, Error};
use blake3::Hasher;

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

/// Compress or pass through a single chunk of raw bytes.
///
/// Returns `(payload, codec, raw_len, blake3_of_raw)`. When compression does
/// not reduce the size, the chunk is stored raw (codec = None) to avoid
/// expansion.
pub fn compress_chunk(raw: &[u8]) -> Result<(Vec<u8>, Codec, u32, [u8; 32]), Error> {
    let raw_len = raw.len() as u32;
    let hash = blake3_hash(raw);

    let compressed = zstd::stream::encode_all(raw, ZSTD_LEVEL)?;
    if compressed.len() < raw.len() {
        Ok((compressed, Codec::Zstd, raw_len, hash))
    } else {
        Ok((raw.to_vec(), Codec::None, raw_len, hash))
    }
}

/// Decompress (or pass through) a chunk, verifying its BLAKE3 against `expected`.
pub fn decompress_chunk(
    payload: &[u8],
    codec: Codec,
    raw_len: u32,
    expected_blake3: &[u8; 32],
) -> Result<Vec<u8>, Error> {
    let raw = match codec {
        Codec::None => payload.to_vec(),
        Codec::Zstd => zstd::stream::decode_all(&payload[..]).map_err(|e| Error::Zstd(e.to_string()))?,
    };

    if raw.len() != raw_len as usize {
        return Err(Error::Format(format!(
            "chunk raw length mismatch: expected {}, got {}",
            raw_len,
            raw.len()
        )));
    }

    let hash = blake3_hash(&raw);
    if hash != *expected_blake3 {
        return Err(Error::Checksum(format!(
            "chunk blake3 mismatch: expected {}, got {}",
            fmt_hex(expected_blake3),
            fmt_hex(&hash)
        )));
    }

    Ok(raw)
}

/// BLAKE3-256 hash of `data`.
pub fn blake3_hash(data: &[u8]) -> [u8; 32] {
    let mut hasher = Hasher::new();
    hasher.update(data);
    *hasher.finalize().as_bytes()
}

fn fmt_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compress_roundtrip() {
        let data: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
        let (payload, codec, raw_len, hash) = compress_chunk(&data).unwrap();
        assert_eq!(raw_len, data.len() as u32);
        let out = decompress_chunk(&payload, codec, raw_len, &hash).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn incompressible_stored_raw() {
        let mut state: u64 = 0x1234_5678_9abc_def0;
        let mut data = Vec::with_capacity(4096);
        for _ in 0..4096 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            data.push((state >> 32) as u8);
        }
        let (payload, codec, raw_len, hash) = compress_chunk(&data).unwrap();
        assert_eq!(codec, Codec::None);
        assert_eq!(payload.len(), data.len());
        assert_eq!(raw_len, data.len() as u32);
        let out = decompress_chunk(&payload, codec, raw_len, &hash).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn checksum_mismatch_detected() {
        let data = b"hello world";
        let (payload, codec, raw_len, _) = compress_chunk(data).unwrap();
        let mut bad = [0u8; 32];
        bad[0] = 0xff;
        let result = decompress_chunk(&payload, codec, raw_len, &bad);
        assert!(result.is_err());
    }

    #[test]
    fn empty_chunk() {
        let data: Vec<u8> = vec![];
        let (payload, codec, raw_len, hash) = compress_chunk(&data).unwrap();
        let out = decompress_chunk(&payload, codec, raw_len, &hash).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn blake3_deterministic() {
        let a = blake3_hash(b"hello");
        let b = blake3_hash(b"hello");
        assert_eq!(a, b);
        let c = blake3_hash(b"hellp");
        assert_ne!(a, c);
    }
}
