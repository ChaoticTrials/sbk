//! An index whose entries collide on the output filesystem must be refused before
//! any file is written: two entries for one path would be written concurrently
//! with nondeterministic content, and a path that is both a file and a directory
//! prefix would fail halfway through extraction with partial output.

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

fn written_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(read) = fs::read_dir(dir) {
        for e in read {
            let p = e.unwrap().path();
            if p.is_dir() {
                found.extend(written_files(&p));
            } else {
                found.push(p);
            }
        }
    }
    found
}

fn duplicate_of(name: &str) -> impl FnOnce(&mut Vec<IndexEntry>) + '_ {
    move |entries| {
        let mut dup = entries.iter().find(|e| e.path == name).unwrap().clone();
        // A different stream so the two entries would restore different content.
        dup.stream_offset = entries.iter().map(|e| e.stream_offset).max().unwrap_or(0);
        entries.push(dup);
    }
}

fn renamed(from: &str, to: &str) -> impl FnOnce(&mut Vec<IndexEntry>) {
    let (from, to) = (from.to_string(), to.to_string());
    move |entries| {
        let e = entries.iter_mut().find(|e| e.path == from).unwrap();
        e.path = to;
    }
}

const FILES: &[(&str, &[u8])] = &[
    ("a.txt", b"first file"),
    ("x.txt", b"second file"),
    ("z.txt", b"third file"),
];

#[test]
fn decompress_rejects_two_entries_for_the_same_path_and_writes_nothing() {
    let (tmp, archive) = archive_with_edited_index(FILES, duplicate_of("x.txt"));
    let out = tmp.path().join("out");
    let res = sbk(&[
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-q",
    ]);
    assert!(!res.status.success());
    assert!(
        stderr(&res).contains("x.txt") && stderr(&res).contains("more than once"),
        "error must name the duplicated path: {}",
        stderr(&res)
    );
    assert!(written_files(&out).is_empty(), "no file may be written");
}

#[test]
fn extract_of_one_unrelated_file_still_rejects_a_duplicate_elsewhere_in_the_index() {
    let (tmp, archive) = archive_with_edited_index(FILES, duplicate_of("x.txt"));
    let out = tmp.path().join("out");
    let res = sbk(&[
        "extract",
        archive.to_str().unwrap(),
        "a.txt",
        "-o",
        out.to_str().unwrap(),
        "-q",
    ]);
    assert!(!res.status.success());
    assert!(written_files(&out).is_empty());
}

#[test]
fn decompress_rejects_a_file_that_is_also_a_directory_prefix_and_writes_nothing() {
    // `x.txt` becomes `a.txt/inner`: entry `a.txt` is both a file and a directory.
    let (tmp, archive) = archive_with_edited_index(FILES, renamed("x.txt", "a.txt/inner"));
    let out = tmp.path().join("out");
    let res = sbk(&[
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-q",
    ]);
    assert!(!res.status.success());
    let err = stderr(&res);
    assert!(
        err.contains("a.txt") && err.contains("a.txt/inner"),
        "error must name both paths: {err}"
    );
    assert!(written_files(&out).is_empty(), "no partial output");
}

#[test]
fn paths_that_differ_only_by_dot_or_empty_components_are_duplicates() {
    for spelling in ["./x.txt", "x.txt/", ".//x.txt"] {
        let (tmp, archive) = archive_with_edited_index(FILES, renamed("z.txt", spelling));
        let out = tmp.path().join("out");
        let res = sbk(&[
            "decompress",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "-q",
        ]);
        assert!(!res.status.success(), "{spelling:?} must be rejected");
        assert!(written_files(&out).is_empty(), "{spelling:?}: no output");
    }
}

