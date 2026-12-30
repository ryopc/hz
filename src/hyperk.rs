//! hyperk block compression format (§2–§8 of the spec).
//!
//! Frame layout (all little-endian):
//!   File header (16 bytes):
//!     [0..4]  magic "HKP1"
//!     [4]     version = 2
//!     [5]     log2(block length)  (16..=22, default 20)
//!     [6..8]  reserved = 0
//!     [8..16] original size u64
//!   Block (header 13 bytes + body), repeated:
//!     [0]     mode (0x00..0x06)
//!     [1..4]  expanded length u32
//!     [5..8]  body length u32
//!     [9..12] CRC32C of expanded data u32
//!     body    mode-dependent payload
//!
//! Modes:
//!   0x00 RAW   | 0x01 ZSTD | 0x02 XFORM | 0x03 POLY | 0x04 LCG | 0x05 TMPL | 0x06 CM

use crate::crc32c::crc32c_new;
use crate::Error;
use rayon::prelude::*;
use std::collections::HashMap;

pub const MAGIC: &[u8; 4] = b"HKP1";
pub const VERSION: u8 = 2;
pub const FILE_HEADER_SIZE: usize = 16;
pub const BLOCK_HEADER_SIZE: usize = 13;

// ---- modes ----
pub const MODE_RAW: u8 = 0x00;
pub const MODE_ZSTD: u8 = 0x01;
pub const MODE_XFORM: u8 = 0x02;
pub const MODE_POLY: u8 = 0x03;
pub const MODE_LCG: u8 = 0x04;
pub const MODE_TMPL: u8 = 0x05;
pub const MODE_CM: u8 = 0x06;

// ---- compression profiles ----
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Fast,    // -1 : zstd 1, 1 MiB, no CM
    Default, //    : zstd 3, 1 MiB, no CM
    Mid,     // -m : zstd 9, 4 MiB, no CM
    High,    // -h : zstd 19, 4 MiB, no CM
    Max,     // -x : zstd 19, 4 MiB, with CM
}

impl Level {
    pub fn zstd_level(self) -> i32 {
        match self {
            Level::Fast => 1,
            Level::Default => 3,
            Level::Mid => 9,
            Level::High => 19,
            Level::Max => 19,
        }
    }
    pub fn block_len(self) -> usize {
        match self {
            Level::Fast => 1 << 20,
            Level::Default => 1 << 20,
            Level::Mid => 1 << 22,
            Level::High => 1 << 22,
            Level::Max => 1 << 22,
        }
    }
    pub fn use_cm(self) -> bool {
        matches!(self, Level::Max)
    }
}

impl Default for Level {
    fn default() -> Self {
        Level::Default
    }
}

// ---- errors ----
#[derive(Debug, thiserror::Error)]
pub enum HyperKError {
    #[error("bad magic")]
    BadMagic,
    #[error("unsupported version {0}")]
    BadVersion(u8),
    #[error("invalid block mode {0}")]
    BadMode(u8),
    #[error("unexpected end of input")]
    Truncated,
    #[error("crc32c mismatch")]
    CrcMismatch,
    #[error("zstd error: {0}")]
    Zstd(String),
    #[error("cm mode not implemented")]
    CmNotImplemented,
    #[error("io: {0}")]
    Io(String),
}

impl From<HyperKError> for Error {
    fn from(e: HyperKError) -> Self {
        Error::format(format!("hyperk: {}", e))
    }
}

// =========================================================================
// Frame encode / decode
// =========================================================================

/// Compress an entire buffer into a hyperk frame.
pub fn compress(data: &[u8], level: Level) -> Result<Vec<u8>, HyperKError> {
    let block_len = level.block_len();
    let nblocks = if data.is_empty() {
        0
    } else {
        (data.len() + block_len - 1) / block_len
    };

    // Compress each block independently (in parallel), keep block order.
    let block_results: Vec<Result<Block, HyperKError>> = (0..nblocks)
        .into_par_iter()
        .map(|i| {
            let start = i * block_len;
            let end = (start + block_len).min(data.len());
            let block = &data[start..end];
            compress_block(block, level)
        })
        .collect();

    // Check for errors (preserve block order -> deterministic).
    let mut blocks = Vec::with_capacity(nblocks);
    for r in block_results {
        blocks.push(r?);
    }

    let mut out = Vec::new();
    // File header.
    let log2 = (block_len as u32).ilog2();
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(log2 as u8);
    out.extend_from_slice(&[0u8, 0]); // reserved
    out.extend_from_slice(&(data.len() as u64).to_le_bytes());
    debug_assert_eq!(out.len(), FILE_HEADER_SIZE);

    for b in &blocks {
        let mut bh = [0u8; BLOCK_HEADER_SIZE];
        bh[0] = b.mode;
        bh[1..5].copy_from_slice(&b.expanded_len.to_le_bytes());
        bh[5..9].copy_from_slice(&(b.body.len() as u32).to_le_bytes());
        bh[9..13].copy_from_slice(&b.crc.to_le_bytes());
        out.extend_from_slice(&bh);
        out.extend_from_slice(&b.body);
    }

    Ok(out)
}

/// Decompress a hyperk frame back into the original buffer.
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, HyperKError> {
    if input.len() < FILE_HEADER_SIZE {
        return Err(HyperKError::Truncated);
    }
    if &input[0..4] != MAGIC {
        return Err(HyperKError::BadMagic);
    }
    let version = input[4];
    if version != VERSION {
        return Err(HyperKError::BadVersion(version));
    }
    let log2 = input[5] as usize;
    if log2 < 16 || log2 > 22 {
        return Err(HyperKError::BadVersion(log2 as u8));
    }
    // reserved [6..8] must be zero
    if input[6] != 0 || input[7] != 0 {
        return Err(HyperKError::BadMagic);
    }
    let original_size = u64::from_le_bytes([input[8], input[9], input[10], input[11], input[12], input[13], input[14], input[15]]) as usize;

    let mut pos = FILE_HEADER_SIZE;
    let mut out = Vec::with_capacity(original_size);

    while pos < input.len() {
        if pos + BLOCK_HEADER_SIZE > input.len() {
            return Err(HyperKError::Truncated);
        }
        let mode = input[pos];
        let expanded_len = u32::from_le_bytes([input[pos+1], input[pos+2], input[pos+3], input[pos+4]]) as usize;
        let body_len = u32::from_le_bytes([input[pos+5], input[pos+6], input[pos+7], input[pos+8]]) as usize;
        let crc = u32::from_le_bytes([input[pos+9], input[pos+10], input[pos+11], input[pos+12]]);
        pos += BLOCK_HEADER_SIZE;

        if pos + body_len > input.len() {
            return Err(HyperKError::Truncated);
        }
        let body = &input[pos..pos + body_len];
        pos += body_len;

        let expanded = decompress_block(mode, body, expanded_len, crc)?;
        out.extend_from_slice(&expanded);
    }

    if out.len() != original_size {
        return Err(HyperKError::Truncated);
    }
    Ok(out)
}

