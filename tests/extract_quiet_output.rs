//! `decompress -q` and `extract -q` suppress progress bars, the summary and
//! non-fatal warnings; errors are still printed. Progress bars are only drawn on
//! a terminal, so these tests use archives that make the command print warnings
//! even when stderr is a pipe: the warnings share the quiet setting with the bars.

use std::fs;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::{Algorithm, read_header, write_header};
use sbk::format::index::{IndexEntry, read_index, write_index};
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

/// Archive of `files` (relative path, contents) whose index has been rewritten by
/// `edit`, so the test can build an index no honest `compress` run produces.
fn archive_with_edited_index(
    files: &[(&str, &[u8])],
    edit: impl FnOnce(&mut Vec<IndexEntry>),
) -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    for (rel, data) in files {
        let path = world.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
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

fn sbk(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(args)
        .output()
        .unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The two names differ only by letter case, which triggers the case-collision
/// warning. The edit happens in the index, so the world builds on any file system.
fn case_colliding_archive() -> (TempDir, PathBuf) {
    let files: &[(&str, &[u8])] = &[("level.dat.txt", b"lower"), ("other.txt", b"upper")];
    archive_with_edited_index(files, |entries| {
        let e = entries.iter_mut().find(|e| e.path == "other.txt").unwrap();
        e.path = "Level.dat.txt".to_string();
    })
}

/// An archived modification time no platform can represent triggers the
/// "could not restore the modification time" warning.
fn unrepresentable_mtime_archive() -> (TempDir, PathBuf) {
    let files: &[(&str, &[u8])] = &[("a.txt", b"first")];
    archive_with_edited_index(files, |entries| {
        for e in entries.iter_mut() {
            e.mtime_ms = i64::MAX;
        }
    })
}

#[test]
fn decompress_quiet_prints_nothing_even_when_the_archive_would_warn() {
    let (tmp, archive) = case_colliding_archive();
    let out = tmp.path().join("out");
    let args = [
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ];

    let loud = sbk(&args);
    assert!(
        stderr(&loud).contains("Warning:"),
        "sanity check: without -q the case collision is reported: {}",
        stderr(&loud)
    );

    let _ = fs::remove_dir_all(&out);
    let quiet = sbk(&[args[0], args[1], args[2], args[3], "-q"]);
    assert!(quiet.status.success(), "{}", stderr(&quiet));
    assert_eq!(stderr(&quiet), "");
    assert!(quiet.stdout.is_empty(), "stdout: {:?}", quiet.stdout);
}

#[test]
fn extract_quiet_prints_nothing_even_when_the_archive_would_warn() {
    let (tmp, archive) = case_colliding_archive();
    let out = tmp.path().join("out");
    let args = [
        "extract",
        archive.to_str().unwrap(),
        "**",
        "-o",
        out.to_str().unwrap(),
    ];

    let loud = sbk(&args);
    assert!(
        stderr(&loud).contains("Warning:"),
        "sanity check: without -q the case collision is reported: {}",
        stderr(&loud)
    );

    let _ = fs::remove_dir_all(&out);
    let quiet = sbk(&[args[0], args[1], args[2], args[3], args[4], "-q"]);
    assert!(quiet.status.success(), "{}", stderr(&quiet));
    assert_eq!(stderr(&quiet), "");
    assert!(quiet.stdout.is_empty(), "stdout: {:?}", quiet.stdout);
}

#[test]
fn quiet_hides_the_unrepresentable_modification_time_warning() {
    let (tmp, archive) = unrepresentable_mtime_archive();
    let out = tmp.path().join("out");
    let args = [
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ];

    let loud = sbk(&args);
    assert!(loud.status.success(), "{}", stderr(&loud));
    if !stderr(&loud).contains("could not restore the modification time") {
        // This platform can represent the stored time, so there is nothing to hide.
        return;
    }

    let _ = fs::remove_dir_all(&out);
    let quiet = sbk(&[args[0], args[1], args[2], args[3], "-q"]);
    assert!(quiet.status.success(), "{}", stderr(&quiet));
    assert_eq!(stderr(&quiet), "");
}

#[test]
fn quiet_still_reports_errors() {
    let (tmp, archive) = archive_with_edited_index(&[("a.txt", b"first")], |_| {});
    let out = tmp.path().join("out");
    let res = sbk(&[
        "extract",
        archive.to_str().unwrap(),
        "missing.txt",
        "-o",
        out.to_str().unwrap(),
        "-q",
    ]);
    assert!(!res.status.success());
    assert!(
        stderr(&res).contains("missing.txt"),
        "errors must survive -q: {}",
        stderr(&res)
    );
}
