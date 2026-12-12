//! `sbk verify` must tell the user what it found: every frame whose checksum
//! does not match is named on stderr, and a clean archive is confirmed on
//! stdout. The exit code is 0 only when nothing failed.

use std::fs;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::frame_dir::{FrameDir, read_frame_dir};
use sbk::format::header::{Algorithm, read_header};
use tempfile::{TempDir, tempdir};

fn opts(output: &Path) -> CompressOptions {
    CompressOptions {
        output: output.to_path_buf(),
        threads: 2,
        level: 1,
        algorithm: Algorithm::Zstd,
        max_age: None,
        since: None,
        patterns: FilterMode::None,
        include_session_lock: false,
        quiet: true,
    }
}

/// Archive with one RAW file and one JSON file, so two groups hold a frame.
fn archive_with_raw_and_json_frames() -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    fs::write(world.join("notes.txt"), b"plain text that stays raw").unwrap();
    fs::write(world.join("config.json"), br#"{ "key": "value" }"#).unwrap();
    let archive = tmp.path().join("world.sbk");
    sbk::compress::compress(&world, &opts(&archive)).unwrap();
    (tmp, archive)
}

fn read_frame_directory(archive: &Path) -> FrameDir {
    let mut f = File::open(archive).unwrap();
    let header = read_header(&mut f).unwrap();
    f.seek(SeekFrom::Start(header.frame_dir_offset)).unwrap();
    read_frame_dir(&mut f, header.frame_size_bytes).unwrap()
}

/// Flip every bit of the first byte of frame `frame` in `group`.
fn corrupt_frame(archive: &Path, group: usize, frame: usize) {
    let dir = read_frame_directory(archive);
    let offset = dir.groups[group][frame].frame_offset;
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(archive)
        .unwrap();
    let mut byte = [0u8; 1];
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.read_exact(&mut byte).unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.write_all(&[byte[0] ^ 0xFF]).unwrap();
}

fn run_verify(archive: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(["verify", archive.to_str().unwrap()])
        .output()
        .unwrap()
}

#[test]
fn verify_of_clean_archive_confirms_success_and_exits_zero() {
    let (_tmp, archive) = archive_with_raw_and_json_frames();

    let out = run_verify(&archive);

    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("verified"),
        "a successful run must print a confirmation line: {stdout:?}"
    );
    assert!(
        out.stderr.is_empty(),
        "a successful run must not write to stderr: {:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn verify_names_the_corrupted_frame_on_stderr_and_exits_one() {
    let (_tmp, archive) = archive_with_raw_and_json_frames();
    let dir = read_frame_directory(&archive);
    assert!(
        !dir.groups[3].is_empty(),
        "fixture must hold a RAW frame (group 3)"
    );
    corrupt_frame(&archive, 3, 0);

    let out = run_verify(&archive);

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("group 3") && stderr.contains("frame 0"),
        "stderr must name the group and frame index: {stderr:?}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("verified"),
        "a failed run must not claim success"
    );
}

#[test]
fn verify_reports_every_corrupted_frame_not_only_the_first() {
    let (_tmp, archive) = archive_with_raw_and_json_frames();
    let dir = read_frame_directory(&archive);
    assert!(
        !dir.groups[2].is_empty() && !dir.groups[3].is_empty(),
        "fixture must hold JSON (group 2) and RAW (group 3) frames"
    );
    corrupt_frame(&archive, 2, 0);
    corrupt_frame(&archive, 3, 0);

    let out = run_verify(&archive);

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("group 2") && stderr.contains("group 3"),
        "every corrupted frame must be named: {stderr:?}"
    );
}

/// Format-version-1 archive (no per-stream checksums) whose only frames belong to
/// the MCA group, so no entry in it has a checksum that verify could compare.
fn legacy_archive_with_mca_frame_only() -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mcap_v1_region.sbk");
    let archive = tmp.path().join("legacy.sbk");
    fs::copy(&fixture, &archive).unwrap();
    (tmp, archive)
}

/// Declare one byte more than the frame really decompresses to. The frame
/// checksum covers the compressed bytes, so it stays valid.
fn raise_declared_frame_size(archive: &Path, group: usize, frame: usize) {
    let mut f = File::open(archive).unwrap();
    let header = read_header(&mut f).unwrap();
    drop(f);
    let dir = read_frame_directory(archive);
    // frame_count: u32 per group, then 20 bytes per frame (offset u64,
    // compressed_sz u32, raw_sz u32, checksum u32).
    let preceding: usize = (0..group).map(|g| dir.groups[g].len() * 20).sum();
    let raw_sz_pos =
        header.frame_dir_offset + ((group + 1) * 4 + preceding + frame * 20 + 12) as u64;
    let mut f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(archive)
        .unwrap();
    let mut raw = [0u8; 4];
    f.seek(SeekFrom::Start(raw_sz_pos)).unwrap();
    f.read_exact(&mut raw).unwrap();
    let raised = u32::from_le_bytes(raw) + 1;
    f.seek(SeekFrom::Start(raw_sz_pos)).unwrap();
    f.write_all(&raised.to_le_bytes()).unwrap();
}

#[test]
fn verify_fails_when_a_frame_without_checkable_entries_does_not_decompress_cleanly() {
    let (_tmp, archive) = legacy_archive_with_mca_frame_only();
    assert_eq!(
        run_verify(&archive).status.code(),
        Some(0),
        "the unmodified legacy archive must verify"
    );
    assert!(
        !read_frame_directory(&archive).groups[0].is_empty(),
        "fixture must hold an MCA frame (group 0)"
    );
    raise_declared_frame_size(&archive, 0, 0);

    let out = run_verify(&archive);

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("decompress"),
        "stderr must say the frame failed to decompress: {stderr:?}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("verified"),
        "a failed run must not claim success"
    );
}
