//! Binary format definitions for the hz archive (v1).
//!
//! Layout (all little-endian):
//!   Header (32 bytes)
//!     magic "HZ1\0" [4] | version u16 | flags u16 | block_size u32
//!     | entry_count u32 | index_offset u64 | reserved [8]
//!   Block (repeated)
//!     block_header 16 bytes: comp_len u32 | raw_len u32 | codec u8 | pad [3] | xxh64 u64
//!     payload [comp_len]
//!   Index (zstd-compressed records)
//!   Footer (24 bytes)
//!     index_offset u64 | index_len u32 | index_xxh64 u64 | magic "HZ1E" [4]

use crate::Error;

pub const HEADER_SIZE: usize = 32;
pub const BLOCK_HEADER_SIZE: usize = 20;
pub const FOOTER_SIZE: usize = 24;
pub const MAGIC: &[u8; 4] = b"HZ1\0";
pub const FOOTER_MAGIC: &[u8; 4] = b"HZ1E";
pub const VERSION: u16 = 1;
pub const DEFAULT_BLOCK_SIZE: u32 = 4 * 1024 * 1024; // 4 MiB

pub const CODEC_NONE: u8 = 0;
pub const CODEC_ZSTD: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    File = 0,
    Dir = 1,
    Symlink = 2,
}

impl Kind {
    fn from_byte(b: u8) -> Result<Self, Error> {
        match b {
            0 => Ok(Kind::File),
            1 => Ok(Kind::Dir),
            2 => Ok(Kind::Symlink),
            _ => Err(Error::format(format!("invalid entry kind byte: {}", b))),
        }
    }
}

/// Entry in the archive index.
#[derive(Debug, Clone)]
pub struct IndexEntry {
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

impl IndexEntry {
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

