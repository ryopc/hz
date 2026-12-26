//! Archive writer (§3 of the plan).
//!
//! Builds an `.hz` archive: blocks of `block_size` raw bytes are compressed
//! (zstd, falling back to raw when incompressible), written sequentially to a
//! temporary file, then the zstd-compressed index and footer are appended and
//! the temp file is renamed into place. A missing footer marks the archive
//! incomplete.

use crate::{
    block::compress_block, format::*, Error,
};
use std::fs::{self, File};
use std::io;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;
use xxhash_rust::xxh64::xxh64;

pub struct Writer {
    block_size: u32,
    temp: PathBuf,
    sink: Option<File>,
    blocks_written: u32,
    cur: Vec<u8>,
    entries: Vec<IndexEntry>,
}

impl Writer {
    pub fn new(block_size: u32) -> Self {
        Self {
            block_size,
            temp: PathBuf::new(),
            sink: None,
            blocks_written: 0,
            cur: Vec::with_capacity(block_size as usize),
            entries: Vec::new(),
        }
    }

    pub fn with_default_block_size() -> Self {
        Self::new(DEFAULT_BLOCK_SIZE)
    }

    /// Create an archive at `out` from the given input paths (files or dirs).
    pub fn create<P: AsRef<Path>>(out: P, inputs: &[PathBuf]) -> Result<(), Error> {
        let out = out.as_ref().to_path_buf();
        let temp = out.with_extension("hz.tmp");
        let mut w = Self::new(DEFAULT_BLOCK_SIZE);
        w.temp = temp.clone();
        w.run(inputs, &out, &temp)
    }

    fn run(
        &mut self,
        inputs: &[PathBuf],
        out: &Path,
        temp: &Path,
    ) -> Result<(), Error> {
        let _ = fs::remove_file(temp);
        let sink = File::create(temp).map_err(Error::Io)?;
        self.sink = Some(sink);

        // Write header placeholder (index_offset patched later).
        let header = Header {
            version: VERSION,
            flags: 0,
            block_size: self.block_size,
            entry_count: 0, // patched after entries are known
            index_offset: 0,
        };
        self.sink.as_mut().unwrap().write_all(&header.encode())?;

        // Collect entries (sorted, traversal-checked, symlinks warned).
        let pending = collect_entries(inputs)?;
        for pending_entry in pending {
            self.add_entry(pending_entry)?;
        }

        // Flush the final partial block.
        self.finalize_cur_block()?;

        // Serialize + compress the index.
        let index_bytes = serialize_index(&self.entries)?;
        let index_comp =
            zstd::stream::encode_all(&index_bytes[..], 3).map_err(|e| Error::Zstd(e.to_string()))?;
        let index_xxh64 = xxh64(&index_comp, 0);
        let index_offset = self.sink.as_mut().unwrap().stream_position()?;
        self.sink
            .as_mut()
            .unwrap()
            .write_all(&index_comp)?;

        // Patch header with real entry_count and index_offset.
        {
            let header = Header {
                version: VERSION,
                flags: 0,
                block_size: self.block_size,
                entry_count: self.entries.len() as u32,
                index_offset,
            };
            self.sink
                .as_mut()
                .unwrap()
                .seek(SeekFrom::Start(0))?;
            self.sink.as_mut().unwrap().write_all(&header.encode())?;
            self.sink.as_mut().unwrap().seek(SeekFrom::End(0))?;
        }

        // Footer.
        let footer = Footer {
            index_offset,
            index_len: index_comp.len() as u32,
            index_xxh64,
        };
        self.sink.as_mut().unwrap().write_all(&footer.encode())?;
        self.sink.as_mut().unwrap().sync_all()?;
        drop(self.sink.take());

        fs::rename(temp, out).map_err(Error::Io)?;
        Ok(())
    }

