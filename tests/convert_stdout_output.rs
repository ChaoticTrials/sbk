//! When `sbk convert` writes its output archive to the process's stdout
//! (`-o /dev/stdout`), the stream carries only the archive bytes. The success
//! summary is a status message and goes to stderr in that case, so a consumer
//! reading the pipe never sees data after the end of the archive.

#![cfg(unix)]

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use tempfile::TempDir;

/// Compress a small world into `<tmp>/world.sbk`.
fn small_archive() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(world.join("data")).unwrap();
    fs::write(world.join("data/notes.txt"), b"hello world, a test file").unwrap();
    let archive = tmp.path().join("world.sbk");
    let opts = CompressOptions {
        output: archive.clone(),
        threads: 2,
        level: 1,
        algorithm: Algorithm::Zstd,
        max_age: None,
        since: None,
        patterns: FilterMode::None,
        include_session_lock: false,
        quiet: true,
    };
    sbk::compress::compress(&world, &opts).unwrap();
    (tmp, archive)
}

/// Run `sbk convert <archive> --to <format> -o /dev/stdout` with stdout
/// connected to a pipe and return everything the process wrote.
fn convert_to_stdout(archive: &Path, format: &str) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args([
            "convert",
            archive.to_str().unwrap(),
            "--to",
            format,
            "-o",
            "/dev/stdout",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "convert failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

#[test]
fn tar_gz_written_to_stdout_has_no_data_after_the_archive() {
    let (_tmp, archive) = small_archive();
    let out = convert_to_stdout(&archive, "tar.gz");

    // A buffered reader over a slice consumes exactly the bytes the gzip
    // member needs, so whatever is left over is data after the archive.
    let mut rest: &[u8] = &out.stdout;
    let mut tar_bytes = Vec::new();
    flate2::bufread::GzDecoder::new(&mut rest)
        .read_to_end(&mut tar_bytes)
        .unwrap();
    assert!(
        rest.is_empty(),
        "stdout carries {} bytes after the gzip stream: {:?}",
        rest.len(),
        String::from_utf8_lossy(rest)
    );

    let mut names = Vec::new();
    for entry in tar::Archive::new(tar_bytes.as_slice()).entries().unwrap() {
        names.push(
            entry
                .unwrap()
                .path()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        );
    }
    assert_eq!(names, ["data/notes.txt"]);
}

#[test]
fn tar_xz_written_to_stdout_has_no_data_after_the_archive() {
    let (_tmp, archive) = small_archive();
    let out = convert_to_stdout(&archive, "tar.xz");

    let mut rest: &[u8] = &out.stdout;
    let mut tar_bytes = Vec::new();
    xz2::bufread::XzDecoder::new(&mut rest)
        .read_to_end(&mut tar_bytes)
        .unwrap();
    assert!(
        rest.is_empty(),
        "stdout carries {} bytes after the xz stream: {:?}",
        rest.len(),
        String::from_utf8_lossy(rest)
    );
}

#[test]
fn summary_for_stdout_output_is_reported_on_stderr() {
    let (_tmp, archive) = small_archive();
    let out = convert_to_stdout(&archive, "tar.gz");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Converted 1 file(s)"),
        "summary missing from stderr: {stderr}"
    );
}

#[test]
fn summary_for_a_regular_output_file_stays_on_stdout() {
    let (tmp, archive) = small_archive();
    let output = tmp.path().join("world.tar.gz");
    let out = Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args([
            "convert",
            archive.to_str().unwrap(),
            "--to",
            "tar.gz",
            "-o",
            output.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Converted 1 file(s)"),
        "summary missing from stdout: {stdout}"
    );
}
