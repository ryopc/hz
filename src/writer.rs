//! Archive writer (§3.2 of the plan).
//!
//! Streams input files through FastCDC, hashes each chunk with BLAKE3, and
//! deduplicates against known chunks. New chunks are compressed with zstd and
//! written in chunk order. `create` builds a fresh v2 archive; `update`
//! appends new chunks after the old footer and writes a new footer (the commit
//! point), so a crash mid-update leaves the previous archive intact.

use crate::{
    chunk::compress_chunk,
    chunker::Chunker,
    format::*,
    reader::{Reader, is_safe_path},
    Error,
};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;
use walkdir::WalkDir;

/// Committed chunk location in the archive file.
#[derive(Debug, Clone)]
pub(crate) struct ChunkLoc {
    id: u32,
    offset: u64,
    comp_len: u32,
    raw_len: u32,
    codec: u8,
    blake3: [u8; 32],
}

/// Summary of an update run, printed by the CLI.
#[derive(Debug, Clone, Default)]
pub struct UpdateSummary {
    pub new_chunks: u64,
    pub reused_chunks: u64,
    pub new_stored_bytes: u64,
    pub reused_logical_bytes: u64,
    pub elapsed_ms: u64,
}

pub struct Writer {
    chunk_avg: u32,
}

impl Writer {
    pub fn new(chunk_avg: u32) -> Self {
        Self { chunk_avg }
    }

    pub fn with_default_chunk_avg() -> Self {
        Self::new(DEFAULT_CHUNK_AVG)
    }

    /// Create a fresh v2 archive at `out` from `inputs`.
    pub fn create<P: AsRef<Path>>(&self, out: P, inputs: &[PathBuf]) -> Result<(), Error> {
        let out = out.as_ref().to_path_buf();
        let temp = out.with_extension("hz.tmp");
        let _ = fs::remove_file(&temp);
        let start = Instant::now();

        let pending = collect_entries(inputs)?;
        let entry_count = pending.len() as u32;

        let mut sink = File::create(&temp).map_err(Error::Io)?;
        let header = HeaderV2 {
            version: VERSION_V2,
            flags: 0,
            chunk_avg: self.chunk_avg,
            entry_count,
        };
        sink.write_all(&header.encode())?;

        let mut chunk_map: HashMap<[u8; 32], ChunkLoc> = HashMap::new();
        let mut next_id: u32 = 0;
        let mut append_pos = sink.stream_position()?;
        let mut new_chunk_table: Vec<ChunkTableEntry> = Vec::new();
        let mut file_records: Vec<FileRecord> = Vec::with_capacity(pending.len());
        let mut summary = UpdateSummary::default();

        for pe in &pending {
            match pe.kind {
                Kind::Dir => {
                    file_records.push(FileRecord {
                        path: pe.path.clone(),
                        kind: Kind::Dir,
                        mode: pe.mode,
                        mtime: pe.mtime,
                        raw_size: 0,
                        chunk_ids: Vec::new(),
                    });
                }
                Kind::File => {
                    let ids = Self::process_file(
                        &mut sink,
                        &pe.source_path,
                        &mut chunk_map,
                        &mut next_id,
                        &mut append_pos,
                        &mut new_chunk_table,
                        &mut summary,
                    )?;
                    file_records.push(FileRecord {
                        path: pe.path.clone(),
                        kind: Kind::File,
                        mode: pe.mode,
                        mtime: pe.mtime,
                        raw_size: pe.raw_size,
                        chunk_ids: ids,
                    });
                }
                Kind::Symlink => {
                    eprintln!(
                        "hz: skipping symlink (v2 does not store symlinks): {}",
                        pe.path
                    );
                }
            }
        }

        sink.flush().map_err(Error::Io)?;

        let chunk_table: Vec<ChunkTableEntry> = new_chunk_table;
        let index_bytes = serialize_index_v2(&chunk_table, &file_records)?;
        let index_comp =
            zstd::stream::encode_all(&index_bytes[..], 3).map_err(|e| Error::Zstd(e.to_string()))?;
        let index_xxh64 = xxhash_rust::xxh64::xxh64(&index_comp, 0);
        let index_offset = sink.stream_position()?;
        sink.write_all(&index_comp)?;
        let footer = Footer {
            index_offset,
            index_len: index_comp.len() as u32,
            index_xxh64,
        };
        sink.write_all(&footer.encode())?;
        sink.sync_all()?;
        drop(sink);

        fs::rename(&temp, &out).map_err(Error::Io)?;

        let elapsed = start.elapsed().as_millis() as u64;
        eprintln!(
            "hz: create complete in {}ms ({} entries, {} new chunks, {} reused)",
            elapsed, entry_count, summary.new_chunks, summary.reused_chunks
        );
        Ok(())
    }

