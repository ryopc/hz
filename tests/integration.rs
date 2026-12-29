//! Integration tests for hz v2 (§6 of the plan).
//!
//! Runs the CLI binary end-to-end plus direct library checks for update/dedup
//! behaviour and corruption detection.

use hz::Writer;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn hz_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hz"))
}

fn run(args: &[&str]) -> std::process::Command {
    let mut cmd = std::process::Command::new(&hz_bin());
    cmd.args(args);
    cmd
}

fn write_file(path: impl AsRef<Path>, data: &[u8]) {
    let path = path.as_ref();
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let mut f = fs::File::create(path).unwrap();
    f.write_all(data).unwrap();
}

fn read_file(path: impl AsRef<Path>) -> Vec<u8> {
    fs::read(path.as_ref()).unwrap()
}

fn src_dir(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("src")
}

#[test]
fn test_empty_dir_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    write_file(root.join("a.txt"), b"hello");
    fs::create_dir_all(root.join("sub")).unwrap();
    write_file(root.join("sub").join("b.txt"), b"world");

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    let out = dir.path().join("out");
    run(&["extract", archive.to_str().unwrap(), "-o", out.to_str().unwrap()])
        .status()
        .unwrap();

    assert_eq!(read_file(&out.join("a.txt")), b"hello");
    assert_eq!(read_file(&out.join("sub").join("b.txt")), b"world");
    assert!(out.join("sub").is_dir());
}

#[test]
fn test_create_extract_byte_match_various_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    let sizes: Vec<usize> = vec![0, 1, 4095, 4096, 4097, 10 * 1024 * 1024];
    for (i, &size) in sizes.iter().enumerate() {
        let data: Vec<u8> = (0..size).map(|j| (j.wrapping_mul(31usize) % 251) as u8).collect();
        write_file(root.join(format!("file_{}.bin", i)), &data);
    }

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    let out = dir.path().join("out");
    run(&["extract", archive.to_str().unwrap(), "-o", out.to_str().unwrap()])
        .status()
        .unwrap();

    for (i, &size) in sizes.iter().enumerate() {
        let expected: Vec<u8> = (0..size).map(|j| (j.wrapping_mul(31) % 251) as u8).collect();
        assert_eq!(read_file(&out.join(format!("file_{}.bin", i))), expected);
    }
}

#[test]
fn test_list_and_stat() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    write_file(root.join("a.txt"), b"hello world");
    fs::create_dir_all(root.join("dir")).unwrap();

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    let out = run(&["list", archive.to_str().unwrap()]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("a.txt"));
    assert!(text.contains("dir"));

    let out = run(&["stat", archive.to_str().unwrap()]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("logical size"));
    assert!(text.contains("storage size"));
    assert!(text.contains("dedup ratio"));
}

#[test]
fn test_update_no_changes_reuses_all() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    let data: Vec<u8> = (0..100_000).map(|j| (j % 251) as u8).collect();
    write_file(root.join("big.bin"), &data);

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    // No-change update: should reuse everything, store ~0 new bytes.
    let summary = writer.update(&archive, &[root.to_path_buf()]).unwrap();
    assert_eq!(summary.new_chunks, 0);
    assert_eq!(summary.new_stored_bytes, 0);
    assert!(summary.reused_chunks > 0);
}

#[test]
fn test_update_insert_at_start_bounds_new_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    let data: Vec<u8> = (0..1_000_000).map(|j| (j % 251) as u8).collect();
    write_file(root.join("big.bin"), &data);

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    // Insert 1 KiB at the very start: only the first ~3 chunks should change.
    let mut inserted = vec![0u8; 1024];
    inserted.extend_from_slice(&data);
    write_file(root.join("big.bin"), &inserted);

    let summary = writer.update(&archive, &[root.to_path_buf()]).unwrap();
    assert!(summary.new_chunks <= 3, "expected <= 3 new chunks, got {}", summary.new_chunks);
}

#[test]
fn test_dedup_duplicate_content() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    let data: Vec<u8> = (0..500_000).map(|j| ((j * 13) % 251) as u8).collect();
    write_file(root.join("copy1.bin"), &data);
    write_file(root.join("copy2.bin"), &data);

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    // Two identical copies should store roughly one copy's worth (dedup).
    let out = run(&["stat", archive.to_str().unwrap()]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let storage: u64 = text
        .lines()
        .find(|l| l.contains("storage size"))
        .unwrap()
        .split_whitespace()
        .nth(2)
        .unwrap()
        .parse()
        .unwrap();
    let entries: usize = text
        .lines()
        .find(|l| l.contains("entries:"))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let single = data.len() as u64;
    assert_eq!(entries, 2); // 2 files (root dir entry is skipped)
    assert!(
        storage <= single,
        "dedup failed: storage {} > single {} for two identical copies",
        storage,
        single
    );
}