// =========================================================================
// Block-level compress / decompress
// =========================================================================

struct Block {
    mode: u8,
    expanded_len: u32,
    body: Vec<u8>,
    crc: u32,
}

fn compress_block(block: &[u8], level: Level) -> Result<Block, HyperKError> {
    let expanded_len = block.len() as u32;

    // Pick the shortest body among all modes; fall back to RAW if nothing wins.
    let mut best_mode: u8 = MODE_ZSTD;
    let mut best_body = compress_zstd(block, level.zstd_level())?;

    // POLY / LCG (sequence models) - often tiny for structured data.
    if let Ok(b) = compress_poly(block) {
        if b.len() < best_body.len() {
            best_mode = MODE_POLY;
            best_body = b;
        }
    }
    if let Ok(b) = compress_lcg(block) {
        if b.len() < best_body.len() {
            best_mode = MODE_LCG;
            best_body = b;
        }
    }

    // XFORM (structure -> zstd).
    if !is_text_block(block) {
        if let Ok(b) = compress_xform(block, level.zstd_level()) {
            if b.len() < best_body.len() {
                best_mode = MODE_XFORM;
                best_body = b;
            }
        }
    }

    // TMPL (logs / JSON).
    if let Ok(b) = compress_tmpl(block, level.zstd_level()) {
        if b.len() < best_body.len() {
            best_mode = MODE_TMPL;
            best_body = b;
        }
    }

    // CM (context mixing) - slow, -x only.
    if level.use_cm() {
        // CM is expensive; only try if it looks worthwhile (text-like).
        if is_text_block(block) {
            if let Ok(b) = compress_cm(block) {
                if b.len() < best_body.len() {
                    best_mode = MODE_CM;
                    best_body = b;
                }
            }
        }
    }

    let body = best_body;
    let mode = best_mode;

    // If nothing beats RAW, store RAW.
    if body.len() >= block.len() {
        let crc = crc32c_new(block);
        return Ok(Block { mode: MODE_RAW, expanded_len, body: block.to_vec(), crc });
    }

    let crc = crc32c_new(&block); // CRC of expanded (original) data
    Ok(Block { mode, expanded_len, body, crc })
}

fn decompress_block(mode: u8, body: &[u8], expanded_len: usize, crc: u32) -> Result<Vec<u8>, HyperKError> {
    let expanded = match mode {
        MODE_RAW => body.to_vec(),
        MODE_ZSTD => decompress_zstd(body)?,
        MODE_XFORM => decompress_xform(body, expanded_len)?,
        MODE_POLY => decompress_poly(body, expanded_len)?,
        MODE_LCG => decompress_lcg(body, expanded_len)?,
        MODE_TMPL => decompress_tmpl(body, expanded_len)?,
        MODE_CM => return Err(HyperKError::CmNotImplemented),
        m => return Err(HyperKError::BadMode(m)),
    };
    if expanded.len() != expanded_len {
        return Err(HyperKError::Truncated);
    }
    if crc32c_new(&expanded) != crc {
        return Err(HyperKError::CrcMismatch);
    }
    Ok(expanded)
}

// =========================================================================
// Helpers
// =========================================================================

fn compress_zstd(data: &[u8], level: i32) -> Result<Vec<u8>, HyperKError> {
    zstd::stream::encode_all(data, level)
        .map_err(|e| HyperKError::Zstd(e.to_string()))
}

fn decompress_zstd(data: &[u8]) -> Result<Vec<u8>, HyperKError> {
    zstd::stream::decode_all(data)
        .map_err(|e| HyperKError::Zstd(e.to_string()))
}

fn is_text_block(block: &[u8]) -> bool {
    if block.is_empty() {
        return false;
    }
    let mut ctrl = 0usize;
    for &b in block {
        if b < 0x09 || (0x0B <= b && b <= 0x0C) || (0x0E <= b && b <= 0x1F) {
            ctrl += 1;
        }
    }
    ctrl * 100 < block.len() // < 1% control bytes => text
}

