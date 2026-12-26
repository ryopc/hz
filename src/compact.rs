//! Archive compaction (§3.5 of the plan).
//!
//! Rewrites an archive keeping only reachable chunks, converting v1 -> v2 and
//! reclaiming dead space left by `update`.

use crate::{
    chunker::Chunker,
    format::*,
    reader::Reader,
    writer::{process_chunk_stream, serialize_index_v2, ChunkLoc},
    Error,
};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Cursor, Seek, Write};
use std::path::Path;

/// Compact `archive` in place: reachable chunks are rewritten into a new v2
/// file, dead space is reclaimed, and v1 archives are converted to v2.
pub fn compact<P: AsRef<Path>>(archive: P) -> Result<(), Error> {
    let archive = archive.as_ref().to_path_buf();
    let reader = Reader::open(&archive)?;

    let temp = archive.with_extension("hz.compact.tmp");
    let _ = fs::remove_file(&temp);

    let mut sink = File::create(&temp).map_err(Error::Io)?;
    let entries: Vec<crate::format::Entry> = reader.entries().values().cloned().collect();
    let header = HeaderV2 {
        version: VERSION_V2,
        flags: 0,
        chunk_avg: DEFAULT_CHUNK_AVG,
        entry_count: entries.len() as u32,
    };
    sink.write_all(&header.encode())?;

    let mut chunk_map: HashMap<[u8; 32], ChunkLoc> = HashMap::new();
    let mut next_id: u32 = 0;
    let mut append_pos = sink.stream_position()?;
    let mut new_chunk_table: Vec<ChunkTableEntry> = Vec::new();
    let mut file_records: Vec<FileRecord> = Vec::with_capacity(entries.len());

    for entry in &entries {
        match entry.kind {
            Kind::Dir => {
                file_records.push(FileRecord {
                    path: entry.path.clone(),
                    kind: Kind::Dir,
                    mode: entry.mode,
                    mtime: entry.mtime,
                    raw_size: 0,
                    chunk_ids: Vec::new(),
                });
            }
            Kind::File => {
                let mut raw = Vec::with_capacity(entry.raw_size as usize);
                reader.extract_to(&entry.path, &mut raw)?;
                let ids = process_chunk_stream(
                    &mut sink,
                    Chunker::new(Cursor::new(raw.as_slice())),
                    &mut chunk_map,
                    &mut next_id,
                    &mut append_pos,
                    &mut new_chunk_table,
                    &mut Default::default(),
                )?;
                file_records.push(FileRecord {
                    path: entry.path.clone(),
                    kind: Kind::File,
                    mode: entry.mode,
                    mtime: entry.mtime,
                    raw_size: entry.raw_size,
                    chunk_ids: ids,
                });
            }
            Kind::Symlink => {
                eprintln!("hz: skipping symlink: {}", entry.path);
            }
        }
    }
    sink.flush().map_err(Error::Io)?;

    let index_bytes = serialize_index_v2(&new_chunk_table, &file_records)?;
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

    fs::rename(&temp, &archive).map_err(Error::Io)?;
    Ok(())
}