#[test]
fn test_update_replace_creates_dead_space() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    let data1: Vec<u8> = (0..100_000).map(|j| (j % 251) as u8).collect();
    let data2: Vec<u8> = (100..200_000).map(|j| (j % 251) as u8).collect();
    write_file(root.join("target.bin"), &data1);

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    // Replace with different content: old chunks become dead space.
    write_file(root.join("target.bin"), &data2);
    let summary = writer.update(&archive, &[root.to_path_buf()]).unwrap();
    assert!(summary.new_chunks > 0);

    // stat should report dead chunks from the old version.
    let out = run(&["stat", archive.to_str().unwrap()]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let dead_line = text
        .lines()
        .find(|l| l.contains("dead chunks"))
        .unwrap();
    let dead: u64 = dead_line.split_whitespace().nth(2).unwrap().parse().unwrap();
    assert!(dead > 0, "expected dead chunks after replace, stat: {}", text);
}

#[test]
fn test_extract_preserves_mode() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    write_file(root.join("exec.sh"), b"#!/bin/sh\nexit 0\n");
    let meta = fs::metadata(root.join("exec.sh")).unwrap();
    let mode = meta.permissions().mode();

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    let out = dir.path().join("out");
    run(&["extract", archive.to_str().unwrap(), "-o", out.to_str().unwrap()])
        .status()
        .unwrap();

    let out_meta = fs::metadata(out.join("exec.sh")).unwrap();
    assert_eq!(out_meta.permissions().mode() & 0o777, mode & 0o777);
}

#[test]
fn test_test_command_detects_chunk_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    write_file(root.join("data.bin"), &vec![0x42u8; 50_000]);

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    // Flip one byte inside the first stored chunk payload.
    let mut bytes = read_file(&archive);
    let flip_pos = 200;
    bytes[flip_pos] ^= 0xff;
    fs::write(&archive, &bytes).unwrap();

    let status = run(&["test", archive.to_str().unwrap()]).status().unwrap();
    assert!(!status.success(), "test should fail on corrupted chunk");
}

#[test]
fn test_accepts_double_dot_filename_component() {
    // A legitimately-named file containing ".." as part of one component must be
    // accepted (component-based path inspection must not confuse it with ParentDir).
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    write_file(root.join("a..b.txt"), b"fine");
    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    let res = writer.create(&archive, &[root.to_path_buf()]);
    assert!(res.is_ok());

    let out = dir.path().join("out");
    run(&["extract", archive.to_str().unwrap(), "-o", out.to_str().unwrap()])
        .status()
        .unwrap();
    assert_eq!(read_file(&out.join("a..b.txt")), b"fine");
}

#[test]
fn test_single_file_create_extract_roundtrip() {
    // Passing a single file directly (not a directory) should use the file name
    // as the entry path, not an empty string.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let data: Vec<u8> = (0..10_000usize).map(|j| (j.wrapping_mul(31usize) % 251) as u8).collect();
    let file_name = "single_file.bin";
    write_file(root.join(file_name), &data);

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.join(file_name)]).unwrap();

    // List should show the file name, not an empty path.
    let out = run(&["list", archive.to_str().unwrap()]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(file_name), "list should contain {}, got: {}", file_name, text);

    // Extract should succeed (no "Is a directory" error).
    let extract_out = dir.path().join("out");
    run(&[
        "extract",
        archive.to_str().unwrap(),
        "-o",
        extract_out.to_str().unwrap(),
    ])
    .status()
    .unwrap();

    assert_eq!(read_file(&extract_out.join(file_name)), data);
}

// Bug fix: checked_sub(20) underflow in recover_footer for small archives.
// When the archive is smaller than one 4 KiB scan block, read_start == 0.
// If the footer magic is at offset >= 20 within the block, the old code
// `read_start.checked_sub(20)` returns None and recovery fails.
#[test]
fn test_recover_footer_small_archive() {
    let dir = tempfile::tempdir().unwrap();
    let root = src_dir(&dir);
    write_file(root.join("small.txt"), b"small content for footer recovery test");

    let archive = dir.path().join("test.hz");
    let writer = Writer::with_default_chunk_avg();
    writer.create(&archive, &[root.to_path_buf()]).unwrap();

    let len = std::fs::metadata(&archive).unwrap().len();
    assert!(len < 4096, "archive must be smaller than one scan block, got {}", len);

    // Append trailing garbage after the footer so the direct trailing-footer read
    // fails and footer recovery (scanning backward for "HZ1E") is exercised.
    // For a sub-4 KiB archive the scan starts at read_start = 0, so the old
    // `read_start.checked_sub(20)` underflows and skips the only candidate.
    let mut bytes = read_file(&archive);
    bytes.extend_from_slice(b"trailing-garbage-bytes-after-footer");
    std::fs::write(&archive, &bytes).unwrap();

    // Reader::open should recover the footer and succeed.
    let reader = hz::Reader::open(&archive).unwrap();
    assert!(!reader.entries().is_empty(), "reader opened successfully");

    let extract_out = dir.path().join("out");
    std::fs::create_dir_all(&extract_out).unwrap();
    let mut out = std::fs::File::create(extract_out.join("small.txt")).unwrap();
    reader.extract_to("small.txt", &mut out).unwrap();
    assert_eq!(read_file(&extract_out.join("small.txt")), b"small content for footer recovery test");
}