#[test]
fn convert_and_verify_and_info_reject_a_duplicate_path_too() {
    let (tmp, archive) = archive_with_edited_index(FILES, duplicate_of("x.txt"));
    let archive = archive.to_str().unwrap();
    let zip = tmp.path().join("out.zip");
    assert!(
        !sbk(&[
            "convert",
            archive,
            "--format",
            "zip",
            "-o",
            zip.to_str().unwrap()
        ])
        .status
        .success()
    );
    assert!(!zip.exists(), "no output archive for a rejected index");
    assert!(!sbk(&["verify", archive]).status.success());
    let info = sbk(&["info", archive]);
    assert!(!info.status.success());
    assert!(
        stderr(&info).contains("more than once"),
        "{}",
        stderr(&info)
    );
}

#[test]
fn distinct_names_sharing_a_prefix_string_are_not_conflicts() {
    // `a` and `a-b` and `a.d/x` share a string prefix but not a directory prefix.
    let files: &[(&str, &[u8])] = &[("a", b"1"), ("a-b", b"2"), ("a.d/x", b"3")];
    let (tmp, archive) = archive_with_edited_index(files, |_| {});
    let out = tmp.path().join("out");
    let res = sbk(&[
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
        "-q",
    ]);
    assert!(res.status.success(), "{}", stderr(&res));
    assert_eq!(written_files(&out).len(), 3);
}

#[test]
fn case_only_collisions_extract_on_case_sensitive_targets_with_a_warning() {
    // The names differ only after the index edit, so the world itself can be built
    // on a case-insensitive file system.
    let files: &[(&str, &[u8])] = &[("level.dat.txt", b"lower"), ("other.txt", b"upper")];
    let (tmp, archive) = archive_with_edited_index(files, renamed("other.txt", "Level.dat.txt"));
    let out = tmp.path().join("out");
    let res = sbk(&[
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    let err = stderr(&res);
    if cfg!(any(windows, target_os = "macos")) {
        // The two files collide on the default file system there; only the warning matters.
        assert!(err.contains("Warning:"), "{err}");
        return;
    }
    assert!(res.status.success(), "{err}");
    assert!(
        err.contains("Warning:")
            && err.contains("Level.dat.txt")
            && err.contains("level.dat.txt")
            && err.contains("letter case"),
        "expected a case-collision warning naming both paths, got: {err}"
    );
}

#[test]
fn case_collision_between_a_file_and_a_directory_is_worded_accurately() {
    let files: &[(&str, &[u8])] = &[("a/b", b"nested"), ("other.txt", b"file")];
    let (tmp, archive) = archive_with_edited_index(files, renamed("other.txt", "A"));
    let out = tmp.path().join("out");
    let res = sbk(&[
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    let err = stderr(&res);
    assert!(err.contains("Warning:") && err.contains("'A'") && err.contains("'a/b'"));
    assert!(
        !err.contains("differ only by letter case"),
        "'A' and 'a/b' do not differ only by case: {err}"
    );
}

#[test]
fn an_entry_naming_the_output_directory_is_rejected_before_any_file_is_written() {
    for spelling in [".", "./", "./."] {
        let (tmp, archive) = archive_with_edited_index(FILES, renamed("z.txt", spelling));
        let out = tmp.path().join("out");
        let res = sbk(&[
            "decompress",
            archive.to_str().unwrap(),
            "-o",
            out.to_str().unwrap(),
            "-q",
        ]);
        assert!(!res.status.success(), "{spelling:?} must be rejected");
        assert!(
            stderr(&res).contains("output directory"),
            "{spelling:?}: {}",
            stderr(&res)
        );
        assert!(written_files(&out).is_empty(), "{spelling:?}: no output");
    }
}

#[test]
fn archives_without_collisions_print_no_case_warning() {
    let (tmp, archive) = archive_with_edited_index(FILES, |_| {});
    let out = tmp.path().join("out");
    let res = sbk(&[
        "decompress",
        archive.to_str().unwrap(),
        "-o",
        out.to_str().unwrap(),
    ]);
    assert!(res.status.success());
    assert!(!stderr(&res).contains("Warning:"), "{}", stderr(&res));
}