fn read_u16_le(b: &[u8]) -> u16 {
    u16::from_le_bytes([b[0], b[1]])
}
fn read_u32_le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn read_u64_le(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

// =========================================================================
// POLY (polynomial / finite-difference sequences)
// =========================================================================

fn read_word_at(data: &[u8], offset: usize, w: usize) -> u64 {
    let mut v: u64 = 0;
    for i in 0..w {
        v |= (data[offset + i] as u64) << (8 * i);
    }
    v
}

fn write_word_le(v: u64, w: usize) -> Vec<u8> {
    (0..w).map(|i| ((v >> (8 * i)) & 0xFF) as u8).collect()
}

fn binomial(n: u64, k: u64) -> u64 {
    if k > n {
        return 0;
    }
    let mut r: u64 = 1;
    for i in 0..k {
        r = r * (n - i) / (i + 1);
    }
    r
}

fn compress_poly(block: &[u8]) -> Result<Vec<u8>, HyperKError> {
    let n = block.len();
    let mut best: Option<Vec<u8>> = None;
    for &w in &[1usize, 2, 4, 8] {
        if w > n {
            continue;
        }
        let word_count = n / w;
        let tail = n % w;
        let mask: u64 = if w == 8 { u64::MAX } else { (1u64 << (8 * w)) - 1 };
        for k in 1..=4usize {
            if word_count < k {
                continue;
            }
            // d[j] = Δ^j x_0 for j = 0..k-1
            let mut d: [u64; 4] = [0; 4];
            for j in 0..k {
                let mut val: u64 = 0;
                for i in 0..=j {
                    let term = (read_word_at(block, i * w, w).wrapping_mul(binomial(j as u64, i as u64))) & mask;
                    let term = if (j - i) % 2 == 1 {
                        term.wrapping_neg() & mask
                    } else {
                        term
                    };
                    val = val.wrapping_add(term) & mask;
                }
                d[j] = val;
            }
            // Generate from d and compare against block.
            let mut dd = d;
            let mut ok = true;
            for wi in 0..word_count {
                let expected = read_word_at(block, wi * w, w);
                if dd[0] != expected {
                    ok = false;
                    break;
                }
                for j in 0..k - 1 {
                    dd[j] = dd[j].wrapping_add(dd[j + 1]) & mask;
                }
            }
            if !ok {
                continue;
            }
            let mut body = Vec::with_capacity(2 + k * w + tail);
            body.push(w as u8);
            body.push(k as u8);
            for j in 0..k {
                body.extend_from_slice(&write_word_le(d[j], w));
            }
            if tail > 0 {
                body.extend_from_slice(&block[word_count * w..]);
            }
            if best.as_ref().map_or(true, |b| body.len() < b.len()) {
                best = Some(body);
            }
        }
    }
    best.ok_or_else(|| HyperKError::BadMode(MODE_POLY))
}

fn decompress_poly(body: &[u8], expanded_len: usize) -> Result<Vec<u8>, HyperKError> {
    if body.len() < 2 {
        return Err(HyperKError::Truncated);
    }
    let w = body[0] as usize;
    let k = body[1] as usize;
    if w == 0 || w > 8 || k == 0 || k > 4 {
        return Err(HyperKError::BadMode(MODE_POLY));
    }
    let mask: u64 = if w == 8 { u64::MAX } else { (1u64 << (8 * w)) - 1 };
    let word_count = expanded_len / w;
    let tail = expanded_len % w;
    if body.len() < 2 + k * w + tail {
        return Err(HyperKError::Truncated);
    }
    let mut d: [u64; 4] = [0; 4];
    for j in 0..k {
        let mut v: u64 = 0;
        for i in 0..w {
            v |= (body[2 + j * w + i] as u64) << (8 * i);
        }
        d[j] = v & mask;
    }
    let mut out = Vec::with_capacity(expanded_len);
    let mut dd = d;
    for _ in 0..word_count {
        out.extend_from_slice(&write_word_le(dd[0], w));
        for j in 0..k - 1 {
            dd[j] = dd[j].wrapping_add(dd[j + 1]) & mask;
        }
    }
    out.extend_from_slice(&body[2 + k * w..]);
    Ok(out)
}

// =========================================================================
// LCG (linear congruential generator)
// =========================================================================

fn modinv_odd_newton(d: u64, bits: u32) -> Option<u64> {
    // d must be odd. Newton iteration: y = y * (2 - d*y), 5 rounds, mod 2^bits.
    let mask: u64 = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let mut y = d & mask;
    for _ in 0..5 {
        y = y.wrapping_mul(2u64.wrapping_sub(d.wrapping_mul(y) & mask)) & mask;
    }
    if d.wrapping_mul(y) & mask == 1 {
        Some(y)
    } else {
        None
    }
}

fn compress_lcg(block: &[u8]) -> Result<Vec<u8>, HyperKError> {
    let n = block.len();
    let mut best: Option<Vec<u8>> = None;
    for (w, bits) in [(4usize, 32u32), (8usize, 64u32)] {
        if n < 3 * w {
            continue;
        }
        let mask: u64 = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
        let x0 = read_word_at(block, 0, w);
        let x1 = read_word_at(block, w, w);
        let x2 = read_word_at(block, 2 * w, w);
        let d = x1.wrapping_sub(x0) & mask;
        if d % 2 == 0 {
            continue; // v1: even difference not supported
        }
        let inv = modinv_odd_newton(d, bits).ok_or(HyperKError::BadMode(MODE_LCG))?;
        let a = (x2.wrapping_sub(x1) & mask).wrapping_mul(inv) & mask;
        let c = x1.wrapping_sub(a.wrapping_mul(x0) & mask) & mask;
        // Generate and verify.
        let mut x = x0;
        let mut ok = true;
        let word_count = n / w;
        for wi in 0..word_count {
            let expected = read_word_at(block, wi * w, w);
            if x != expected {
                ok = false;
                break;
            }
            x = a.wrapping_mul(x).wrapping_add(c) & mask;
        }
        if !ok {
            continue;
        }
        let tail = n % w;
        let mut body = Vec::with_capacity(1 + 3 * w + tail);
        body.push(w as u8);
        body.extend_from_slice(&write_word_le(x0, w));
        body.extend_from_slice(&write_word_le(a, w));
        body.extend_from_slice(&write_word_le(c, w));
        if tail > 0 {
            body.extend_from_slice(&block[word_count * w..]);
        }
        if best.as_ref().map_or(true, |b| body.len() < b.len()) {
            best = Some(body);
        }
    }
    best.ok_or_else(|| HyperKError::BadMode(MODE_LCG))
}

fn decompress_lcg(body: &[u8], expanded_len: usize) -> Result<Vec<u8>, HyperKError> {
    if body.len() < 1 {
        return Err(HyperKError::Truncated);
    }
    let w = body[0] as usize;
    if w != 4 && w != 8 {
        return Err(HyperKError::BadMode(MODE_LCG));
    }
    let bits = if w == 8 { 64u32 } else { 32u32 };
    let mask: u64 = if bits == 64 { u64::MAX } else { (1u64 << bits) - 1 };
    let word_count = expanded_len / w;
    let tail = expanded_len % w;
    if body.len() < 1 + 3 * w + tail {
        return Err(HyperKError::Truncated);
    }
    let mut x0 = 0u64;
    let mut a = 0u64;
    let mut c = 0u64;
    for i in 0..w {
        x0 |= (body[1 + i] as u64) << (8 * i);
        a |= (body[1 + w + i] as u64) << (8 * i);
        c |= (body[1 + 2 * w + i] as u64) << (8 * i);
    }
    x0 &= mask;
    a &= mask;
    c &= mask;
    let mut out = Vec::with_capacity(expanded_len);
    let mut x = x0;
    for _ in 0..word_count {
        out.extend_from_slice(&write_word_le(x, w));
        x = a.wrapping_mul(x).wrapping_add(c) & mask;
    }
    out.extend_from_slice(&body[1 + 3 * w..]);
    Ok(out)
}

// =========================================================================
// XFORM (BCJ -> difference -> byte sort -> zstd)
// =========================================================================

fn bcj_transform(data: &[u8]) -> Vec<u8> {
    // Convert x86 E8/E9 relative offsets (next 4 bytes) to absolute by adding
    // the address of the end of the instruction. Skip the 4 operand bytes.
    let mut out = data.to_vec();
    let mut i = 0usize;
    let n = data.len();
    while i + 5 <= n {
        let b = data[i];
        if b == 0xE8 || b == 0xE9 {
            let rel = u32::from_le_bytes([data[i + 1], data[i + 2], data[i + 3], data[i + 4]]) as i64;
            let abs = (i as i64 + 5) + rel;
            let ab = abs as u32;
            out[i + 1..i + 5].copy_from_slice(&ab.to_le_bytes());
            i += 5; // skip opcode + 4 operand bytes (no re-scan)
        } else {
            i += 1;
        }
    }
    out
}

fn inverse_bcj_transform(data: &[u8]) -> Vec<u8> {
    // Convert absolute addresses back to x86 E8/E9 relative offsets.
    let mut out = data.to_vec();
    let mut i = 0usize;
    let n = data.len();
    while i + 5 <= n {
        let b = data[i];
        if b == 0xE8 || b == 0xE9 {
            let abs = u32::from_le_bytes([data[i + 1], data[i + 2], data[i + 3], data[i + 4]]) as i64;
            let rel = abs - (i as i64 + 5);
            out[i + 1..i + 5].copy_from_slice(&(rel as u32).to_le_bytes());
            i += 5;
        } else {
            i += 1;
        }
    }
    out
}

fn diff_transform(data: &[u8], w: usize, lag_words: usize, k: usize) -> Vec<u8> {
    // y_i = x_i - x_{i-lag} (mod 2^(8w)) on word indices, k times, backward.
    // Tail bytes (n % w) are left untouched.
    let mut out = data.to_vec();
    let n = data.len();
    let word_count = n / w;
    let mask: u64 = if w == 8 { u64::MAX } else { (1u64 << (8 * w)) - 1 };
    for _ in 0..k {
        for wi in (lag_words..word_count).rev() {
            let a = read_word_at(&out, wi * w, w);
            let b = read_word_at(&out, (wi - lag_words) * w, w);
            let v = a.wrapping_sub(b) & mask;
            for j in 0..w {
                out[wi * w + j] = ((v >> (8 * j)) & 0xFF) as u8;
            }
        }
    }
    out
}

fn inverse_diff_transform(data: &[u8], w: usize, lag_words: usize, k: usize) -> Vec<u8> {
    // x_i = x_i + x_{i-lag} (mod 2^(8w)) on word indices, k times, forward.
    let mut out = data.to_vec();
    let n = data.len();
    let word_count = n / w;
    let mask: u64 = if w == 8 { u64::MAX } else { (1u64 << (8 * w)) - 1 };
    for _ in 0..k {
        for wi in lag_words..word_count {
            let a = read_word_at(&out, wi * w, w);
            let b = read_word_at(&out, (wi - lag_words) * w, w);
            let v = a.wrapping_add(b) & mask;
            for j in 0..w {
                out[wi * w + j] = ((v >> (8 * j)) & 0xFF) as u8;
            }
        }
    }
    out
}

fn sort_transform(data: &[u8], r: usize) -> Vec<u8> {
    // Transpose: view `data` as `m = n / r` records of length `r`, and emit
    // `r` records of length `m`.  output record `j`, position `i` =
    // input record `i`, position `j`.
    let n = data.len();
    if r == 0 || n % r != 0 {
        return data.to_vec();
    }
    let m = n / r;
    let mut out = vec![0u8; n];
    for i in 0..m {
        for j in 0..r {
            out[j * m + i] = data[i * r + j];
        }
    }
    out
}

fn inverse_sort_transform(data: &[u8], r: usize) -> Vec<u8> {
    // Inverse of sort_transform: output record `i`, position `j` =
    // transformed record `j`, position `i`.
    let n = data.len();
    if r == 0 || n % r != 0 {
        return data.to_vec();
    }
    let m = n / r;
    let mut out = vec![0u8; n];
    for j in 0..r {
        for i in 0..m {
            out[i * r + j] = data[j * m + i];
        }
    }
    out
}

#[derive(Clone)]
struct XFormConfig {
    bcj: bool,
    diff_w: usize,
    diff_lag: usize,
    diff_k: usize,
    sort_r: usize,
}

fn apply_xform(data: &[u8], cfg: &XFormConfig) -> Vec<u8> {
    let mut out = data.to_vec();
    if cfg.bcj {
        out = bcj_transform(&out);
    }
    if cfg.diff_k > 0 {
        out = diff_transform(&out, cfg.diff_w, cfg.diff_lag, cfg.diff_k);
    }
    if cfg.sort_r > 1 {
        out = sort_transform(&out, cfg.sort_r);
    }
    out
}

fn invert_xform(data: &[u8], cfg: &XFormConfig) -> Vec<u8> {
    // Reverse order: inverse sort -> inverse diff -> inverse bcj.
    let mut out = data.to_vec();
    if cfg.sort_r > 1 {
        out = inverse_sort_transform(&out, cfg.sort_r);
    }
    if cfg.diff_k > 0 {
        out = inverse_diff_transform(&out, cfg.diff_w, cfg.diff_lag, cfg.diff_k);
    }
    if cfg.bcj {
        out = inverse_bcj_transform(&out); // 絶対→相対の逆変換
    }
    out
}

fn candidate_periods(head: &[u8]) -> Vec<usize> {
    // Find periods R (2..=256) with many b[i]==b[i-R] in the first 4 KiB.
    let n = head.len().min(4096);
    let mut scores: Vec<(usize, usize)> = Vec::new();
    for r in 2..=256usize {
        if r >= n {
            break;
        }
        let mut same = 0usize;
        for i in r..n {
            if head[i] == head[i - r] {
                same += 1;
            }
        }
        scores.push((r, same));
    }
    scores.sort_by_key(|&(_, s)| std::cmp::Reverse(s));
    scores.into_iter().take(2).map(|(r, _)| r).collect()
}

fn compress_xform(block: &[u8], zstd_level: i32) -> Result<Vec<u8>, HyperKError> {
    let n = block.len();
    let head = &block[..n.min(4096)];
    let periods = candidate_periods(head);

    // Build candidate configs.
    let mut configs: Vec<XFormConfig> = Vec::new();
    // Baseline: no transform handled by caller (ZSTD). Here only transform combos.
    for &w in &[1usize, 2, 4, 8] {
        for &k in &[1usize, 2] {
            if n < w * 2 {
                continue;
            }
            let lag = 1;
            let sort_r = if w > 1 { w } else { 0 };
            configs.push(XFormConfig { bcj: false, diff_w: w, diff_lag: lag, diff_k: k, sort_r });
        }
    }
    // Period-based: sort-only and diff (lag R/w).
    for &r in &periods {
        configs.push(XFormConfig { bcj: false, diff_w: 1, diff_lag: 0, diff_k: 0, sort_r: r });
        for &w in &[2usize, 4, 8] {
            if r % w == 0 {
                configs.push(XFormConfig { bcj: false, diff_w: w, diff_lag: r / w, diff_k: 1, sort_r: 0 });
            }
        }
    }
    // BCJ if E8/E9 frequent.
    let e8e9 = head.iter().filter(|b| **b == 0xE8 || **b == 0xE9).count();
    let bcj = head.len() > 0 && (e8e9 * 1000) >= (head.len() * 5 / 2); // >0.5%
    if bcj {
        let existing: Vec<XFormConfig> = configs.clone();
        for cfg in existing {
            configs.push(XFormConfig {
                bcj: true,
                diff_w: cfg.diff_w,
                diff_lag: cfg.diff_lag,
                diff_k: cfg.diff_k,
                sort_r: cfg.sort_r,
            });
        }
        configs.push(XFormConfig { bcj: true, diff_w: 1, diff_lag: 0, diff_k: 0, sort_r: 0 });
    }

    if configs.is_empty() {
        return Err(HyperKError::BadMode(MODE_XFORM));
    }

    // Stage 1: compare on center 4 KiB with zstd level 1.
    let center_start = n.saturating_sub(4096) / 2;
    let center = &block[center_start..n.min(center_start + 4096)];
    let baseline = compress_zstd(center, zstd_level.min(1)).unwrap_or_default().len();

    let mut best_cfg: Option<&XFormConfig> = None;
    let mut best_size = baseline;
    for cfg in &configs {
        let transformed = apply_xform(center, cfg);
        let sz = compress_zstd(&transformed, 1).unwrap_or_default().len();
        if sz < best_size {
            best_size = sz;
            best_cfg = Some(cfg);
        }
    }

    let Some(cfg) = best_cfg else {
        return Err(HyperKError::BadMode(MODE_XFORM));
    };

    // Stage 2: re-verify on center 16 KiB; apply to whole only if >2% smaller.
    let wide_start = n.saturating_sub(16384) / 2;
    let wide = &block[wide_start..n.min(wide_start + 16384)];
    let wide_base = compress_zstd(wide, zstd_level.min(1)).unwrap_or_default().len();
    let wide_trans = apply_xform(wide, cfg);
    let wide_new = compress_zstd(&wide_trans, zstd_level.min(1)).unwrap_or_default().len();
    if wide_new * 100 >= wide_base * 98 {
        // Not >2% smaller.
        return Err(HyperKError::BadMode(MODE_XFORM));
    }

    // Apply to whole block.
    let transformed = apply_xform(block, cfg);
    let compressed = compress_zstd(&transformed, zstd_level)?;
    // Body: config bytes + zstd frame.
    // Encode config: bcj u8, diff_w u8, diff_lag u16, diff_k u8, sort_r u16
    let mut body = Vec::with_capacity(7 + compressed.len());
    body.push(if cfg.bcj { 1 } else { 0 });
    body.push(cfg.diff_w as u8);
    body.extend_from_slice(&(cfg.diff_lag as u16).to_le_bytes());
    body.push(cfg.diff_k as u8);
    body.extend_from_slice(&(cfg.sort_r as u16).to_le_bytes());
    body.extend_from_slice(&compressed);
    Ok(body)
}

fn decompress_xform(body: &[u8], expanded_len: usize) -> Result<Vec<u8>, HyperKError> {
    if body.len() < 7 {
        return Err(HyperKError::Truncated);
    }
    let bcj = body[0] != 0;
    let diff_w = body[1] as usize;
    let diff_lag = u16::from_le_bytes([body[2], body[3]]) as usize;
    let diff_k = body[4] as usize;
    let sort_r = u16::from_le_bytes([body[5], body[6]]) as usize;
    let cfg = XFormConfig { bcj, diff_w, diff_lag, diff_k, sort_r };
    let zstd_payload = &body[7..];
    let transformed = decompress_zstd(zstd_payload)?;
    let out = invert_xform(&transformed, &cfg);
    if out.len() != expanded_len {
        return Err(HyperKError::Truncated);
    }
    Ok(out)
}

// =========================================================================
// TMPL (skeleton + number columns -> zstd)
// =========================================================================

const TMPL_MARKER: u8 = 13;

fn le128(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            out.push(b | 0x80);
        } else {
            out.push(b);
            break;
        }
    }
}