    /// Append-update an existing v2 archive. Same-name entries are replaced;
    /// entries not in the input are kept. Returns a summary for display.
    pub fn update<P: AsRef<Path>>(
        &self,
        archive: P,
        inputs: &[PathBuf],
    ) -> Result<UpdateSummary, Error> {
        let archive = archive.as_ref().to_path_buf();
        let start = Instant::now();

        let reader = Reader::open(&archive)?;
        if reader.version() != VERSION_V2 {
            return Err(Error::format(
                "update requires a v2 archive; run `compact` to convert v1",
            ));
        }

        let old_chunk_table: Vec<ChunkTableEntry> = reader.chunk_table().to_vec();
        let old_count = old_chunk_table.len() as u32;

        let mut chunk_map: HashMap<[u8; 32], ChunkLoc> =
            HashMap::with_capacity(old_count as usize);
        for (i, ce) in old_chunk_table.iter().enumerate() {
            chunk_map.insert(
                ce.blake3,
                ChunkLoc {
                    id: i as u32,
                    offset: ce.offset,
                    comp_len: ce.comp_len,
                    raw_len: ce.raw_len,
                    codec: ce.codec,
                    blake3: ce.blake3,
                },
            );
        }
        let mut next_id = old_count;

        let mut sink = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&archive)
            .map_err(Error::Io)?;
        sink.seek(SeekFrom::End(0)).map_err(Error::Io)?;
        let mut append_pos = sink.stream_position()?;

        let pending = collect_entries(inputs)?;
        let input_paths: HashSet<String> = pending.iter().map(|e| e.path.clone()).collect();

        let mut new_chunk_table: Vec<ChunkTableEntry> = Vec::new();
        let mut file_records: Vec<FileRecord> = Vec::new();
        let mut summary = UpdateSummary::default();

        // Keep old entries that are not being replaced.
        for path in reader.entries().keys() {
            if input_paths.contains(path) {
                continue;
            }
            let fr = reader
                .file_record(path)
                .ok_or_else(|| Error::format(format!("missing file record for {}", path)))?;
            file_records.push(fr.clone());
        }

        // Process input entries (replace same-name, add new).
        for pe in &pending {
            match pe.kind {
                Kind::Dir => {
                    file_records.push(FileRecord {
                        path: pe.path.clone(),
                        kind: Kind::Dir,
                        mode: pe.mode,
                        mtime: pe.mtime,
                        raw_size: 0,
                        chunk_ids: Vec::new(),
                    });
                }
                Kind::File => {
                    let ids = Self::process_file(
                        &mut sink,
                        &pe.source_path,
                        &mut chunk_map,
                        &mut next_id,
                        &mut append_pos,
                        &mut new_chunk_table,
                        &mut summary,
                    )?;
                    file_records.push(FileRecord {
                        path: pe.path.clone(),
                        kind: Kind::File,
                        mode: pe.mode,
                        mtime: pe.mtime,
                        raw_size: pe.raw_size,
                        chunk_ids: ids,
                    });
                }
                Kind::Symlink => {
                    eprintln!(
                        "hz: skipping symlink (v2 does not store symlinks): {}",
                        pe.path
                    );
                }
            }
        }

        sink.flush().map_err(Error::Io)?;

        // New chunk table = old chunks (kept at original offsets/ids) + new chunks.
        let mut chunk_table: Vec<ChunkTableEntry> = old_chunk_table;
        chunk_table.extend(new_chunk_table);

        let index_bytes = serialize_index_v2(&chunk_table, &file_records)?;
        let index_comp =
            zstd::stream::encode_all(&index_bytes[..], 3).map_err(|e| Error::Zstd(e.to_string()))?;
        let index_xxh64 = xxhash_rust::xxh64::xxh64(&index_comp, 0);
        let index_offset = sink.stream_position()?;
        sink.write_all(&index_comp)?;
        let footer = Footer {
            index_offset,
            index_len: index_comp.len() as u32,
            index_xxh64,
        };
        sink.write_all(&footer.encode())?;
        sink.sync_all()?;
        drop(sink);

        let elapsed = start.elapsed().as_millis() as u64;
        summary.elapsed_ms = elapsed;
        eprintln!(
            "hz: update complete in {}ms ({} entries, {} new chunks, {} reused, {} new stored bytes)",
            elapsed,
            file_records.len(),
            summary.new_chunks,
            summary.reused_chunks,
            summary.new_stored_bytes
        );
        Ok(summary)
    }

    /// Stream one file through FastCDC, deduplicating and appending new chunks.
    #[allow(clippy::too_many_arguments)]
    fn process_file(
        sink: &mut File,
        source_path: &Path,
        chunk_map: &mut HashMap<[u8; 32], ChunkLoc>,
        next_id: &mut u32,
        append_pos: &mut u64,
        new_chunk_table: &mut Vec<ChunkTableEntry>,
        summary: &mut UpdateSummary,
    ) -> Result<Vec<u32>, Error> {
        let file = File::open(source_path).map_err(Error::Io)?;
        let mut reader = std::io::BufReader::new(file);
        let chunks = Chunker::new(&mut reader);
        process_chunk_stream(
            sink,
            chunks,
            chunk_map,
            next_id,
            append_pos,
            new_chunk_table,
            summary,
        )
    }

}

