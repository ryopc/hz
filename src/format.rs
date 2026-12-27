//! Binary format definitions for the hz archive (v1 and v2).
//!
//! Layout (all little-endian):
//!   v1 Header (32 bytes)
//!     magic "HZ1\0" [4] | version u16=1 | flags u16 | block_size u32
//!     | entry_count u32 | index_offset u64 | reserved [8]
//!   v1 Block header (20 bytes): comp_len u32 | raw_len u32 | codec u8 | pad[3] | xxh64 u64
//!   v2 Header (32 bytes)
//!     magic "HZ1\0" [4] | version u16=2 | flags u16 | chunk_avg u32 | entry_count u32 | reserved [16]
//!   v2 Chunk header (44 bytes): comp_len u32 | raw_len u32 | codec u8 | pad[3] | blake3 [u8;32]
//!   Index (zstd-compressed):
//!     chunk_count u32 | chunk_count x ChunkEntry | file_count u32 | file_count x FileEntry
//!     ChunkEntry: offset u64 | comp_len u32 | raw_len u32 | codec u8 | blake3 [u8;32]  (49 bytes)
//!     FileEntry: path_len u16 | path | kind u8 | mode u32 | mtime i64 | raw_size u64
//!               | chunk_count u32 | chunk_ids [u32; chunk_count]
//!   Footer (24 bytes, shared): index_offset u64 | index_len u32 | index_xxh64 u64 | magic "HZ1E" [4]

use crate::Error;

pub const HEADER_SIZE: usize = 32;
pub const FOOTER_SIZE: usize = 24;
// comp_len(4) + raw_len(4) + codec(1) + pad(3) + blake3(32) = 44
pub const CHUNK_HEADER_SIZE: usize = 44;
pub const V1_BLOCK_HEADER_SIZE: usize = 20;
pub const MAGIC: &[u8; 4] = b"HZ1\0";
pub const FOOTER_MAGIC: &[u8; 4] = b"HZ1E";

pub const VERSION_V1: u16 = 1;
pub const VERSION_V2: u16 = 2;

pub const CODEC_NONE: u8 = 0;
pub const CODEC_HYPERK: u8 = 1;

pub const DEFAULT_BLOCK_SIZE: u32 = 4 * 1024 * 1024; // 4 MiB (v1 default)
pub const DEFAULT_CHUNK_AVG: u32 = 1 * 1024 * 1024; // 1 MiB (v2 default)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    File = 0,
    Dir = 1,
    Symlink = 2,
}

impl Kind {
    pub fn from_byte(b: u8) -> Result<Self, Error> {
        match b {
            0 => Ok(Kind::File),
            1 => Ok(Kind::Dir),
            2 => Ok(Kind::Symlink),
            _ => Err(Error::format(format!("invalid entry kind byte: {}", b))),
        }
    }
}

// ----- Hash algorithm used for a chunk -----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlgo {
    Xxh64,   // v1 blocks
    Blake3,  // v2 chunks
}

// ----- Unified chunk reference used by the reader -----

#[derive(Debug, Clone)]
pub struct ChunkRef {
    pub offset: u64,      // offset of the chunk header in the archive file
    pub comp_len: u32,
    pub raw_len: u32,
    pub codec: u8,
    pub algo: HashAlgo,
    pub xxh64: u64,       // meaningful when algo == Xxh64
    pub blake3: [u8; 32], // meaningful when algo == Blake3
}

// ----- Unified entry used by the reader -----

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: String,
    pub kind: Kind,
    pub mode: u32,
    pub mtime: i64,
    pub raw_size: u64,
    pub chunks: Vec<ChunkRef>,
}

// ----- v1 structures (kept read-only) -----

/// v1 entry in the archive index.
#[derive(Debug, Clone)]
pub struct IndexEntryV1 {
    pub path: String,
    pub kind: Kind,
    pub mode: u32,
    pub mtime: i64,
    pub raw_size: u64,
    pub first_block: u32,
    pub block_count: u32,
    pub offset_in_first_block: u32,
    pub xxh64: u64,
}