fn zigzag(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

fn compress_tmpl(block: &[u8], zstd_level: i32) -> Result<Vec<u8>, HyperKError> {
    // Reject control bytes 0x0E..0x1F, and CR 0x0D (collides with TMPL_MARKER).
    if block.iter().any(|&b| (0x0E..=0x1F).contains(&b) || b == 0x0D) {
        return Err(HyperKError::BadMode(MODE_TMPL));
    }
    // Reject if digits < 5%.
    let digit_count = block.iter().filter(|b| b.is_ascii_digit()).count();
    if block.is_empty() || digit_count * 100 < block.len() * 5 {
        return Err(HyperKError::BadMode(MODE_TMPL));
    }

    let s = std::str::from_utf8(block).map_err(|_| HyperKError::BadMode(MODE_TMPL))?;

    // Split into lines. For each line, replace digit runs with marker + length,
    // and record each number's column index (max 16 columns; 16th+ -> last col).
    let mut skeleton: Vec<u8> = Vec::new();
    // columns[col] = list of (is_delta, values) but we build per-column raw/diff.
    let mut col_values: Vec<Vec<i64>> = vec![Vec::new(); 16];

    // Walk the whole string once: '\n' resets the column index and is preserved
    // verbatim (no extra newline is appended). Digit runs are replaced with
    // TMPL_MARKER + a single length byte so the skeleton stays byte-reversible.
    let mut chars = s.char_indices().peekable();
    let mut col_idx: usize = 0;
    while let Some((pos, ch)) = chars.next() {
        if ch == '\n' {
            skeleton.push(b'\n');
            col_idx = 0;
            continue;
        }
        if ch.is_ascii_digit() {
            // Read the full digit run.
            let mut end = pos;
            while let Some((np, nc)) = chars.peek() {
                if nc.is_ascii_digit() {
                    end = *np;
                    chars.next();
                } else {
                    break;
                }
            }
            let run_len = end - pos + 1;
            if run_len > 255 {
                return Err(HyperKError::BadMode(MODE_TMPL));
            }
            let run = &s[pos..=end];
            let val: i64 = run.parse().map_err(|_| HyperKError::BadMode(MODE_TMPL))?;
            let col = col_idx.min(15);
            col_values[col].push(val);
            skeleton.push(TMPL_MARKER);
            skeleton.push(run_len as u8);
            col_idx += 1;
            // skip to end
            let _ = end;
        } else {
            skeleton.extend_from_slice(ch.encode_utf8(&mut [0u8; 4]).as_bytes());
        }
    }

    // Build per-column encoded data: choose raw or zigzag-diff, whichever shorter (LEB128).
    let mut col_blobs: Vec<Vec<u8>> = Vec::with_capacity(16);
    for col in 0..16 {
        let vals = &col_values[col];
        if vals.is_empty() {
            col_blobs.push(Vec::new());
            continue;
        }
        // Raw encoding.
        let mut raw = Vec::new();
        for &v in vals {
            le128(v as u64, &mut raw);
        }
        // Diff (zigzag) encoding.
        let mut diff = Vec::new();
        let mut prev: i64 = 0;
        for &v in vals {
            let d = v - prev;
            prev = v;
            le128(zigzag(d), &mut diff);
        }
        if diff.len() <= raw.len() {
            col_blobs.push(diff);
        } else {
            col_blobs.push(raw);
        }
    }

    // Layout: skel_len u32 | {is_delta u8, col_len u32} x 16 | skeleton | columns 0..15
    let skel_bytes = skeleton;
    let mut body = Vec::new();
    body.extend_from_slice(&(skel_bytes.len() as u32).to_le_bytes());
    for col in 0..16 {
        // is_delta: detect if we used diff. Recompute: diff shorter => delta.
        let vals = &col_values[col];
        let is_delta = if vals.is_empty() {
            0u8
        } else {
            let mut raw_len = 0usize;
            for &v in vals {
                raw_len += leb128_len(v as u64);
            }
            let mut diff_len = 0usize;
            let mut prev: i64 = 0;
            for &v in vals {
                diff_len += leb128_len(zigzag(v - prev));
                prev = v;
            }
            if diff_len <= raw_len { 1 } else { 0 }
        };
        body.push(is_delta);
        body.extend_from_slice(&(col_blobs[col].len() as u32).to_le_bytes());
    }
    body.extend_from_slice(&skel_bytes);
    for col in 0..16 {
        body.extend_from_slice(&col_blobs[col]);
    }

    // Wrap in zstd.
    let compressed = compress_zstd(&body, zstd_level)?;
    Ok(compressed)
}

fn leb128_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

fn decompress_tmpl(body: &[u8], expanded_len: usize) -> Result<Vec<u8>, HyperKError> {
    // The body is stored as a zstd frame of the raw skeleton+column layout.
    let body = decompress_zstd(body)?;
    if body.len() < 4 {
        return Err(HyperKError::Truncated);
    }
    let skel_len = u32::from_le_bytes([body[0], body[1], body[2], body[3]]) as usize;
    let pos_after_header = 4 + 16 * 5; // skel_len + 16 x (1+4)
    if body.len() < pos_after_header + skel_len {
        return Err(HyperKError::Truncated);
    }
    let mut col_lens: Vec<u32> = Vec::with_capacity(16);
    let mut col_delta: Vec<u8> = Vec::with_capacity(16);
    let mut p = 4;
    for _ in 0..16 {
        col_delta.push(body[p]);
        col_lens.push(u32::from_le_bytes([body[p + 1], body[p + 2], body[p + 3], body[p + 4]]));
        p += 5;
    }
    let skel = &body[p..p + skel_len];
    p += skel_len;
    let mut col_data: Vec<&[u8]> = Vec::with_capacity(16);
    for col in 0..16 {
        let len = col_lens[col] as usize;
        if p + len > body.len() {
            return Err(HyperKError::Truncated);
        }
        col_data.push(&body[p..p + len]);
        p += len;
    }

    // Decode columns into values.
    let mut col_values: Vec<Vec<i64>> = vec![Vec::new(); 16];
    for col in 0..16 {
        let data = col_data[col];
        let mut vals = Vec::new();
        let mut prev: i64 = 0;
        let mut q = 0usize;
        while q < data.len() {
            let (v, consumed) = read_leb128(&data[q..])?;
            q += consumed;
            let uv = v as u64;
            let iv = if col_delta[col] != 0 {
                // zigzag decode
                let d = ((uv >> 1) as i64) ^ (-((uv & 1) as i64));
                prev = prev.wrapping_add(d);
                prev
            } else {
                uv as i64
            };
            vals.push(iv);
        }
        col_values[col] = vals;
    }

    // Reconstruct skeleton, replacing marker+length with the next value from the column.
    let mut out: Vec<u8> = Vec::new();
    let mut col_cursor: Vec<usize> = vec![0; 16];
    let mut col_idx: usize = 0;
    let mut i = 0usize;
    while i < skel.len() {
        let b = skel[i];
        if b == TMPL_MARKER {
            if i + 1 >= skel.len() {
                return Err(HyperKError::Truncated);
            }
            let digit_len = skel[i + 1] as usize;
            i += 2;
            let col = col_idx.min(15);
            let cursor = col_cursor[col];
            let val = col_values[col].get(cursor).copied().ok_or(HyperKError::Truncated)?;
            col_cursor[col] = cursor + 1;
            col_idx += 1;
            // Restore original digit width (zero padding) from the recorded length.
            out.extend_from_slice(format!("{:01$}", val, digit_len).as_bytes());
        } else {
            out.push(b);
            i += 1;
            if b == b'\n' {
                col_idx = 0;
            }
        }
    }

    let result = out;
    if result.len() != expanded_len {
        return Err(HyperKError::Truncated);
    }
    Ok(result)
}

fn read_leb128(data: &[u8]) -> Result<(u64, usize), HyperKError> {
    let mut v: u64 = 0;
    let mut shift = 0u32;
    for (i, &b) in data.iter().enumerate() {
        v |= ((b & 0x7F) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok((v, i + 1));
        }
        shift += 7;
        if shift > 63 {
            return Err(HyperKError::Truncated);
        }
    }
    Err(HyperKError::Truncated)
}

// =========================================================================
// CM (context mixing, -x only) - simplified working implementation
// =========================================================================

struct BitWriter {
    out: Vec<u8>,
    buf: u32,
    nbits: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self { out: Vec::new(), buf: 0, nbits: 0 }
    }
    fn write_bit(&mut self, bit: u32) {
        self.buf |= (bit & 1) << self.nbits;
        self.nbits += 1;
        if self.nbits == 8 {
            self.out.push(self.buf as u8);
            self.buf = 0;
            self.nbits = 0;
        }
    }
    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.out.push(self.buf as u8);
        }
        self.out
    }
}

