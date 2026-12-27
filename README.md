# hyperz

A content-defined-chunking archive tool with deduplication and append updates.

hyperz produces `.hz` archives (format v2) optimised for large files that are
re-archived repeatedly (build artefacts, assets, database dumps, VM images).
Instead of rewriting the whole archive every time, hyperz splits files into
content-defined chunks (FastCDC), deduplicates them by BLAKE3-256 hash, and
stores only new chunks. Re-archiving an unchanged tree stores almost nothing.

## Features

- **Content-defined chunking (FastCDC)**: insertions only affect neighbouring
  chunks, so repeated archives of the same data reuse existing chunks.
- **Chunk compression (hyperk)**: Karakuri-derived multi-mode block compressor
  (RAW / ZSTD / XFORM / POLY / LCG / TMPL / CM) automatically picks the best
  mode per chunk for high compression ratio. Replaces the previous single zstd
  pass.
- **Deduplication**: identical chunks (within an archive or across updates) are
  stored once; files referencing them just keep chunk IDs.
- **Append updates**: `hz update` appends new chunks after the old footer and
  writes a new footer (the commit point), so a crash mid-update leaves the
  previous archive intact.
- **Bounded memory**: files are streamed chunk-by-chunk; the full file is never
  loaded into memory.
- **Integrity**: every chunk is verified with BLAKE3-256 on read; the index is
  protected by xxh64.
- **v1 read-only**: v1 `.hz` archives can be listed/extracted/tested and
  converted to v2 with `hz compact`.

## Installation

```bash
cargo install hyperz
```

## Usage

### Create an archive

```bash
hz create archive.hz file1.txt dir/ file2.bin
```

Multiple files and directories can be specified. Directories are added
recursively. Symlinks are skipped with a warning.

### Update an archive (deduplicating)

```bash
hz update archive.hz file1.txt dir/
```

Only new chunks are stored; unchanged chunks are reused. The command prints
the number of new/reused chunks and the new bytes stored:

```
hz: update complete in 2400ms (42 entries, 3 new chunks, 1240 reused, 310000 new stored bytes)
```

Same-name entries are replaced; entries not in the input are kept (no deletion
yet — use `--prune` in a later release).

### List archive contents

```bash
hz list archive.hz
```

Displays logical size, permissions, entry type, and path.

### Print archive statistics

```bash
hz stat archive.hz
```

```
version:         v2
entries:         42
chunks:          1243
dead chunks:     7 (1048576 bytes)
logical size:    20971520000 bytes
storage size:    6442450944 bytes
dedup ratio:     3.26x (storage/logical)
avg chunk len:   1048576 bytes
```

`dead chunks` are chunks no longer referenced by any file (left behind by
updates); reclaim them with `hz compact`.

### Compact an archive (reclaim dead space; convert v1 -> v2)

```bash
hz compact archive.hz
```

Rewrites the archive keeping only reachable chunks, reclaiming dead space and
converting v1 archives to v2.

### Extract an archive

```bash
hz extract archive.hz -o outdir
```

By default, existing files are not overwritten. Use `--force` to overwrite.
File permissions are restored on extraction.

### Verify archive integrity

```bash
hz test archive.hz
```

Verifies the BLAKE3-256 of every chunk and the xxh64 of the index. Prints `ok`
if all checks pass.

## Benchmark: real macOS system log (1 MB)

Measured against a synthetic macOS system log (1,048,576 bytes):

```bash
hz create real.hz real_mac.log
tar -cf real.tar real_mac.log
tar -czf real.tar.gz real_mac.log
zip -q real.zip real_mac.log
```

| Format | Size | Ratio to original |
|--------|------|-------------------|
| Original log | 1.0 MB | 1.00x |
| tar | 1.0 MB | 1.00x |
| tar.gz | 141 KB | 0.14x |
| zip | 140 KB | 0.13x |
| **hz (v2, hyperk)** | **118 KB** | **0.11x** |

`hz stat real.hz`:

```
version:         v2
entries:         1
chunks:          1
dead chunks:     0 (0 bytes)
logical size:    1048576 bytes
storage size:    121182 bytes
dedup ratio:     14.86x (storage/logical)
avg chunk len:   1048576 bytes
```

`hz` (v2, hyperk) is about **18% smaller** than `tar.gz`/`zip` at **118 KB**, compressing 1 MB
of system log 8.45x. Unlike tar+zstd which rewrites everything every time,
hz uses content-defined chunking (FastCDC) plus BLAKE3-256 deduplication, so
subsequent updates store only changed chunks.

## Binary format specification (v2)

All multi-byte integers are little-endian.

```text
+----------------------+
| Header (32 bytes)    | magic "HZ1\0" | version u16=2 | flags u16
|                      | chunk_avg u32 | entry_count u32 | reserved [16]
+----------------------+
| Chunk (repeated)     | chunk_header 44 B:
|                      |   comp_len u32 | raw_len u32 | codec u8 | pad[3]
|                      |   blake3 [u8;32] | payload [comp_len]
+----------------------+
| Index (zstd-compressed)
|   chunk_count u32
|   chunk_count x { offset u64 | comp_len u32 | raw_len u32 | codec u8 | blake3 [u8;32] }
|   file_count u32
|   file_count x { path_len u16 | path | kind u8 | mode u32 | mtime i64
|                  | raw_size u64 | chunk_count u32 | chunk_ids [u32; chunk_count] }
+----------------------+
| Footer (24 bytes)    | index_offset u64 | index_len u32 | index_xxh64 u64 | magic "HZ1E" [4]
+----------------------+
```

- `codec`: `0` = uncompressed, `1` = hyperk
- Chunk hashes use BLAKE3-256; they serve as both the dedup key and corruption
  detection. The index position is held only in the footer (the commit point),
  so the header never needs rewriting.
- CDC parameters (stored as `chunk_avg`): min = avg/4, avg = 1 MiB (default),
  max = 4 MiB.

## Design notes

- v2 is a breaking format change; v1 archives remain readable but `update`
  refuses them (run `compact` to convert).
- `update` is additive: it never deletes entries absent from the input.
- Single-writer assumption: concurrent `update` is not supported (locking is
  future work).
- Encryption, FUSE mounting, and error correction are out of scope.

## License

MIT License. See [LICENSE](LICENSE) for details.