impl IndexEntryV1 {
    pub fn encoded_len(&self) -> usize {
        2 + self.path.len() + 1 + 4 + 8 + 8 + 4 + 4 + 4 + 8
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        let path_bytes = self.path.as_bytes();
        buf.extend_from_slice(&(path_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(path_bytes);
        buf.push(self.kind as u8);
        buf.extend_from_slice(&self.mode.to_le_bytes());
        buf.extend_from_slice(&self.mtime.to_le_bytes());
        buf.extend_from_slice(&self.raw_size.to_le_bytes());
        buf.extend_from_slice(&self.first_block.to_le_bytes());
        buf.extend_from_slice(&self.block_count.to_le_bytes());
        buf.extend_from_slice(&self.offset_in_first_block.to_le_bytes());
        buf.extend_from_slice(&self.xxh64.to_le_bytes());
    }

    pub fn decode(buf: &[u8], pos: &mut usize) -> Result<Self, Error> {
        let path_len = read_u16(buf, pos)? as usize;
        ensure_remaining(buf, *pos, path_len)?;
        let path = std::str::from_utf8(&buf[*pos..*pos + path_len])
            .map_err(|e| Error::format(format!("invalid utf8 in path: {}", e)))?;
        *pos += path_len;

        let kind = Kind::from_byte(read_u8(buf, pos)?)?;
        let mode = read_u32(buf, pos)?;
        let mtime = read_i64(buf, pos)?;
        let raw_size = read_u64(buf, pos)?;
        let first_block = read_u32(buf, pos)?;
        let block_count = read_u32(buf, pos)?;
        let offset_in_first_block = read_u32(buf, pos)?;
        let xxh64 = read_u64(buf, pos)?;

        Ok(IndexEntryV1 {
            path: path.to_string(),
            kind,
            mode,
            mtime,
            raw_size,
            first_block,
            block_count,
            offset_in_first_block,
            xxh64,
        })
    }
}

/// v1 file header.
#[derive(Debug, Clone)]
pub struct HeaderV1 {
    pub version: u16,
    pub flags: u16,
    pub block_size: u32,
    pub entry_count: u32,
    pub index_offset: u64,
}

impl HeaderV1 {
    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(MAGIC);
        buf[4..6].copy_from_slice(&self.version.to_le_bytes());
        buf[6..8].copy_from_slice(&self.flags.to_le_bytes());
        buf[8..12].copy_from_slice(&self.block_size.to_le_bytes());
        buf[12..16].copy_from_slice(&self.entry_count.to_le_bytes());
        buf[16..24].copy_from_slice(&self.index_offset.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < HEADER_SIZE {
            return Err(Error::format("header too short"));
        }
        if &buf[0..4] != MAGIC {
            return Err(Error::format("bad magic"));
        }
        Ok(HeaderV1 {
            version: u16::from_le_bytes([buf[4], buf[5]]),
            flags: u16::from_le_bytes([buf[6], buf[7]]),
            block_size: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            entry_count: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
            index_offset: u64::from_le_bytes([
                buf[16], buf[17], buf[18], buf[19], buf[20], buf[21], buf[22], buf[23],
            ]),
        })
    }
}

/// v1 block header.
#[derive(Debug, Clone)]
pub struct BlockHeaderV1 {
    pub comp_len: u32,
    pub raw_len: u32,
    pub codec: u8,
    pub xxh64: u64,
}

impl BlockHeaderV1 {
    pub fn encode(&self) -> [u8; V1_BLOCK_HEADER_SIZE] {
        let mut buf = [0u8; V1_BLOCK_HEADER_SIZE];
        buf[0..4].copy_from_slice(&self.comp_len.to_le_bytes());
        buf[4..8].copy_from_slice(&self.raw_len.to_le_bytes());
        buf[8] = self.codec;
        buf[12..20].copy_from_slice(&self.xxh64.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < V1_BLOCK_HEADER_SIZE {
            return Err(Error::format("block header too short"));
        }
        Ok(BlockHeaderV1 {
            comp_len: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            raw_len: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            codec: buf[8],
            xxh64: u64::from_le_bytes([
                buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
            ]),
        })
    }
}

// ----- v2 structures -----

/// v2 file header (32 bytes). Index position is NOT stored here (footer only).
#[derive(Debug, Clone)]
pub struct HeaderV2 {
    pub version: u16,
    pub flags: u16,
    pub chunk_avg: u32,
    pub entry_count: u32,
}

impl HeaderV2 {
    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(MAGIC);
        buf[4..6].copy_from_slice(&self.version.to_le_bytes());
        buf[6..8].copy_from_slice(&self.flags.to_le_bytes());
        buf[8..12].copy_from_slice(&self.chunk_avg.to_le_bytes());
        buf[12..16].copy_from_slice(&self.entry_count.to_le_bytes());
        // reserved [16..32] stays zero
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < HEADER_SIZE {
            return Err(Error::format("header too short"));
        }
        if &buf[0..4] != MAGIC {
            return Err(Error::format("bad magic"));
        }
        Ok(HeaderV2 {
            version: u16::from_le_bytes([buf[4], buf[5]]),
            flags: u16::from_le_bytes([buf[6], buf[7]]),
            chunk_avg: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            entry_count: u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
        })
    }
}

/// v2 chunk header (44 bytes).
#[derive(Debug, Clone)]
pub struct ChunkRecord {
    pub comp_len: u32,
    pub raw_len: u32,
    pub codec: u8,
    pub blake3: [u8; 32],
}

impl ChunkRecord {
    pub fn encode(&self) -> [u8; CHUNK_HEADER_SIZE] {
        let mut buf = [0u8; CHUNK_HEADER_SIZE];
        buf[0..4].copy_from_slice(&self.comp_len.to_le_bytes());
        buf[4..8].copy_from_slice(&self.raw_len.to_le_bytes());
        buf[8] = self.codec;
        // buf[9..12] pad stays zero
        buf[12..44].copy_from_slice(&self.blake3);
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < CHUNK_HEADER_SIZE {
            return Err(Error::format("chunk header too short"));
        }
        let mut blake3 = [0u8; 32];
        blake3.copy_from_slice(&buf[12..44]);
        Ok(ChunkRecord {
            comp_len: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            raw_len: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            codec: buf[8],
            blake3,
        })
    }
}

/// v2 chunk table entry (49 bytes, packed).
pub const CHUNK_ENTRY_SIZE: usize = 8 + 4 + 4 + 1 + 32;

#[derive(Debug, Clone)]
pub struct ChunkTableEntry {
    pub offset: u64,
    pub comp_len: u32,
    pub raw_len: u32,
    pub codec: u8,
    pub blake3: [u8; 32],
}

impl ChunkTableEntry {
    pub fn encode(&self, buf: &mut Vec<u8>) {
        buf.extend_from_slice(&self.offset.to_le_bytes());
        buf.extend_from_slice(&self.comp_len.to_le_bytes());
        buf.extend_from_slice(&self.raw_len.to_le_bytes());
        buf.push(self.codec);
        buf.extend_from_slice(&self.blake3);
    }

    pub fn decode(buf: &[u8], pos: &mut usize) -> Result<Self, Error> {
        ensure_remaining(buf, *pos, CHUNK_ENTRY_SIZE)?;
        let offset = read_u64(buf, pos)?;
        let comp_len = read_u32(buf, pos)?;
        let raw_len = read_u32(buf, pos)?;
        let codec = read_u8(buf, pos)?;
        let mut blake3 = [0u8; 32];
        blake3.copy_from_slice(&buf[*pos..*pos + 32]);
        *pos += 32;
        Ok(ChunkTableEntry {
            offset,
            comp_len,
            raw_len,
            codec,
            blake3,
        })
    }
}

/// v2 file table record.
#[derive(Debug, Clone)]
pub struct FileRecord {
    pub path: String,
    pub kind: Kind,
    pub mode: u32,
    pub mtime: i64,
    pub raw_size: u64,
    pub chunk_ids: Vec<u32>,
}

impl FileRecord {
    pub fn encoded_len(&self) -> usize {
        2 + self.path.len() + 1 + 4 + 8 + 8 + 4 + 4 * self.chunk_ids.len()
    }

    pub fn encode(&self, buf: &mut Vec<u8>) {
        let path_bytes = self.path.as_bytes();
        buf.extend_from_slice(&(path_bytes.len() as u16).to_le_bytes());
        buf.extend_from_slice(path_bytes);
        buf.push(self.kind as u8);
        buf.extend_from_slice(&self.mode.to_le_bytes());
        buf.extend_from_slice(&self.mtime.to_le_bytes());
        buf.extend_from_slice(&self.raw_size.to_le_bytes());
        buf.extend_from_slice(&(self.chunk_ids.len() as u32).to_le_bytes());
        for id in &self.chunk_ids {
            buf.extend_from_slice(&id.to_le_bytes());
        }
    }

    pub fn decode(buf: &[u8], pos: &mut usize) -> Result<Self, Error> {
        let path_len = read_u16(buf, pos)? as usize;
        ensure_remaining(buf, *pos, path_len)?;
        let path = std::str::from_utf8(&buf[*pos..*pos + path_len])
            .map_err(|e| Error::format(format!("invalid utf8 in path: {}", e)))?;
        *pos += path_len;

        let kind = Kind::from_byte(read_u8(buf, pos)?)?;
        let mode = read_u32(buf, pos)?;
        let mtime = read_i64(buf, pos)?;
        let raw_size = read_u64(buf, pos)?;
        let chunk_count = read_u32(buf, pos)? as usize;
        let mut chunk_ids = Vec::with_capacity(chunk_count);
        for _ in 0..chunk_count {
            chunk_ids.push(read_u32(buf, pos)?);
        }

        Ok(FileRecord {
            path: path.to_string(),
            kind,
            mode,
            mtime,
            raw_size,
            chunk_ids,
        })
    }
}

/// File footer (24 bytes, shared between v1 and v2).
#[derive(Debug, Clone)]
pub struct Footer {
    pub index_offset: u64,
    pub index_len: u32,
    pub index_xxh64: u64,
}

impl Footer {
    pub fn encode(&self) -> [u8; FOOTER_SIZE] {
        let mut buf = [0u8; FOOTER_SIZE];
        buf[0..8].copy_from_slice(&self.index_offset.to_le_bytes());
        buf[8..12].copy_from_slice(&self.index_len.to_le_bytes());
        buf[12..20].copy_from_slice(&self.index_xxh64.to_le_bytes());
        buf[20..24].copy_from_slice(FOOTER_MAGIC);
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < FOOTER_SIZE {
            return Err(Error::format("footer too short"));
        }
        if &buf[20..24] != FOOTER_MAGIC {
            return Err(Error::format("bad footer magic"));
        }
        Ok(Footer {
            index_offset: u64::from_le_bytes([
                buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6], buf[7],
            ]),
            index_len: u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]),
            index_xxh64: u64::from_le_bytes([
                buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
            ]),
        })
    }
}