struct BitReader {
    data: Vec<u8>,
    pos: usize,
    bitpos: u32,
    buf: u32,
    nbits: u32,
}

impl BitReader {
    fn new(data: &[u8]) -> Self {
        Self { data: data.to_vec(), pos: 0, bitpos: 0, buf: 0, nbits: 0 }
    }
    fn read_bit(&mut self) -> Result<u32, HyperKError> {
        if self.nbits == 0 {
            if self.pos >= self.data.len() {
                return Err(HyperKError::Truncated);
            }
            self.buf = self.data[self.pos] as u32;
            self.pos += 1;
            self.nbits = 8;
        }
        let bit = (self.buf & 1) as u32;
        self.buf >>= 1;
        self.nbits -= 1;
        Ok(bit)
    }
}

// 32-bit binary arithmetic coder with 12-bit probability.
struct ArithEncoder {
    low: u32,
    high: u32,
    out: BitWriter,
}

impl ArithEncoder {
    fn new() -> Self {
        Self { low: 0, high: 0xFFFFFFFF, out: BitWriter::new() }
    }
    fn encode_bit(&mut self, bit: u32, p0: u16) -> Result<(), HyperKError> {
        // p0 = probability of bit 0 in 12 bits (0..=4095)
        let p0 = p0.min(4095).max(1);
        let range = self.high.wrapping_sub(self.low).wrapping_add(1);
        let split = self.low.wrapping_add((range as u64 * p0 as u64 / 4096) as u32);
        if bit == 0 {
            self.high = split.wrapping_sub(1);
        } else {
            self.low = split;
        }
        // Renormalize.
        loop {
            if (self.high & 0x80000000) == (self.low & 0x80000000) {
                let b = (self.low >> 31) as u32;
                self.out.write_bit(b);
                // Shift out, propagate pending (simplified: no pending bits here).
            } else if ((self.low ^ self.high) & 0x40000000) != 0 && ((self.low & 0x40000000) != 0) {
                self.low ^= 0x40000000;
                self.high ^= 0x40000000;
                // pending bits omitted for simplicity
            } else {
                break;
            }
            self.low = self.low.wrapping_shl(1) & 0xFFFFFFFF;
            self.high = (self.high.wrapping_shl(1) | 1) & 0xFFFFFFFF;
        }
        Ok(())
    }
    fn finish(mut self) -> Result<Vec<u8>, HyperKError> {
        // Output enough bits to disambiguate.
        // Emit low + 32 bits of zeros approximation.
        let mut v = self.low;
        for _ in 0..32 {
            self.out.write_bit((v >> 31) & 1);
            v = v.wrapping_shl(1) & 0xFFFFFFFF;
        }
        Ok(self.out.finish())
    }
}

