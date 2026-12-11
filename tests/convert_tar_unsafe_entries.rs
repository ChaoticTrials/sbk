//! `sbk convert` from a tar archive must not silently drop entries. The tar
//! reader refuses to unpack entries whose path contains a `..` component to
//! prevent directory traversal. Such an entry cannot be stored safely, so the
//! conversion fails with an error naming it, exits non-zero, and leaves no
//! output behind instead of producing an SBK that lacks files.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use flate2::Compression;
use flate2::write::GzEncoder;
use sbk::convert::{ConvertFormat, convert_to_sbk};
use sbk::format::header::Algorithm;
use tempfile::TempDir;

const UNSAFE_ENTRY: &str = "a/../b.txt";

/// Build a tar whose entry names are written verbatim. `Builder::append_data`
/// rejects `..` components, so the header name field is filled directly.
fn tar_with_raw_names(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(1_600_000_000);
        header.set_cksum();
        builder.append(&header, *data).unwrap();
    }
    builder.into_inner().unwrap()
}

fn sample_tar() -> Vec<u8> {
    tar_with_raw_names(&[
        ("kept.txt", b"an ordinary entry"),
        (UNSAFE_ENTRY, b"an entry the tar reader refuses to unpack"),
        ("data/also_kept.txt", b"another ordinary entry"),
    ])
}

fn write_tar_gz(path: &Path, tar: &[u8]) {
    let mut encoder = GzEncoder::new(File::create(path).unwrap(), Compression::default());
    encoder.write_all(tar).unwrap();
    encoder.finish().unwrap();
}

fn write_tar_xz(path: &Path, tar: &[u8]) {
    let mut encoder = xz2::write::XzEncoder::new(File::create(path).unwrap(), 1);
    encoder.write_all(tar).unwrap();
    encoder.finish().unwrap();
}

fn assert_conversion_rejects_unsafe_entry(
    file_name: &str,
    format: ConvertFormat,
    write: fn(&Path, &[u8]),
) {
    let tmp = TempDir::new().unwrap();
    let input = tmp.path().join(file_name);
    write(&input, &sample_tar());
    let output = tmp.path().join("out.sbk");

    let err = convert_to_sbk(&input, &output, format, 1, 1, Algorithm::Zstd)
        .expect_err("an entry the tar reader skips must fail the conversion");

    let message = format!("{err:#}");
    assert!(
        message.contains(UNSAFE_ENTRY),
        "error must name the skipped entry, got: {message}"
    );
    assert!(
        !output.exists(),
        "a failed conversion must not leave an archive behind"
    );
}

#[test]
fn convert_from_tar_gz_rejects_an_entry_with_a_parent_directory_component() {
    assert_conversion_rejects_unsafe_entry("x.tar.gz", ConvertFormat::TarGz, write_tar_gz);
}

#[test]
fn convert_from_tar_xz_rejects_an_entry_with_a_parent_directory_component() {
    assert_conversion_rejects_unsafe_entry("x.tar.xz", ConvertFormat::TarXz, write_tar_xz);
}

#[test]
fn convert_command_exits_non_zero_and_names_the_unsafe_tar_entry() {
    let tmp = TempDir::new().unwrap();
    let input = tmp.path().join("x.tar.gz");
    write_tar_gz(&input, &sample_tar());
    let output = tmp.path().join("out.sbk");

    let out = Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(["convert", input.to_str().unwrap(), "-o"])
        .arg(&output)
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(UNSAFE_ENTRY), "got: {stderr}");
    assert!(!output.exists());
}

#[test]
fn convert_from_tar_gz_keeps_every_entry_of_an_archive_without_unsafe_paths() {
    let tmp = TempDir::new().unwrap();
    let input = tmp.path().join("ok.tar.gz");
    write_tar_gz(
        &input,
        &tar_with_raw_names(&[("kept.txt", b"one"), ("data/also_kept.txt", b"two")]),
    );
    let output = tmp.path().join("ok.sbk");

    convert_to_sbk(&input, &output, ConvertFormat::TarGz, 1, 1, Algorithm::Zstd).unwrap();

    let restored = tmp.path().join("restored");
    sbk::decompress::decompress(&output, &restored, 1).unwrap();
    assert_eq!(std::fs::read(restored.join("kept.txt")).unwrap(), b"one");
    assert_eq!(
        std::fs::read(restored.join("data/also_kept.txt")).unwrap(),
        b"two"
    );
}
