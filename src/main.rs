//! Command-line interface for hyperz (v2).

use clap::Parser;
use hz::{Entry, Error, Kind, Reader, Writer};
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(name = "hz", about = "Content-defined chunking archive tool (hz format v2)")]
enum Cli {
    /// Create a new v2 archive from files/directories.
    Create {
        #[arg(value_name = "OUT")]
        out: PathBuf,
        #[arg(value_name = "FILES")]
        files: Vec<PathBuf>,
    },
    /// Append-update an existing v2 archive (dedupes unchanged chunks).
    Update {
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        #[arg(value_name = "FILES")]
        files: Vec<PathBuf>,
    },
    /// List archive entries.
    List {
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
    },
    /// Print archive statistics (logical/storage size, dedup ratio, dead space).
    Stat {
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
    },
    /// Compact an archive (reclaim dead space; convert v1 -> v2).
    Compact {
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
    },
    /// Extract an archive to a directory.
    Extract {
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
        #[arg(long, short = 'o', default_value = ".")]
        out: PathBuf,
        #[arg(long)]
        force: bool,
    },
    /// Verify archive integrity (all chunk checksums).
    Test {
        #[arg(value_name = "ARCHIVE")]
        archive: PathBuf,
    },
}

fn main() {
    match Cli::parse().run() {
        Ok(()) => {}
        Err(e) => {
            eprintln!("error: {}", e);
            std::process::exit(1);
        }
    }
}

trait CliRun {
    fn run(self) -> Result<(), Error>;
}

impl CliRun for Cli {
    fn run(self) -> Result<(), Error> {
        match self {
            Cli::Create { out, files } => {
                if files.is_empty() {
                    return Err(Error::format("no input files specified"));
                }
                let writer = Writer::with_default_chunk_avg();
                writer.create(&out, &files)?;
                Ok(())
            }
            Cli::Update { archive, files } => {
                if files.is_empty() {
                    return Err(Error::format("no input files specified"));
                }
                let writer = Writer::with_default_chunk_avg();
                let summary = writer.update(&archive, &files)?;
                eprintln!(
                    "update: {} new chunks, {} reused, {} new stored bytes in {}ms",
                    summary.new_chunks, summary.reused_chunks, summary.new_stored_bytes, summary.elapsed_ms
                );
                Ok(())
            }
            Cli::List { archive } => {
                let reader = Reader::open(&archive)?;
                for entry in reader.list() {
                    let kind = match entry.kind {
                        Kind::Dir => "dir",
                        Kind::File => "file",
                        Kind::Symlink => "symlink",
                    };
                    println!(
                        "{:>10}  {:o}  {}  {}",
                        entry.raw_size, entry.mode & 0o777, kind, entry.path
                    );
                }
                Ok(())
            }
            Cli::Stat { archive } => {
                let reader = Reader::open(&archive)?;
                let mut logical = 0u64;
                let mut storage = 0u64;
                let mut chunk_count = 0u64;
                let mut total_chunk_len = 0u64;
                for entry in reader.list() {
                    logical += entry.raw_size;
                    for cref in &entry.chunks {
                        chunk_count += 1;
                        total_chunk_len += cref.raw_len as u64;
                    }
                }
                // Storage = sum of comp_len over the (deduped) chunk table.
                let chunk_table = reader.chunk_table();
                for ce in chunk_table {
                    storage += ce.comp_len as u64;
                }
                // Dead space = table chunks not referenced by any file record (by offset).
                let mut referenced: std::collections::HashSet<u64> = std::collections::HashSet::new();
                for entry in reader.list() {
                    for cref in &entry.chunks {
                        referenced.insert(cref.offset);
                    }
                }
                let mut dead_chunks = 0u64;
                let mut dead_bytes = 0u64;
                for ce in chunk_table {
                    if !referenced.contains(&ce.offset) {
                        dead_chunks += 1;
                        dead_bytes += ce.comp_len as u64;
                    }
                }
                let dedup_ratio = if logical > 0 {
                    storage as f64 / logical as f64
                } else {
                    0.0
                };
                let avg_chunk = if chunk_count > 0 {
                    total_chunk_len / chunk_count
                } else {
                    0
                };
                println!("version:         v{}", reader.version());
                println!("entries:         {}", reader.entries().len());
                println!("chunks:          {}", chunk_count);
                println!("dead chunks:     {} ({} bytes)", dead_chunks, dead_bytes);
                println!("logical size:    {} bytes", logical);
                println!("storage size:    {} bytes", storage);
                println!("dedup ratio:     {:.2}x (storage/logical)", 1.0 / dedup_ratio.max(1e-6));
                println!("avg chunk len:   {} bytes", avg_chunk);
                Ok(())
            }
            Cli::Compact { archive } => {
                hz::compact::compact(&archive)?;
                eprintln!("compact: done");
                Ok(())
            }
            Cli::Extract {
                archive,
                out,
                force,
            } => {
                let reader = Reader::open(&archive)?;
                let mut entries: Vec<(String, hz::Entry)> =
                    reader.entries().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                for (path, entry) in entries {
                    extract_one(&reader, &out, &path, &entry, force)?;
                }
                Ok(())
            }
            Cli::Test { archive } => {
                Reader::open(&archive)?.test()?;
                println!("ok: {} ({} entries)", archive.display(), reader_entries(&archive)?);
                Ok(())
            }
        }
    }
}

fn reader_entries(archive: &Path) -> Result<usize, Error> {
    Ok(Reader::open(archive)?.entries().len())
}

fn extract_one(
    reader: &Reader,
    out: &Path,
    path: &str,
    entry: &Entry,
    force: bool,
) -> Result<(), Error> {
    if path.is_empty() && entry.kind == Kind::File {
        return Err(Error::format(format!(
            "invalid empty entry path in archive: {:?}",
            entry.path
        )));
    }
    match entry.kind {
        Kind::Dir => {
            let dest = out.join(path);
            if dest.exists() && !dest.is_dir() {
                return Err(Error::format(format!(
                    "refusing to overwrite non-directory with dir: {}",
                    dest.display()
                )));
            }
            fs::create_dir_all(&dest).map_err(Error::Io)?;
            set_permissions(&dest, entry.mode)?;
            Ok(())
        }
        Kind::File => {
            let dest = out.join(path);
            if dest.exists() && !force {
                return Err(Error::format(format!(
                    "file already exists (use --force to overwrite): {}",
                    dest.display()
                )));
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(Error::Io)?;
            }
            let mut file = File::create(&dest).map_err(Error::Io)?;
            reader.extract_to(path, &mut file)?;
            file.sync_all().map_err(Error::Io)?;
            set_permissions(&dest, entry.mode)?;
            Ok(())
        }
        Kind::Symlink => Err(Error::format(format!(
            "cannot extract symlink entry: {}",
            path
        ))),
    }
}

fn set_permissions(path: &Path, mode: u32) -> Result<(), Error> {
    let mut perms = fs::metadata(path).map_err(Error::Io)?.permissions();
    perms.set_mode(mode & 0o777);
    fs::set_permissions(path, perms).map_err(Error::Io)
}