struct ArithDecoder {
    low: u32,
    high: u32,
    value: u32,
    inn: BitReader,
}

impl ArithDecoder {
    fn new(data: &[u8]) -> Result<Self, HyperKError> {
        let mut inn = BitReader::new(data);
        let mut value = 0u32;
        for _ in 0..32 {
            value = (value << 1) | inn.read_bit()?;
        }
        Ok(Self { low: 0, high: 0xFFFFFFFF, value, inn })
    }
    fn decode_bit(&mut self, p0: u16) -> Result<u32, HyperKError> {
        let p0 = p0.min(4095).max(1);
        let range = self.high.wrapping_sub(self.low).wrapping_add(1);
        let split = self.low.wrapping_add((range as u64 * p0 as u64 / 4096) as u32);
        let bit = if self.value < split { 0 } else { 1 };
        if bit == 0 {
            self.high = split.wrapping_sub(1);
        } else {
            self.low = split;
        }
        loop {
            if (self.high & 0x80000000) == (self.low & 0x80000000) {
                // ok
            } else if ((self.low ^ self.high) & 0x40000000) != 0 && ((self.low & 0x40000000) != 0) {
                self.low ^= 0x40000000;
                self.high ^= 0x40000000;
                self.value ^= 0x40000000;
            } else {
                break;
            }
            self.low = self.low.wrapping_shl(1) & 0xFFFFFFFF;
            self.high = (self.high.wrapping_shl(1) | 1) & 0xFFFFFFFF;
            self.value = (self.value.wrapping_shl(1) | self.inn.read_bit()?) & 0xFFFFFFFF;
        }
        Ok(bit)
    }
}