/// Drive a stream of CDC chunks through dedup + append into `sink`.
/// Shared by `create`/`update` (from disk) and `compact` (from memory).
#[allow(clippy::too_many_arguments)]
pub(crate) fn process_chunk_stream<I>(
    sink: &mut File,
    chunks: I,
    chunk_map: &mut HashMap<[u8; 32], ChunkLoc>,
    next_id: &mut u32,
    append_pos: &mut u64,
    new_chunk_table: &mut Vec<ChunkTableEntry>,
    summary: &mut UpdateSummary,
) -> Result<Vec<u32>, Error>
where
    I: Iterator<Item = Result<crate::chunker::Chunk, Error>>,
{
    let mut ids = Vec::new();
    for chunk in chunks {
        let chunk = chunk?;
        let hash = crate::chunk::blake3_hash(&chunk.data);
        summary.reused_logical_bytes += chunk.data.len() as u64;

        if let Some(loc) = chunk_map.get(&hash) {
            summary.reused_chunks += 1;
            ids.push(loc.id);
            continue;
        }

        let (payload, codec, raw_len, blake3) = compress_chunk(&chunk.data)?;
        let offset = *append_pos;
        let record = ChunkRecord {
            comp_len: payload.len() as u32,
            raw_len,
            codec: codec.as_byte(),
            blake3,
        };
        let written = write_chunk(sink, &record, &payload)?;
        *append_pos = offset + written as u64;

        let id = *next_id;
        *next_id += 1;
        let loc = ChunkLoc {
            id,
            offset,
            comp_len: record.comp_len,
            raw_len,
            codec: record.codec,
            blake3,
        };
        chunk_map.insert(hash, loc);
        new_chunk_table.push(ChunkTableEntry {
            offset,
            comp_len: record.comp_len,
            raw_len,
            codec: record.codec,
            blake3,
        });
        summary.new_chunks += 1;
        summary.new_stored_bytes += payload.len() as u64;
        ids.push(id);
    }

    Ok(ids)
}

#[derive(Debug, Clone)]
struct PendingEntry {
    path: String,
    source_path: PathBuf,
    kind: Kind,
    mode: u32,
    mtime: i64,
    raw_size: u64,
}

fn collect_entries(inputs: &[PathBuf]) -> Result<Vec<PendingEntry>, Error> {
    let mut pending: Vec<PendingEntry> = Vec::new();
    for input in inputs {
        let input_path: &Path = input.as_path();
        if !input_path.exists() {
            return Err(Error::format(format!(
                "input does not exist: {}",
                input_path.display()
            )));
        }
        for entry in WalkDir::new(input_path)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            let metadata = entry
                .metadata()
                .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
            let rel = if path == input_path && metadata.is_file() {
                path.file_name()
                    .map(|s| PathBuf::from(s))
                    .unwrap_or_else(|| path.to_path_buf())
            } else {
                path.strip_prefix(input_path)
                    .map(|p| p.to_path_buf())
                    .unwrap_or_else(|_| path.to_path_buf())
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");

            // Skip the archive root itself (e.g. when a single directory is passed,
            // WalkDir yields it with an empty relative path).
            if rel_str.is_empty() {
                continue;
            }

            if !is_safe_path(Path::new(&rel_str)) {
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
                raw_size: metadata.len(),
            });
        }
    }
    pending.sort_by(|a, b| a.path.cmp(&b.path));
    for w in pending.windows(2) {
        if w[0].path == w[1].path {
            return Err(Error::format(format!("duplicate entry: {}", w[0].path)));
        }
    }
    Ok(pending)
}

pub(crate) fn serialize_index_v2(
    chunk_table: &[ChunkTableEntry],
    file_records: &[FileRecord],
) -> Result<Vec<u8>, Error> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&(chunk_table.len() as u32).to_le_bytes());
    for ce in chunk_table {
        ce.encode(&mut buf);
    }
    buf.extend_from_slice(&(file_records.len() as u32).to_le_bytes());
    for fr in file_records {
        fr.encode(&mut buf);
    }
    Ok(buf)
}

fn write_chunk<W: Write + Seek>(
    sink: &mut W,
    record: &ChunkRecord,
    payload: &[u8],
) -> Result<usize, Error> {
    let start = sink.stream_position()?;
    sink.write_all(&record.encode())?;
    sink.write_all(payload)?;
    Ok((sink.stream_position()? - start) as usize)
}