    fn add_entry(&mut self, pending: PendingEntry) -> Result<(), Error> {
        match pending.kind {
            Kind::Dir => {
                self.entries.push(IndexEntry {
                    path: pending.path,
                    kind: Kind::Dir,
                    mode: pending.mode,
                    mtime: pending.mtime,
                    raw_size: 0,
                    first_block: 0,
                    block_count: 0,
                    offset_in_first_block: 0,
                    xxh64: 0,
                });
                Ok(())
            }
            Kind::File => {
                let bytes = fs::read(&pending.source_path).map_err(Error::Io)?;
                let file_hash = xxh64(&bytes, 0);
                if bytes.is_empty() {
                    self.entries.push(IndexEntry {
                        path: pending.path,
                        kind: Kind::File,
                        mode: pending.mode,
                        mtime: pending.mtime,
                        raw_size: 0,
                        first_block: 0,
                        block_count: 0,
                        offset_in_first_block: 0,
                        xxh64: 0,
                    });
                    return Ok(());
                }
                let start_block = self.blocks_written;
                let start_offset = self.cur.len() as u32;
                let mut rest = &bytes[..];
                while !rest.is_empty() {
                    let space = self.block_size as usize - self.cur.len();
                    let take = rest.len().min(space);
                    let (part, nxt) = rest.split_at(take);
                    self.cur.extend_from_slice(part);
                    rest = nxt;
                    if self.cur.len() == self.block_size as usize {
                        self.finalize_cur_block()?;
                    }
                }
                let block_count = if self.cur.is_empty() {
                    self.blocks_written - start_block
                } else {
                    self.blocks_written - start_block + 1
                };
                self.entries.push(IndexEntry {
                    path: pending.path,
                    kind: Kind::File,
                    mode: pending.mode,
                    mtime: pending.mtime,
                    raw_size: bytes.len() as u64,
                    first_block: start_block,
                    block_count,
                    offset_in_first_block: start_offset,
                    xxh64: file_hash,
                });
                Ok(())
            }
            Kind::Symlink => {
                // v1 does not store symlinks; skip with a warning.
                eprintln!(
                    "hz: skipping symlink (v1 does not store symlinks): {}",
                    pending.path
                );
                Ok(())
            }
        }
    }

    fn finalize_cur_block(&mut self) -> Result<(), Error> {
        if self.cur.is_empty() {
            return Ok(());
        }
        let raw = std::mem::take(&mut self.cur);
        let (payload, codec, raw_len, xxh64) = compress_block(&raw)?;
        let comp_len = payload.len() as u32;
        self.blocks_written += 1;

        let header = BlockHeader {
            comp_len,
            raw_len,
            codec: codec.as_byte(),
            xxh64,
        };
        self.sink
            .as_mut()
            .unwrap()
            .write_all(&header.encode())?;
        self.sink.as_mut().unwrap().write_all(&payload)?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct PendingEntry {
    path: String,
    source_path: PathBuf,
    kind: Kind,
    mode: u32,
    mtime: i64,
}

fn collect_entries(inputs: &[PathBuf]) -> Result<Vec<PendingEntry>, Error> {
    let mut pending: Vec<PendingEntry> = Vec::new();
        for input in inputs {
            let input: &Path = input.as_path();
            if !input.exists() {
            return Err(Error::format(format!(
                "input does not exist: {}",
                input.display()
            )));
        }
        for entry in WalkDir::new(input)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            let metadata = entry
                .metadata()
                .map_err(|e| Error::Io(io::Error::other(e.to_string())))?;
            let rel = path
                .strip_prefix(input)
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|_| path.to_path_buf());
            let rel_str = rel.to_string_lossy().replace('\\', "/");

            // Reject absolute paths and traversal.
            if rel_str.starts_with('/') || rel_str.contains("..") {
                return Err(Error::PathTraversal(format!(
                    "unsafe path rejected: {}",
                    rel_str
                )));
            }

            let kind = if metadata.is_symlink() {
                Kind::Symlink
            } else if metadata.is_dir() {
                Kind::Dir
            } else if metadata.is_file() {
                Kind::File
            } else {
                eprintln!("hz: skipping non-regular file: {}", path.display());
                continue;
            };

            let mtime = metadata
                .modified()
                .map_err(Error::Io)?
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);

            pending.push(PendingEntry {
                path: rel_str,
                source_path: path.to_path_buf(),
                kind,
                mode: metadata.mode(),
                mtime,
            });
        }
    }
    pending.sort_by(|a, b| a.path.cmp(&b.path));
    // Reject duplicate paths.
    for w in pending.windows(2) {
        if w[0].path == w[1].path {
            return Err(Error::format(format!("duplicate entry: {}", w[0].path)));
        }
    }
    Ok(pending)
}

fn serialize_index(entries: &[IndexEntry]) -> Result<Vec<u8>, Error> {
    let mut buf = Vec::new();
    for entry in entries {
        entry.encode(&mut buf);
    }
    Ok(buf)
}

impl Drop for Writer {
    fn drop(&mut self) {
        if self.sink.is_some() {
            let _ = fs::remove_file(&self.temp);
        }
    }
}