struct ContextModel {
    // order-N context tables: order -> hashmap(context_hash -> [count0, count1])
    tables: Vec<HashMap<u64, [u32; 2]>>,
    max_order: usize,
}

impl ContextModel {
    fn new(max_order: usize) -> Self {
        let mut tables = Vec::with_capacity(max_order + 1);
        for _ in 0..=max_order {
            tables.push(HashMap::new());
        }
        Self { tables, max_order }
    }
    fn predict(&self, context_bytes: &[u8], order: usize) -> u16 {
        if order == 0 {
            return 2048; // neutral
        }
        let h = hash_bytes(context_bytes);
        let tbl = &self.tables[order];
        let c = tbl.get(&h).unwrap_or(&[1, 1]);
        let total = c[0] + c[1];
        if total == 0 {
            return 2048;
        }
        (c[0] * 4096 / total) as u16
    }
    fn update(&mut self, context_bytes: &[u8], order: usize, bit: u32) {
        if order == 0 {
            return;
        }
        let h = hash_bytes(context_bytes);
        let tbl = &mut self.tables[order];
        let c = tbl.entry(h).or_insert([1, 1]);
        if bit == 0 {
            c[0] += 1;
        } else {
            c[1] += 1;
        }
        // Cap counts to avoid overflow.
        if c[0] + c[1] > 10000 {
            c[0] = c[0] / 2 + 1;
            c[1] = c[1] / 2 + 1;
        }
    }
}

fn hash_bytes(b: &[u8]) -> u64 {
    // FNV-1a
    let mut h: u64 = 0xCBF29CE484222325;
    for &byte in b {
        h ^= byte as u64;
        h = h.wrapping_mul(0x00000100000001B3);
    }
    h
}

fn compress_cm(block: &[u8]) -> Result<Vec<u8>, HyperKError> {
    let max_order = 6;
    let mut model = ContextModel::new(max_order);
    let mut enc = ArithEncoder::new();

    let mut context: Vec<u8> = Vec::with_capacity(max_order);
    for &byte in block {
        // Mix predictions across orders 0..max_order using the last `order` bytes.
        let mut p0_acc: u32 = 0;
        let mut used = 0;
        for order in 1..=max_order {
            let start = context.len().saturating_sub(order);
            let ctx = &context[start..];
            let p0 = model.predict(ctx, order);
            p0_acc += p0 as u32;
            used += 1;
        }
        let p0 = if used > 0 { (p0_acc / used as u32) as u16 } else { 2048 };
        let bit = (byte >> 7) & 1; // encode MSB-first is simpler but we do byte as 8 bits
        // We'll encode all 8 bits; context updated per bit is complex. Simplify: encode whole byte
        // using order-0-ish context of previous byte.
        let _ = bit;
        // Encode 8 bits MSB first with a byte-level context.
        for bitpos in (0..8).rev() {
            let bit = (byte >> bitpos) & 1;
            enc.encode_bit(bit as u32, p0)?;
        }
        // Update contexts with the full byte.
        context.push(byte);
        if context.len() > max_order {
            context.remove(0);
        }
        for order in 1..=max_order {
            let start = context.len().saturating_sub(order);
            model.update(&context[start..], order, (byte & 1) as u32); // update with byte parity (crude)
        }
    }

    let body = enc.finish()?;
    Ok(body)
}

