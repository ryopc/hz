//! Archive reader (§3.4 of the plan).
//!
//! Reads v1 and v2 archives. v2 uses a chunk table for O(1) chunk lookup and
//! streams extraction chunk-by-chunk (no full-file Vec). v1 is read-only and
//! walks fixed blocks sequentially. Every chunk/block is verified on read
//! (BLAKE3 for v2, xxh64 for v1). A missing/truncated footer can be recovered
//! by scanning backward for the last valid "HZ1E".

use crate::{
    chunk::{decompress_chunk, Codec},
    format::*,
    Error,
};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

pub struct Reader {
    path: PathBuf,
    version: u16,
    entries: HashMap<String, Entry>,
    file_records: HashMap<String, FileRecord>,
    // v2 chunk table (indexed by chunk_id)
    chunk_table: Vec<ChunkTableEntry>,
    // v1 sequential blocks (offset, header)
    v1_blocks: Vec<(u64, BlockHeaderV1)>,
    v1_index_offset: u64,
}

impl Reader {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        let len = std::fs::File::open(&path)
            .and_then(|f| f.metadata().map(|m| m.len()))
            .map_err(Error::Io)?;
        if len < FOOTER_SIZE as u64 {
            return Err(Error::Incomplete);
        }

        let footer = read_footer_at(&path, len)?;

        // Detect version from header.
        let mut file = std::fs::File::open(&path).map_err(Error::Io)?;
        let mut header_buf = [0u8; HEADER_SIZE];
        file.read_exact(&mut header_buf).map_err(Error::Io)?;
        if &header_buf[0..4] != MAGIC {
            return Err(Error::format("bad magic"));
        }
        let version = u16::from_le_bytes([header_buf[4], header_buf[5]]);