        Ok(IndexEntry {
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

/// File header.
#[derive(Debug, Clone)]
pub struct Header {
    pub version: u16,
    pub flags: u16,
    pub block_size: u32,
    pub entry_count: u32,
    pub index_offset: u64,
}

impl Header {
    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(MAGIC);
        buf[4..6].copy_from_slice(&self.version.to_le_bytes());
        buf[6..8].copy_from_slice(&self.flags.to_le_bytes());
        buf[8..12].copy_from_slice(&self.block_size.to_le_bytes());
        buf[12..16].copy_from_slice(&self.entry_count.to_le_bytes());
        buf[16..24].copy_from_slice(&self.index_offset.to_le_bytes());
        // reserved [24..32] stays zero
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < HEADER_SIZE {
            return Err(Error::format("header too short"));
        }
        if &buf[0..4] != MAGIC {
            return Err(Error::format("bad magic"));
        }
        Ok(Header {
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

/// Block header.
#[derive(Debug, Clone)]
pub struct BlockHeader {
    pub comp_len: u32,
    pub raw_len: u32,
    pub codec: u8,
    pub xxh64: u64,
}

impl BlockHeader {
    pub fn encode(&self) -> [u8; BLOCK_HEADER_SIZE] {
        let mut buf = [0u8; BLOCK_HEADER_SIZE];
        buf[0..4].copy_from_slice(&self.comp_len.to_le_bytes());
        buf[4..8].copy_from_slice(&self.raw_len.to_le_bytes());
        buf[8] = self.codec;
        buf[12..20].copy_from_slice(&self.xxh64.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8]) -> Result<Self, Error> {
        if buf.len() < BLOCK_HEADER_SIZE {
            return Err(Error::format("block header too short"));
        }
        Ok(BlockHeader {
            comp_len: u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]),
            raw_len: u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
            codec: buf[8],
            xxh64: u64::from_le_bytes([
                buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
            ]),
        })
    }
}

/// File footer.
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

fn read_u8(buf: &[u8], pos: &mut usize) -> Result<u8, Error> {
    if *pos + 1 > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    let v = buf[*pos];
    *pos += 1;
    Ok(v)
}

fn read_u16(buf: &[u8], pos: &mut usize) -> Result<u16, Error> {
    if *pos + 2 > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    let v = u16::from_le_bytes([buf[*pos], buf[*pos + 1]]);
    *pos += 2;
    Ok(v)
}

fn read_u32(buf: &[u8], pos: &mut usize) -> Result<u32, Error> {
    if *pos + 4 > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    let v = u32::from_le_bytes([
        buf[*pos], buf[*pos + 1], buf[*pos + 2], buf[*pos + 3],
    ]);
    *pos += 4;
    Ok(v)
}

fn read_i64(buf: &[u8], pos: &mut usize) -> Result<i64, Error> {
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

fn read_u64(buf: &[u8], pos: &mut usize) -> Result<u64, Error> {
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

fn ensure_remaining(buf: &[u8], pos: usize, len: usize) -> Result<(), Error> {
    if pos.checked_add(len).is_none() || pos + len > buf.len() {
        return Err(Error::format("unexpected end of buffer"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip() {
        let h = Header {
            version: VERSION,
            flags: 0,
            block_size: DEFAULT_BLOCK_SIZE,
            entry_count: 42,
            index_offset: 0x1234_5678_9abc_def0,
        };
        let enc = h.encode();
        let dec = Header::decode(&enc).unwrap();
        assert_eq!(dec.version, h.version);
        assert_eq!(dec.flags, h.flags);
        assert_eq!(dec.block_size, h.block_size);
        assert_eq!(dec.entry_count, h.entry_count);
        assert_eq!(dec.index_offset, h.index_offset);
        assert_eq!(&enc[0..4], MAGIC);
        assert_eq!(&enc[24..32], &[0u8; 8]);
    }

    #[test]
    fn header_bad_magic() {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(b"XXXX");
        assert!(Header::decode(&buf).is_err());
    }

    #[test]
    fn block_header_roundtrip() {
        let bh = BlockHeader {
            comp_len: 1000,
            raw_len: 4096,
            codec: CODEC_ZSTD,
            xxh64: 0xdead_beef_cafe_1234,
        };
        let enc = bh.encode();
        let dec = BlockHeader::decode(&enc).unwrap();
        assert_eq!(dec.comp_len, bh.comp_len);
        assert_eq!(dec.raw_len, bh.raw_len);
        assert_eq!(dec.codec, bh.codec);
        assert_eq!(dec.xxh64, bh.xxh64);
        assert_eq!(enc[8], bh.codec);
        assert_eq!(&enc[9..12], &[0u8; 3]); // pad bytes zero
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
    fn index_entry_roundtrip() {
        let entry = IndexEntry {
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
        let dec = IndexEntry::decode(&buf, &mut pos).unwrap();
        assert_eq!(dec.path, entry.path);
        assert_eq!(dec.kind, entry.kind);
        assert_eq!(dec.mode, entry.mode);
        assert_eq!(dec.mtime, entry.mtime);
        assert_eq!(dec.raw_size, entry.raw_size);
        assert_eq!(dec.first_block, entry.first_block);
        assert_eq!(dec.block_count, entry.block_count);
        assert_eq!(dec.offset_in_first_block, entry.offset_in_first_block);
        assert_eq!(dec.xxh64, entry.xxh64);
        assert_eq!(pos, buf.len());
    }

    #[test]
    fn index_entry_empty_path() {
        let entry = IndexEntry {
            path: "".to_string(),
            kind: Kind::Dir,
            mode: 0o755,
            mtime: 0,
            raw_size: 0,
            first_block: 0,
            block_count: 0,
            offset_in_first_block: 0,
            xxh64: 0,
        };
        let mut buf = Vec::new();
        entry.encode(&mut buf);
        let mut pos = 0;
        let dec = IndexEntry::decode(&buf, &mut pos).unwrap();
        assert_eq!(dec.path, "");
        assert_eq!(dec.kind, Kind::Dir);
    }

    #[test]
    fn kind_invalid_byte() {
        assert!(Kind::from_byte(9).is_err());
    }
}