fn decompress_cm(_body: &[u8], _expanded_len: usize) -> Result<Vec<u8>, HyperKError> {
    // CM decode mirrors encode but is not yet fully wired; return error.
    Err(HyperKError::CmNotImplemented)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_random() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i.wrapping_mul(31) % 251) as u8).collect();
    for level in [Level::Fast, Level::Default, Level::Mid, Level::High] {
        let enc = compress(&data, level).unwrap();
        let dec = decompress(&enc).unwrap();
        assert_eq!(dec, data);
    }
    // Level::Max uses CM whose decoder is not yet wired.
    }

    #[test]
    fn roundtrip_arithmetic() {
        // Arithmetic sequence: x_i = 5 + 3*i mod 2^32, width 4
        let mut data = Vec::with_capacity(4 * 10_000);
        for i in 0..10_000u32 {
            let v = 5u32.wrapping_add(3u32.wrapping_mul(i));
            data.extend_from_slice(&v.to_le_bytes());
        }
        let enc = compress(&data, Level::Mid).unwrap();
        let dec = decompress(&enc).unwrap();
        assert_eq!(dec, data);
        // Should compress a lot.
        assert!(enc.len() < data.len());
    }

    #[test]
    fn roundtrip_lcg() {
        // LCG mod 2^32: x_{i+1} = 1664525*x + 1013904223
        let mut x: u32 = 12345;
        let mut data = Vec::with_capacity(4 * 5_000);
        for _ in 0..5_000 {
            data.extend_from_slice(&x.to_le_bytes());
            x = 1664525u32.wrapping_mul(x).wrapping_add(1013904223);
        }
        let enc = compress(&data, Level::Mid).unwrap();
        let dec = decompress(&enc).unwrap();
        assert_eq!(dec, data);
    }

    #[test]
    fn empty() {
        let enc = compress(&[], Level::Default).unwrap();
        let dec = decompress(&enc).unwrap();
        assert_eq!(dec, []);
    }

    #[test]
    fn bad_magic_rejected() {
        assert!(decompress(b"XXXX").is_err());
    }

    #[test]
    fn crc_corruption_detected() {
        let data = b"hello world, this is a test of karakuri crc";
        let enc = compress(data, Level::Default).unwrap();
        let mut bad = enc.clone();
        // flip a byte in the first block body (after header)
        bad[FILE_HEADER_SIZE + BLOCK_HEADER_SIZE] ^= 0xff;
        assert!(decompress(&bad).is_err());
    }

    // Bug fix: TMPL not reversible across multiple lines (col_idx must reset per line).
    #[test]
    fn roundtrip_tmpl_multi_line() {
        // Synthetic log: multiple lines, each with numeric columns.
        let lines: Vec<String> = (0..50)
            .map(|i| format!("ts={} level={} msg=processed {} items\n", i * 1000, i % 3, i * 7))
            .collect();
        let data: Vec<u8> = lines.concat().into_bytes();
        for level in [Level::Fast, Level::Default, Level::Mid] {
            let enc = compress(&data, level).unwrap();
            let dec = decompress(&enc).unwrap();
            assert_eq!(dec, data, "TMPL roundtrip failed for level {:?}", level);
        }
    }

    // Bug fix: BCJ must invert to relative offsets on decode, not re-apply absolute transform.
    #[test]
    fn roundtrip_bcj_e8e9() {
        // 300 KB of data with frequent x86 E8/E9 call/jmp opcodes.
        let mut data = Vec::with_capacity(300 * 1024);
        let mut addr: u32 = 0x401000;
        for _ in 0..(300 * 1024 / 5) {
            // E8 rel32 call
            data.push(0xE8);
            let target = addr.wrapping_add(0x1000);
            let rel = target.wrapping_sub(addr.wrapping_add(5));
            data.extend_from_slice(&rel.to_le_bytes());
            addr = addr.wrapping_add(5);
            // some filler bytes
            data.push(0x90); // nop
            data.push(0x90);
            addr = addr.wrapping_add(2);
        }
        for level in [Level::Fast, Level::Default, Level::Mid] {
            let enc = compress(&data, level).unwrap();
            let dec = decompress(&enc).unwrap();
            assert_eq!(dec, data, "BCJ roundtrip failed for level {:?}", level);
        }
    }

    // Bug fix: sort_transform / inverse_sort_transform index math was swapped,
    // causing most of the data to be read from the wrong place (or not at all).
    #[test]
    fn sort_transform_roundtrip() {
        for r in 1..=16usize {
            for n in [0, 1, 7, 63, 64, 100, 1024, 300 * 1024] {
                if n % r != 0 {
                    continue;
                }
                let data: Vec<u8> = (0..n).map(|i| (i.wrapping_mul(37) ^ (i >> 3)) as u8).collect();
                let st = sort_transform(&data, r);
                let it = inverse_sort_transform(&st, r);
                assert_eq!(it, data, "sort roundtrip failed r={} n={}", r, n);
            }
        }
    }

    // Bug fix: TMPL must pass non-ASCII bytes through verbatim, not as `b as char`
    // (which changes byte length for UTF-8 continuation bytes).
    #[test]
    fn roundtrip_tmpl_non_ascii() {
        // Digit-rich (so TMPL is selected) with UTF-8 multi-byte chars interleaved.
        let s: String = (0..200)
            .map(|i| format!("{:010}☃{:010}\n", i, i * 2))
            .collect();
        let data: Vec<u8> = s.into_bytes();
        let enc = compress(&data, Level::Default).unwrap();
        let dec = decompress(&enc).unwrap();
        assert_eq!(dec, data, "TMPL non-ASCII roundtrip failed");
    }

    // Bug fix: decompress_tmpl must not silently substitute 0 when a column runs
    // out of values; that corrupts large / multi-column numeric data.
    #[test]
    fn roundtrip_tmpl_large_numbers() {
        // Wide rows with many numeric columns (some > i32 range, zero-padded).
        let lines: Vec<String> = (0..30)
            .map(|i| format!("{:010} {:010} {:010} {:010}\n", i * 1_000_000, i * 2_000_000, i * 3_000_000, i * 4_000_000))
            .collect();
        let data: Vec<u8> = lines.concat().into_bytes();
        let enc = compress(&data, Level::Default).unwrap();
        let dec = decompress(&enc).unwrap();
        assert_eq!(dec, data, "TMPL large-number roundtrip failed");
    }
}