        match version {
            VERSION_V1 => Self::open_v1(&mut file, &path, &footer),
            VERSION_V2 => Self::open_v2(&mut file, &path, &footer),
            v => Err(Error::format(format!("unsupported version: {}", v))),
        }
    }

    fn open_v1(
        file: &mut std::fs::File,
        path: &Path,
        footer: &Footer,
    ) -> Result<Self, Error> {
        // Read + verify the zstd index.
        file.seek(SeekFrom::Start(footer.index_offset)).map_err(Error::Io)?;
        let mut index_comp = vec![0u8; footer.index_len as usize];
        file.read_exact(&mut index_comp).map_err(Error::Io)?;
        let index_hash = xxhash_rust::xxh64::xxh64(&index_comp, 0);
        if index_hash != footer.index_xxh64 {
            return Err(Error::Checksum(format!(
                "index xxh64 mismatch: expected {:016x}, got {:016x}",
                footer.index_xxh64, index_hash
            )));
        }
        let index_bytes = zstd::stream::decode_all(&index_comp[..]).map_err(Error::Io)?;

        let mut entries = HashMap::new();
        let mut pos = 0;
        while pos < index_bytes.len() {
            let e = IndexEntryV1::decode(&index_bytes, &mut pos)?;
            let mut chunks = Vec::new();
            if e.kind == Kind::File && e.block_count > 0 {
                // Precompute block offsets by walking from the first block.
                let mut block_off = walk_v1_block_offset(file, e.first_block)?;
                for i in 0..e.block_count {
                    let offset = block_off.0;
                    let bh = block_off.1.clone();
                    chunks.push(ChunkRef {
                        offset,
                        comp_len: bh.comp_len,
                        raw_len: bh.raw_len,
                        codec: bh.codec,
                        algo: HashAlgo::Xxh64,
                        xxh64: bh.xxh64,
                        blake3: [0u8; 32],
                    });
                    // advance to next block
                    if i + 1 < e.block_count {
                        block_off = advance_v1_block(file, block_off)?;
                    }
                }
            }
            entries.insert(
                e.path.clone(),
                Entry {
                    path: e.path,
                    kind: e.kind,
                    mode: e.mode,
                    mtime: e.mtime,
                    raw_size: e.raw_size,
                    chunks,
                },
            );
        }

        // Precompute all v1 blocks for test() full verification.
        let v1_blocks = collect_v1_blocks(file, footer.index_offset)?;

        Ok(Reader {
            path: path.to_path_buf(),
            version: VERSION_V1,
            entries,
            file_records: HashMap::new(),
            chunk_table: Vec::new(),
            v1_blocks,
            v1_index_offset: footer.index_offset,
        })
    }

    fn open_v2(
        file: &mut std::fs::File,
        path: &Path,
        footer: &Footer,
    ) -> Result<Self, Error> {
        file.seek(SeekFrom::Start(footer.index_offset)).map_err(Error::Io)?;
        let mut index_comp = vec![0u8; footer.index_len as usize];
        file.read_exact(&mut index_comp).map_err(Error::Io)?;
        let index_hash = xxhash_rust::xxh64::xxh64(&index_comp, 0);
        if index_hash != footer.index_xxh64 {
            return Err(Error::Checksum(format!(
                "index xxh64 mismatch: expected {:016x}, got {:016x}",
                footer.index_xxh64, index_hash
            )));
        }
        let index_bytes = zstd::stream::decode_all(&index_comp[..]).map_err(Error::Io)?;

        let mut pos = 0;
        let chunk_count = read_u32(&index_bytes, &mut pos)? as usize;
        let mut chunk_table = Vec::with_capacity(chunk_count);
        for _ in 0..chunk_count {
            chunk_table.push(ChunkTableEntry::decode(&index_bytes, &mut pos)?);
        }
        let file_count = read_u32(&index_bytes, &mut pos)? as usize;
        let mut entries = HashMap::new();
        let mut file_records = HashMap::new();
        for _ in 0..file_count {
            let fr = FileRecord::decode(&index_bytes, &mut pos)?;
            let mut chunks = Vec::with_capacity(fr.chunk_ids.len());
            for &cid in &fr.chunk_ids {
                let ce = chunk_table
                    .get(cid as usize)
                    .ok_or_else(|| Error::format(format!("chunk id {} out of range", cid)))?;
                chunks.push(ChunkRef {
                    offset: ce.offset,
                    comp_len: ce.comp_len,
                    raw_len: ce.raw_len,
                    codec: ce.codec,
                    algo: HashAlgo::Blake3,
                    xxh64: 0,
                    blake3: ce.blake3,
                });
            }
            file_records.insert(fr.path.clone(), fr.clone());
            entries.insert(
                fr.path.clone(),
                Entry {
                    path: fr.path,
                    kind: fr.kind,
                    mode: fr.mode,
                    mtime: fr.mtime,
                    raw_size: fr.raw_size,
                    chunks,
                },
            );
        }

        Ok(Reader {
            path: path.to_path_buf(),
            version: VERSION_V2,
            entries,
            file_records,
            chunk_table,
            v1_blocks: Vec::new(),
            v1_index_offset: 0,
        })
    }

    pub fn version(&self) -> u16 {
        self.version
    }

    pub fn entries(&self) -> &HashMap<String, Entry> {
        &self.entries
    }

    pub fn list(&self) -> Vec<&Entry> {
        let mut v: Vec<&Entry> = self.entries.values().collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }

    pub fn get(&self, path: &str) -> Option<&Entry> {
        self.entries.get(path)
    }

    /// v2 chunk table, indexed by chunk id.
    pub fn chunk_table(&self) -> &[ChunkTableEntry] {
        &self.chunk_table
    }

    /// v2 file record for a path (includes chunk ids).
    pub fn file_record(&self, path: &str) -> Option<&FileRecord> {
        self.file_records.get(path)
    }

    /// Stream the raw bytes of one entry to `out`, verifying every chunk.
    pub fn extract_to(&self, path: &str, out: &mut dyn Write) -> Result<(), Error> {
        let entry = self
            .entries
            .get(path)
            .ok_or_else(|| Error::format(format!("entry not found: {}", path)))?;
        let mut file = std::fs::File::open(&self.path).map_err(Error::Io)?;

        let mut remaining = entry.raw_size as usize;
        let mut chunk_idx = 0usize;
        let mut offset_in_chunk = 0usize;

        while remaining > 0 {
            if chunk_idx >= entry.chunks.len() {
                return Err(Error::Format(format!(
                    "entry {} runs out of chunks",
                    path
                )));
            }
            let cref = &entry.chunks[chunk_idx];
            match self.version {
                VERSION_V2 => {
                    let (record, payload) = read_v2_chunk(&mut file, cref.offset)?;
                    let raw = decompress_chunk(
                        &payload,
                        Codec::from_byte(record.codec)?,
                        record.raw_len,
                        &record.blake3,
                    )?;
                    if raw.len() != record.raw_len as usize {
                        return Err(Error::Format("chunk raw length mismatch".to_string()));
                    }
                    let start = offset_in_chunk;
                    let end = (start + remaining).min(raw.len());
                    out.write_all(&raw[start..end]).map_err(Error::Io)?;
                    remaining -= end - start;
                    if end == raw.len() {
                        chunk_idx += 1;
                        offset_in_chunk = 0;
                    } else {
                        offset_in_chunk = end;
                    }
                }
                VERSION_V1 => {
                    let (offset, bh) = self
                        .v1_blocks
                        .iter()
                        .nth(chunk_idx)
                        .cloned()
                        .ok_or_else(|| Error::format(format!("v1 block {} missing", chunk_idx)))?;
                    let (_, payload) = read_v1_block(&mut file, offset)?;
                    let raw = block_decompress_v1(
                        &payload,
                        bh.codec,
                        bh.raw_len,
                        bh.xxh64,
                    )?;
                    let start = offset_in_chunk;
                    let end = (start + remaining).min(raw.len());
                    out.write_all(&raw[start..end]).map_err(Error::Io)?;
                    remaining -= end - start;
                    if end == raw.len() {
                        chunk_idx += 1;
                        offset_in_chunk = 0;
                    } else {
                        offset_in_chunk = end;
                    }
                }
                _ => return Err(Error::format(format!("unsupported version: {}", self.version))),
            }
        }
        Ok(())
    }

    /// Buffer the full raw bytes of one entry (convenience for small reads).
    pub fn extract_entry(&self, path: &str) -> Result<Vec<u8>, Error> {
        let entry = self
            .entries
            .get(path)
            .ok_or_else(|| Error::format(format!("entry not found: {}", path)))?;
        let mut out = Vec::with_capacity(entry.raw_size as usize);
        self.extract_to(path, &mut out)?;
        Ok(out)
    }

    /// Verify every chunk/block checksum and the index (§3.4).
    pub fn test(&self) -> Result<(), Error> {
        match self.version {
            VERSION_V2 => {
                let mut file = std::fs::File::open(&self.path).map_err(Error::Io)?;
                for ce in &self.chunk_table {
                    let (record, payload) = read_v2_chunk(&mut file, ce.offset)?;
                    decompress_chunk(
                        &payload,
                        Codec::from_byte(record.codec)?,
                        record.raw_len,
                        &record.blake3,
                    )?;
                }
                Ok(())
            }
            VERSION_V1 => {
                let mut file = std::fs::File::open(&self.path).map_err(Error::Io)?;
                for (_offset, bh) in &self.v1_blocks {
                    let (_, payload) = read_v1_block(&mut file, *_offset)?;
                    block_decompress_v1(&payload, bh.codec, bh.raw_len, bh.xxh64)?;
                }
                Ok(())
            }
            _ => Err(Error::format(format!("unsupported version: {}", self.version))),
        }
    }
}

