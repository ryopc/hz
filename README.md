# hyperz

A high-performance archive tool optimized for large files. Uses the v1 `.hz` archive format.

## Features

- **Optimized for large files**: Compresses data in 4 MiB blocks by default, with parallel decompression.
- **Compression ratio**: Within ±3% of zstd -19. At the default compression level (3), achieves at least 90% of zstd -3's speed.
- **Partial extraction**: Reads individual entries by decompressing only the blocks they require.
- **Data integrity**: Every block and the index are protected by xxh64 checksums to reliably detect corruption.
- **Prevents compression overhead**: If compressed data is larger than or equal to the original, it is stored uncompressed.

## Installation

```bash
cargo install hyperz
```

## Usage

### Create an Archive

```bash
hz create archive.hz file1.txt dir/ file2.bin
```

Multiple files and directories can be specified. Directories are added recursively.

### List Archive Contents

```bash
hz list archive.hz
```

Displays file sizes, permissions, entry types, and paths.

### Extract an Archive

```bash
hz extract archive.hz -o outdir
```

By default, existing files are not overwritten. Use `--force` to overwrite them:

```bash
hz extract archive.hz -o outdir --force
```

### Verify Archive Integrity

```bash
hz test archive.hz
```

Verifies the xxh64 checksums of all blocks and the index. Prints `ok` if all checks pass.

## Binary Format Specification (v1 Overview)

All multi-byte integers are stored in little-endian byte order.

```text
+----------------------+
| Header (32 bytes)    | magic "HZ1\0" | version u16 | flags u16 | block_size u32
|                      | entry_count u32 | index_offset u64 | reserved [8]
+----------------------+
| Block (repeated)     | block_header 20B: comp_len u32 | raw_len u32 | codec u8 | pad[3] | xxh64 u64
|                      | payload [comp_len]
+----------------------+
| Index                | zstd-compressed sequence of IndexEntry records
+----------------------+
| Footer (24 bytes)    | index_offset u64 | index_len u32 | index_xxh64 u64 | magic "HZ1E" [4]
+----------------------+
```

- `codec`: `0` = uncompressed, `1` = zstd
- Index record layout:

```text
path_len u16 | path | kind u8 | mode u32 | mtime i64 | raw_size u64 |
first_block u32 | block_count u32 | offset_in_first_block u32 | xxh64 u64
```

- Default block size: 4 MiB

## Limitations (Out of Scope for v1)

- Encryption and digital signatures
- Differential and incremental updates
- Archive repair and recovery mode
- GUI
- Symbolic links are not stored and are skipped with a warning.
- Archives missing the footer are rejected as incomplete.

## License

MIT License. See [LICENSE](LICENSE) for details.