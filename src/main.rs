//! Command-line interface for hyperz (§7 of the plan).

use clap::Parser;
use hz::{Reader, Error, Writer};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(name = "hyperz", about = "Large-file-oriented archive tool (hz format v1)")]
enum Cli {
    /// Create an archive from files/directories.
    Create {
        #[arg(value_name = "OUT")]
        out: PathBuf,
        #[arg(value_name = "FILES")]
        files: Vec<PathBuf>,
    },
    /// List archive entries.
    List {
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
    /// Verify archive integrity.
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
                Writer::create(&out, &files)?;
                Ok(())
            }
            Cli::List { archive } => {
                let reader = Reader::open(&archive)?;
                for entry in reader.list() {
                    let kind = match entry.kind {
                        hz::Kind::Dir => "dir",
                        hz::Kind::File => "file",
                        hz::Kind::Symlink => "symlink",
                    };
                    println!(
                        "{:>10}  {:o}  {}  {}",
                        entry.raw_size, entry.mode & 0o777, kind, entry.path
                    );
                }
                Ok(())
            }
            Cli::Extract {
                archive,
                out,
                force,
            } => {
                let mut reader = Reader::open(&archive)?;
                let mut entries: Vec<(String, hz::IndexEntry)> =
                    reader.entries().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                for (path, entry) in entries {
                    extract_one(&mut reader, &out, &path, &entry, force)?;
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
    reader: &mut Reader,
    out: &Path,
    path: &str,
    entry: &hz::IndexEntry,
    force: bool,
) -> Result<(), Error> {
    match entry.kind {
        hz::Kind::Dir => {
            let dest = out.join(path);
            if dest.exists() && !dest.is_dir() {
                return Err(Error::format(format!(
                    "refusing to overwrite non-directory with dir: {}",
                    dest.display()
                )));
            }
            fs::create_dir_all(&dest).map_err(Error::Io)?;
            Ok(())
        }
        hz::Kind::File => {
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
            let data = reader.extract_entry(path)?;
            let mut file = fs::File::create(&dest).map_err(Error::Io)?;
            file.write_all(&data).map_err(Error::Io)?;
            file.sync_all().map_err(Error::Io)?;
            Ok(())
        }
        hz::Kind::Symlink => {
            Err(Error::format(format!(
                "cannot extract symlink entry (v1): {}",
                path
            )))
        }
    }
}