// ----- v1 helpers -----

fn walk_v1_block_offset(
    file: &mut std::fs::File,
    start_block: u32,
) -> Result<(u64, BlockHeaderV1), Error> {
    let mut pos = HEADER_SIZE as u64;
    for _ in 0..start_block {
        let bh = read_v1_block_header_at(file, pos)?;
        pos += V1_BLOCK_HEADER_SIZE as u64 + bh.comp_len as u64;
    }
    let bh = read_v1_block_header_at(file, pos)?;
    Ok((pos, bh))
}

fn advance_v1_block(
    file: &mut std::fs::File,
    (offset, bh): (u64, BlockHeaderV1),
) -> Result<(u64, BlockHeaderV1), Error> {
    let next = offset + V1_BLOCK_HEADER_SIZE as u64 + bh.comp_len as u64;
    let bh2 = read_v1_block_header_at(file, next)?;
    Ok((next, bh2))
}

fn collect_v1_blocks(
    file: &mut std::fs::File,
    index_offset: u64,
) -> Result<Vec<(u64, BlockHeaderV1)>, Error> {
    let mut blocks = Vec::new();
    let mut pos = HEADER_SIZE as u64;
    while pos < index_offset {
        let bh = read_v1_block_header_at(file, pos)?;
        let comp_len = bh.comp_len as u64;
        blocks.push((pos, bh));
        pos += V1_BLOCK_HEADER_SIZE as u64 + comp_len;
    }
    Ok(blocks)
}

fn read_v1_block_header_at(
    file: &mut std::fs::File,
    offset: u64,
) -> Result<BlockHeaderV1, Error> {
    file.seek(SeekFrom::Start(offset)).map_err(Error::Io)?;
    let mut buf = [0u8; V1_BLOCK_HEADER_SIZE];
    file.read_exact(&mut buf).map_err(Error::Io)?;
    BlockHeaderV1::decode(&buf)
}

fn read_v1_block(
    file: &mut std::fs::File,
    offset: u64,
) -> Result<(BlockHeaderV1, Vec<u8>), Error> {
    let bh = read_v1_block_header_at(file, offset)?;
    let mut payload = vec![0u8; bh.comp_len as usize];
    file.read_exact(&mut payload).map_err(Error::Io)?;
    Ok((bh, payload))
}

fn block_decompress_v1(
    payload: &[u8],
    codec: u8,
    raw_len: u32,
    expected_xxh64: u64,
) -> Result<Vec<u8>, Error> {
    let raw = match codec {
        0 => payload.to_vec(),
        1 => zstd::stream::decode_all(&payload[..]).map_err(|e| Error::Zstd(e.to_string()))?,
        b => return Err(Error::UnsupportedCodec(b)),
    };
    if raw.len() != raw_len as usize {
        return Err(Error::Format(format!(
            "block raw length mismatch: expected {}, got {}",
            raw_len,
            raw.len()
        )));
    }
    let hash = xxhash_rust::xxh64::xxh64(&raw, 0);
    if hash != expected_xxh64 {
        return Err(Error::Checksum(format!(
            "block xxh64 mismatch: expected {:016x}, got {:016x}",
            expected_xxh64, hash
        )));
    }
    Ok(raw)
}

