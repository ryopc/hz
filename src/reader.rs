//! Archive reader (§4 of the plan).
//!
//! Reads the footer, validates and decompresses the index, and offers entry
//! listing plus full/partial extraction with per-block xxh64 verification.

use crate::{
    block::{decompress_block, Codec},
    format::*,
    Error,
};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use xxhash_rust::xxh64::xxh64;

pub struct Reader {
    path: PathBuf,
    header: Header,
    entries: HashMap<String, IndexEntry>,
}

impl Reader {
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, Error> {
        let path = path.as_ref().to_path_buf();
        let mut file = std::fs::File::open(&path).map_err(Error::Io)?;

        let len = file.metadata().map_err(Error::Io)?.len();
        if len < FOOTER_SIZE as u64 {
            return Err(Error::Incomplete);
        }

        // Footer.
        file.seek(SeekFrom::End(-(FOOTER_SIZE as i64)))
            .map_err(Error::Io)?;
        let mut footer_buf = [0u8; FOOTER_SIZE];
        file.read_exact(&mut footer_buf).map_err(Error::Io)?;
        let footer = Footer::decode(&footer_buf)?;

        // Index.
        file.seek(SeekFrom::Start(footer.index_offset))
            .map_err(Error::Io)?;
        let mut index_comp = vec![0u8; footer.index_len as usize];
        file.read_exact(&mut index_comp).map_err(Error::Io)?;
        let index_hash = xxh64(&index_comp, 0);
        if index_hash != footer.index_xxh64 {
            return Err(Error::Checksum(format!(
                "index xxh64 mismatch: expected {:016x}, got {:016x}",
                footer.index_xxh64, index_hash
            )));
        }
        let index_bytes =
            zstd::stream::decode_all(&index_comp[..]).map_err(Error::Io)?;

        let mut entries = HashMap::new();
        let mut pos = 0;
        let mut count = 0u32;
        while pos < index_bytes.len() {
            let entry = IndexEntry::decode(&index_bytes, &mut pos)?;
            entries.insert(entry.path.clone(), entry);
            count += 1;
        }

        // Header.
        file.seek(SeekFrom::Start(0)).map_err(Error::Io)?;
        let mut header_buf = [0u8; HEADER_SIZE];
        file.read_exact(&mut header_buf).map_err(Error::Io)?;
        let header = Header::decode(&header_buf)?;
        if header.version != VERSION {
            return Err(Error::format(format!(
                "unsupported version: {}",
                header.version
            )));
        }
        if header.entry_count != count {
            return Err(Error::format(format!(
                "entry count mismatch: header {} != index {}",
                header.entry_count, count
            )));
        }

        Ok(Reader {
            path,
            header,
            entries,
        })
    }

    pub fn header(&self) -> &Header {
        &self.header
    }

    pub fn entries(&self) -> &HashMap<String, IndexEntry> {
        &self.entries
    }

    pub fn list(&self) -> Vec<&IndexEntry> {
        let mut v: Vec<&IndexEntry> = self.entries.values().collect();
        v.sort_by(|a, b| a.path.cmp(&b.path));
        v
    }

    pub fn get(&self, path: &str) -> Option<&IndexEntry> {
        self.entries.get(path)
    }

    /// Read (and verify) the raw bytes of one entry.
    pub fn extract_entry(&self, path: &str) -> Result<Vec<u8>, Error> {
        let entry = self
            .entries
            .get(path)
            .ok_or_else(|| Error::format(format!("entry not found: {}", path)))?;
        let mut file =
            std::fs::File::open(&self.path).map_err(Error::Io)?;

        let mut out = Vec::with_capacity(entry.raw_size as usize);
        let mut remaining = entry.raw_size as usize;
        let block_index = entry.first_block;
        let mut offset = entry.offset_in_first_block as usize;

        // Walk to the first block, then read consecutive blocks.
        Self::seek_to_block(&mut file, block_index)?;
        while remaining > 0 {
            let bh = Self::read_block_header(&mut file)?;
            let mut payload = vec![0u8; bh.comp_len as usize];
            file.read_exact(&mut payload).map_err(Error::Io)?;
            let raw = decompress_block(
                &payload,
                Codec::from_byte(bh.codec)?,
                bh.raw_len,
                bh.xxh64,
            )?;
            let start = offset;
            let end = (start + remaining).min(raw.len());
            out.extend_from_slice(&raw[start..end]);
            remaining -= end - start;
            offset = 0;
        }
        Ok(out)
    }

    /// Verify every block's xxh64 and the index checksum (§4 step 4).
    pub fn test(&self) -> Result<(), Error> {
        let mut file =
            std::fs::File::open(&self.path).map_err(Error::Io)?;
        file.seek(SeekFrom::Start(HEADER_SIZE as u64))
            .map_err(Error::Io)?;
        let index_offset = self.header.index_offset;
        loop {
            let pos = file.stream_position().map_err(Error::Io)?;
            if pos >= index_offset {
                break;
            }
            let bh = match Self::read_block_header(&mut file) {
                Ok(bh) => bh,
                Err(Error::Io(ref e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    break;
                }
                Err(e) => return Err(e),
            };
            let mut payload = vec![0u8; bh.comp_len as usize];
            file.read_exact(&mut payload).map_err(Error::Io)?;
            decompress_block(
                &payload,
                Codec::from_byte(bh.codec)?,
                bh.raw_len,
                bh.xxh64,
            )?;
        }
        Ok(())
    }

    // ----- internal block walking -----

    fn read_block_header(file: &mut std::fs::File) -> Result<BlockHeader, Error> {
        let mut buf = [0u8; BLOCK_HEADER_SIZE];
        match file.read_exact(&mut buf) {
            Ok(()) => Ok(BlockHeader::decode(&buf)?),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                Err(Error::Io(e))
            }
            Err(e) => Err(Error::Io(e)),
        }
    }

    fn seek_to_block(file: &mut std::fs::File, target: u32) -> Result<(), Error> {
        file.seek(SeekFrom::Start(HEADER_SIZE as u64))
            .map_err(Error::Io)?;
        for _ in 0..target {
            let bh = Self::read_block_header(file)?;
            file.seek(SeekFrom::Current(bh.comp_len as i64))
                .map_err(Error::Io)?;
        }
        Ok(())
    }
}