// ----- little-endian helpers -----

pub(crate) fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8, Error> {
    if *pos + 1 > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    let v = buf[*pos];
    *pos += 1;
    Ok(v)
}

pub(crate) fn read_u16(buf: &[u8], pos: &mut usize) -> Result<u16, Error> {
    if *pos + 2 > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    let v = u16::from_le_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Ok(v)
}

pub(crate) fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32, Error> {
    if *pos + 4 > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    let v = u32::from_le_bytes([buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3]]);
    *pos += 4;
    Ok(v)
}

pub(crate) fn read_i64(buf: &[u8], pos: &mut usize) -> Result<i64, Error> {
    if *pos + 8 > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    let v = i64::from_le_bytes([
        buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3],
        buf[*pos + 4], buf[*pos + 5], buf[*pos + 6], buf[*pos + 7],
    ]);
    *pos += 8;
    Ok(v)
}

pub(crate) fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64, Error> {
    if *pos + 8 > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    let v = u64::from_le_bytes([
        buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3],
        buf[*pos + 4], buf[*pos + 5], buf[*pos + 6], buf[*pos + 7],
    ]);
    *pos += 8;
    Ok(v)
}

pub(crate) fn ensure_remaining(buf: &[u8], pos: usize, len: usize) -> Result<(), Error> {
    if pos.checked_add(len).is_none() || pos + len > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_v2_roundtrip() {
        let h = HeaderV2 {
            version: VERSION_V2,
            flags: 0,
            chunk_avg: DEFAULT_CHUNK_AVG,
            entry_count: 42,
        };
        let enc = h.encode();
        let dec = HeaderV2::decode(&enc).unwrap();
        assert_eq!(dec.version, h.version);
        assert_eq!(dec.flags, h.flags);
        assert_eq!(dec.chunk_avg, h.chunk_avg);
        assert_eq!(dec.entry_count, h.entry_count);
        assert_eq!(&enc[0..4], MAGIC);
        assert_eq!(&enc[16..32], &[0u8; 16]);
    }

    #[test]
    fn chunk_record_roundtrip() {
        let mut blake3 = [0u8; 32];
        blake3[0] = 0xab;
        let cr = ChunkRecord {
            comp_len: 1000,
            raw_len: 4096,
            codec: CODEC_HYPERK,
            blake3,
        };
        let enc = cr.encode();
        let dec = ChunkRecord::decode(&enc).unwrap();
        assert_eq!(dec.comp_len, cr.comp_len);
        assert_eq!(dec.raw_len, cr.raw_len);
        assert_eq!(dec.codec, cr.codec);
        assert_eq!(dec.blake3, cr.blake3);
        assert_eq!(&enc[9..12], &[0u8; 3]); // pad bytes zero
        assert_eq!(enc.len(), CHUNK_HEADER_SIZE);
    }

    #[test]
    fn chunk_table_entry_roundtrip() {
        let e = ChunkTableEntry {
            offset: 0x1234_5678_9abc_def0,
            comp_len: 1000,
            raw_len: 4096,
            codec: CODEC_HYPERK,
            blake3: [0xcd; 32],
        };
        let mut buf = Vec::new();
        e.encode(&mut buf);
        assert_eq!(buf.len(), CHUNK_ENTRY_SIZE);
        let mut pos = 0;
        let dec = ChunkTableEntry::decode(&buf, &mut pos).unwrap();
        assert_eq!(dec.offset, e.offset);
        assert_eq!(dec.comp_len, e.comp_len);
        assert_eq!(dec.raw_len, e.raw_len);
        assert_eq!(dec.codec, e.codec);
        assert_eq!(dec.blake3, e.blake3);
        assert_eq!(pos, buf.len());
    }

    #[test]
    fn file_record_roundtrip() {
        let entry = FileRecord {
            path: "dir/subdir/file.txt".to_string(),
            kind: Kind::File,
            mode: 0o644,
            mtime: 1_700_000_000,
            raw_size: 1_048_576,
            chunk_ids: vec![3, 7, 12],
        };
        let mut buf = Vec::new();
        entry.encode(&mut buf);
        let mut pos = 0;
        let dec = FileRecord::decode(&buf, &mut pos).unwrap();
        assert_eq!(dec.path, entry.path);
        assert_eq!(dec.kind, entry.kind);
        assert_eq!(dec.mode, entry.mode);
        assert_eq!(dec.mtime, entry.mtime);
        assert_eq!(dec.raw_size, entry.raw_size);
        assert_eq!(dec.chunk_ids, entry.chunk_ids);
        assert_eq!(pos, buf.len());
    }

    #[test]
    fn file_record_empty_path_no_chunks() {
        let entry = FileRecord {
            path: "".to_string(),
            kind: Kind::Dir,
            mode: 0o755,
            mtime: 0,
            raw_size: 0,
            chunk_ids: Vec::new(),
        };
        let mut buf = Vec::new();
        entry.encode(&mut buf);
        let mut pos = 0;
        let dec = FileRecord::decode(&buf, &mut pos).unwrap();
        assert_eq!(dec.path, "");
        assert_eq!(dec.kind, Kind::Dir);
        assert!(dec.chunk_ids.is_empty());
    }

    #[test]
    fn footer_roundtrip() {
        let f = Footer {
            index_offset: 0x0fed_cba9_8765_4321,
            index_len: 12345,
            index_xxh64: 0x0123_4567_89ab_cdef,
        };
        let enc = f.encode();
        let dec = Footer::decode(&enc).unwrap();
        assert_eq!(dec.index_offset, f.index_offset);
        assert_eq!(dec.index_len, f.index_len);
        assert_eq!(dec.index_xxh64, f.index_xxh64);
        assert_eq!(&enc[20..24], FOOTER_MAGIC);
    }

    #[test]
    fn footer_bad_magic() {
        let mut buf = [0u8; FOOTER_SIZE];
        buf[20..24].copy_from_slice(b"XXXX");
        assert!(Footer::decode(&buf).is_err());
    }

    #[test]
    fn v1_index_entry_roundtrip() {
        let entry = IndexEntryV1 {
            path: "dir/subdir/file.txt".to_string(),
            kind: Kind::File,
            mode: 0o644,
            mtime: 1_700_000_000,
            raw_size: 1_048_576,
            first_block: 3,
            block_count: 2,
            offset_in_first_block: 512,
            xxh64: 0x1122_3344_5566_7788,
        };
        let mut buf = Vec::new();
        entry.encode(&mut buf);
        let mut pos = 0;
        let dec = IndexEntryV1::decode(&buf, &mut pos).unwrap();
        assert_eq!(dec.path, entry.path);
        assert_eq!(dec.xxh64, entry.xxh64);
        assert_eq!(pos, buf.len());
    }

    #[test]
    fn kind_invalid_byte() {
        assert!(Kind::from_byte(9).is_err());
    }
}