// ----- v2 helpers -----

fn read_v2_chunk(
    file: &mut std::fs::File,
    offset: u64,
) -> Result<(ChunkRecord, Vec<u8>), Error> {
    file.seek(SeekFrom::Start(offset)).map_err(Error::Io)?;
    let mut buf = [0u8; CHUNK_HEADER_SIZE];
    file.read_exact(&mut buf).map_err(Error::Io)?;
    let record = ChunkRecord::decode(&buf)?;
    let mut payload = vec![0u8; record.comp_len as usize];
    file.read_exact(&mut payload).map_err(Error::Io)?;
    Ok((record, payload))
}

/// Read the footer at the end of the file. If the trailing footer is invalid,
/// scan backward for the last valid "HZ1E" (crash recovery).
fn read_footer_at(path: &Path, len: u64) -> Result<Footer, Error> {
    let mut file = std::fs::File::open(path).map_err(Error::Io)?;
    // Try the trailing footer first.
    if len >= FOOTER_SIZE as u64 {
        file.seek(SeekFrom::End(-(FOOTER_SIZE as i64))).map_err(Error::Io)?;
        let mut buf = [0u8; FOOTER_SIZE];
        file.read_exact(&mut buf).map_err(Error::Io)?;
        if let Ok(f) = Footer::decode(&buf) {
            if verify_footer_index(path, &f).is_ok() {
                return Ok(f);
            }
        }
    }
    // Recovery: scan backward for the last valid footer.
    recover_footer(path, len)
}

fn verify_footer_index(path: &Path, footer: &Footer) -> Result<(), Error> {
    let mut file = std::fs::File::open(path).map_err(Error::Io)?;
    file.seek(SeekFrom::Start(footer.index_offset)).map_err(Error::Io)?;
    let mut index_comp = vec![0u8; footer.index_len as usize];
    file.read_exact(&mut index_comp).map_err(Error::Io)?;
    let index_hash = xxhash_rust::xxh64::xxh64(&index_comp, 0);
    if index_hash != footer.index_xxh64 {
        return Err(Error::Checksum("index xxh64 mismatch".to_string()));
    }
    Ok(())
}

fn recover_footer(path: &Path, len: u64) -> Result<Footer, Error> {
    const MAGIC: &[u8; 4] = FOOTER_MAGIC;
    let mut file = std::fs::File::open(path).map_err(Error::Io)?;
    const BLOCK: u64 = 4096;
    let mut candidates: Vec<u64> = Vec::new();
    let mut buf = [0u8; BLOCK as usize + 4];
    let mut start = len;
    while start > 0 {
        let read_len = BLOCK.min(start);
        let read_start = start - read_len;
        file.seek(SeekFrom::Start(read_start)).map_err(Error::Io)?;
        file.read_exact(&mut buf[..read_len as usize]).map_err(Error::Io)?;
        // Search for MAGIC within this block (allowing it to straddle the boundary).
        let window = &buf[..read_len as usize];
        for i in 0..window.len().saturating_sub(3) {
            if &window[i..i + 4] == MAGIC {
                // Footer magic sits at footer offset 20..24, so footer starts at read_start + i - 20.
                // Add first to avoid underflow when read_start < 20.
                let footer_start = read_start.checked_add(i as u64).and_then(|b| b.checked_sub(20));
                if let Some(fs) = footer_start {
                    candidates.push(fs);
                }
            }
        }
        if start == read_len {
            break;
        }
        start = read_start;
    }
    // Verify candidates from highest offset downward.
    candidates.sort_unstable();
    candidates.dedup();
    for fs in candidates.iter().rev() {
        if *fs + FOOTER_SIZE as u64 > len {
            continue;
        }
        file.seek(SeekFrom::Start(*fs)).map_err(Error::Io)?;
        let mut buf = [0u8; FOOTER_SIZE];
        file.read_exact(&mut buf).map_err(Error::Io)?;
        if let Ok(f) = Footer::decode(&buf) {
            if verify_footer_index(path, &f).is_ok() {
                return Ok(f);
            }
        }
    }
    Err(Error::Incomplete)
}

/// Reject path components that escape the archive root (`..` as a component,
/// absolute/prefix roots). A literal `a..b.txt` is a single Normal component
/// and is allowed.
pub fn is_safe_path(path: &Path) -> bool {
    for comp in path.components() {
        match comp {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}
