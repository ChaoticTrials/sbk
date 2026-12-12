//! Names stored in an archive are untrusted. Every place that shows one to the
//! user (the `info --list` tree, warnings, and error messages) must escape
//! control characters, so a hostile archive cannot inject terminal escape
//! sequences or forge extra lines of output. Escaping applies to display only:
//! the stored names and extraction behavior are unchanged.

use std::fs;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use flate2::Compression;
use flate2::write::GzEncoder;
use sbk::convert::{ConvertFormat, convert_to_sbk};
use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::{Algorithm, read_header, write_header};
use sbk::format::index::{IndexEntry, read_index, write_index};
use tempfile::{TempDir, tempdir};

/// A window-title escape sequence terminated by BEL.
const ESCAPE_SEQUENCE_NAME: &str = "a\x1b]0;pwned\x07.txt";
/// A name that would start a forged line if the newline were printed raw.
const FORGED_LINE_NAME: &str = "evil\nFORGED-LINE";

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

/// Archive of three small files whose index has been rewritten by `edit`, so the
/// test can store names no honest `compress` run produces.
fn archive_with_edited_index(edit: impl FnOnce(&mut Vec<IndexEntry>)) -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    for (name, data) in [
        ("a.txt", &b"first file"[..]),
        ("x.txt", &b"second file"[..]),
        ("z.txt", &b"third file"[..]),
    ] {
        fs::write(world.join(name), data).unwrap();
    }
    let archive = tmp.path().join("world.sbk");
    sbk::compress::compress(&world, &opts(&archive)).unwrap();

    let mut f = File::open(&archive).unwrap();
    let mut header = read_header(&mut f).unwrap();
    f.seek(SeekFrom::Start(header.index_offset)).unwrap();
    let codec = sbk::codec::from_algorithm(header.algorithm);
    let mut entries = read_index(
        &mut f,
        header.format_version,
        &*codec,
        header.index_compressed_size,
        header.index_raw_size,
        header.index_checksum,
    )
    .unwrap();
    drop(f);

    edit(&mut entries);

    // The index is the last block of the file, so it can be replaced in place.
    let mut index_bytes = Vec::new();
    let (compressed, raw, checksum) = write_index(
        &entries,
        header.format_version,
        &*codec,
        1,
        &mut index_bytes,
    )
    .unwrap();
    header.index_compressed_size = compressed;
    header.index_raw_size = raw;
    header.index_checksum = checksum;
    header.file_count = entries.len() as u64;

    let mut f = fs::OpenOptions::new().write(true).open(&archive).unwrap();
    f.set_len(header.index_offset).unwrap();
    f.seek(SeekFrom::Start(header.index_offset)).unwrap();
    f.write_all(&index_bytes).unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    write_header(&mut f, &header).unwrap();
    (tmp, archive)
}

fn rename(entries: &mut [IndexEntry], from: &str, to: &str) {
    entries.iter_mut().find(|e| e.path == from).unwrap().path = to.to_string();
}

fn sbk(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(args)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// No output of a run may carry a raw control character other than the newlines
/// that end its own lines.
fn assert_no_raw_control_characters(output: &str) {
    for c in output.chars() {
        assert!(
            !c.is_control() || c == '\n',
            "output contains the raw control character {c:?}: {output:?}"
        );
    }
}

fn decompress(archive: &Path, out: &Path) -> Output {
    sbk(&[
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ])
}

#[test]
fn info_list_escapes_control_characters_in_file_and_directory_names() {
    let (_tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "x.txt", ESCAPE_SEQUENCE_NAME);
        rename(entries, "z.txt", "dir\x1b[2J/inner.txt");
    });

    let res = sbk(&["info", archive.to_str().unwrap(), "--list"]);

    assert!(res.status.success(), "{}", text(&res.stderr));
    let stdout = text(&res.stdout);
    assert_no_raw_control_characters(&stdout);
    assert!(
        stdout.contains("a\\u{1b}]0;pwned\\u{7}.txt"),
        "escaped file name expected: {stdout}"
    );
    assert!(
        stdout.contains("dir\\u{1b}[2J/"),
        "escaped directory name expected: {stdout}"
    );
}

#[test]
fn info_list_cannot_forge_a_line_through_a_newline_in_a_name() {
    let (_tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "x.txt", FORGED_LINE_NAME);
    });

    let res = sbk(&["info", archive.to_str().unwrap(), "--list"]);

    assert!(res.status.success(), "{}", text(&res.stderr));
    let stdout = text(&res.stdout);
    assert!(
        stdout.lines().all(|l| !l.starts_with("FORGED-LINE")),
        "a name must not start a line of its own: {stdout}"
    );
    assert!(stdout.contains("evil\\nFORGED-LINE"), "{stdout}");
}

#[test]
fn info_list_keeps_non_ascii_names_readable() {
    let (_tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "x.txt", "caf\u{e9}/\u{4e16}\u{754c}.txt");
    });

    let res = sbk(&["info", archive.to_str().unwrap(), "--list"]);

    assert!(res.status.success(), "{}", text(&res.stderr));
    let stdout = text(&res.stdout);
    assert!(stdout.contains("caf\u{e9}/"), "{stdout}");
    assert!(stdout.contains("\u{4e16}\u{754c}.txt"), "{stdout}");
}

#[test]
fn verify_escapes_control_characters_in_the_name_of_a_mismatching_file() {
    let (_tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "x.txt", ESCAPE_SEQUENCE_NAME);
        let e = entries
            .iter_mut()
            .find(|e| e.path == ESCAPE_SEQUENCE_NAME)
            .unwrap();
        e.file_checksum ^= 1;
    });

    let res = sbk(&["verify", archive.to_str().unwrap()]);

    assert!(!res.status.success());
    let stderr = text(&res.stderr);
    assert_no_raw_control_characters(&stderr);
    assert!(
        stderr.contains("a\\u{1b}]0;pwned\\u{7}.txt"),
        "escaped name expected: {stderr}"
    );
}

#[test]
fn decompress_escapes_control_characters_in_a_duplicate_path_error() {
    let (tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "x.txt", ESCAPE_SEQUENCE_NAME);
        let mut dup = entries
            .iter()
            .find(|e| e.path == ESCAPE_SEQUENCE_NAME)
            .unwrap()
            .clone();
        dup.stream_offset += 1;
        entries.push(dup);
    });

    let res = decompress(&archive, &tmp.path().join("out"));

    assert!(!res.status.success());
    let stderr = text(&res.stderr);
    assert_no_raw_control_characters(&stderr);
    assert!(
        stderr.contains("a\\u{1b}]0;pwned\\u{7}.txt") && stderr.contains("more than once"),
        "{stderr}"
    );
}

#[test]
fn decompress_escapes_control_characters_in_a_case_collision_warning() {
    let (tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "a.txt", "Name\x1b.txt");
        rename(entries, "x.txt", "name\x1b.txt");
    });

    let res = decompress(&archive, &tmp.path().join("out"));

    assert!(res.status.success(), "{}", text(&res.stderr));
    let stderr = text(&res.stderr);
    assert_no_raw_control_characters(&stderr);
    assert!(
        stderr.contains("Name\\u{1b}.txt") && stderr.contains("differ only by letter case"),
        "{stderr}"
    );
}

#[test]
fn decompress_escapes_control_characters_in_an_unsafe_path_error() {
    let (tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "x.txt", "bad\x1b/../x.txt");
    });
    let out = tmp.path().join("out");

    let res = decompress(&archive, &out);

    assert!(!res.status.success());
    let stderr = text(&res.stderr);
    assert_no_raw_control_characters(&stderr);
    assert!(stderr.contains("bad\\u{1b}/../x.txt"), "{stderr}");
}

#[test]
fn decompress_escapes_control_characters_in_a_file_checksum_error() {
    let (tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "x.txt", ESCAPE_SEQUENCE_NAME);
        let e = entries
            .iter_mut()
            .find(|e| e.path == ESCAPE_SEQUENCE_NAME)
            .unwrap();
        e.file_checksum ^= 1;
    });
    let out = tmp.path().join("out");

    let res = decompress(&archive, &out);

    assert!(!res.status.success());
    let stderr = text(&res.stderr);
    assert_no_raw_control_characters(&stderr);
    assert!(
        stderr.contains("a\\u{1b}]0;pwned\\u{7}.txt") && stderr.contains("checksum mismatch"),
        "{stderr}"
    );
    assert!(
        !out.join(ESCAPE_SEQUENCE_NAME).exists(),
        "a mismatching file must not be written"
    );
}

#[test]
fn convert_escapes_control_characters_in_an_unsafe_path_error() {
    let (tmp, archive) = archive_with_edited_index(|entries| {
        rename(entries, "x.txt", "bad\x1b/../x.txt");
    });
    let output = tmp.path().join("out.zip");

    let res = sbk(&[
        "convert",
        archive.to_str().unwrap(),
        "--to",
        "zip",
        "-o",
        output.to_str().unwrap(),
    ]);

    assert!(!res.status.success());
    let stderr = text(&res.stderr);
    assert_no_raw_control_characters(&stderr);
    assert!(stderr.contains("bad\\u{1b}/../x.txt"), "{stderr}");
}

#[test]
fn tar_conversion_escapes_control_characters_in_an_unsafe_entry_error() {
    let name = "a\x1b[2J/../b.txt";
    let mut builder = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
    header.set_size(1);
    header.set_mode(0o644);
    header.set_mtime(1_600_000_000);
    header.set_cksum();
    builder.append(&header, &b"x"[..]).unwrap();
    let tar = builder.into_inner().unwrap();

    let tmp = tempdir().unwrap();
    let input = tmp.path().join("in.tar.gz");
    let mut encoder = GzEncoder::new(File::create(&input).unwrap(), Compression::default());
    encoder.write_all(&tar).unwrap();
    encoder.finish().unwrap();

    let err = convert_to_sbk(
        &input,
        &tmp.path().join("out.sbk"),
        ConvertFormat::TarGz,
        1,
        1,
        Algorithm::Zstd,
    )
    .expect_err("an unsafe tar entry must fail the conversion");

    let message = format!("{err:#}");
    assert_no_raw_control_characters(&message);
    assert!(message.contains("a\\u{1b}[2J/../b.txt"), "{message}");
}

#[test]
fn zip_conversion_escapes_control_characters_in_compress_warnings() {
    let tmp = tempdir().unwrap();
    let input = tmp.path().join("in.zip");
    let mut writer = zip::write::ZipWriter::new(File::create(&input).unwrap());
    writer
        .start_file(
            "a\x1b]0;pwned\x07.json",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
    // Invalid JSON, so the file is stored raw and compress warns about it by name.
    writer.write_all(b"{not json").unwrap();
    writer.finish().unwrap();
    let output = tmp.path().join("out.sbk");

    let res = sbk(&[
        "convert",
        input.to_str().unwrap(),
        "-o",
        output.to_str().unwrap(),
    ]);

    assert!(res.status.success(), "{}", text(&res.stderr));
    let stderr = text(&res.stderr);
    assert_no_raw_control_characters(&stderr);
    assert!(
        stderr.contains("a\\u{1b}]0;pwned\\u{7}.json"),
        "escaped name expected in the warning: {stderr}"
    );
}
