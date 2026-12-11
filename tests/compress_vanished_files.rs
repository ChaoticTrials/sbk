//! A file that is deleted or renamed between enumeration and read (for example
//! a temporary save file of a running server) is omitted from the archive
//! without failing the run, while every other read error still fails it.

use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{Seek, SeekFrom};
use std::path::Path;

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use tempfile::tempdir;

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

fn archived_paths(archive: &Path) -> Vec<String> {
    let mut f = fs::File::open(archive).unwrap();
    let header = sbk::format::header::read_header(&mut f).unwrap();
    let codec = sbk::codec::from_algorithm(header.algorithm);
    f.seek(SeekFrom::Start(header.index_offset)).unwrap();
    sbk::format::index::read_index(
        &mut f,
        header.format_version,
        &*codec,
        header.index_compressed_size,
        header.index_raw_size,
        header.index_checksum,
    )
    .unwrap()
    .into_iter()
    .map(|e| e.path)
    .collect()
}

#[test]
fn file_deleted_after_enumeration_is_omitted_and_compress_succeeds() {
    let world = tempdir().unwrap();
    // JSON is preprocessed before RAW, so the first progress callback runs
    // after enumeration but before `notes.txt` is read.
    fs::write(world.path().join("data.json"), br#"{"a": 1}"#).unwrap();
    let vanishing = world.path().join("notes.txt");
    fs::write(&vanishing, b"temporary save").unwrap();

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let calls = RefCell::new(Vec::new());
    let result = sbk::compress::compress_with_progress(
        world.path(),
        &opts(&archive),
        |done, total, path| {
            if calls.borrow().is_empty() {
                fs::remove_file(&vanishing).unwrap();
            }
            calls.borrow_mut().push((done, total, path.to_string()));
        },
    );

    result.expect("a file that vanished before it was read must not fail the run");
    assert_eq!(archived_paths(&archive), vec!["data.json".to_string()]);

    let calls = calls.into_inner();
    assert_eq!(
        calls.last(),
        Some(&(2, 2, "notes.txt".to_string())),
        "progress must still reach the total when a file vanished: {calls:?}"
    );

    let restore = tempdir().unwrap();
    sbk::decompress::decompress(&archive, restore.path(), 2).unwrap();
    assert_eq!(
        fs::read(restore.path().join("data.json")).unwrap(),
        br#"{"a":1}"#
    );
    assert!(!restore.path().join("notes.txt").exists());
}

#[test]
fn file_deleted_before_its_raw_fallback_is_read_is_omitted() {
    let world = tempdir().unwrap();
    // `broken.json` fails JSON preprocessing and is read again in the RAW
    // group, after the progress callback for `a.json` has deleted it.
    fs::write(world.path().join("a.json"), br#"{"a": 1}"#).unwrap();
    let vanishing = world.path().join("broken.json");
    fs::write(&vanishing, b"{ not json").unwrap();

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let deleted = Cell::new(false);
    let result = sbk::compress::compress_with_progress(world.path(), &opts(&archive), |_, _, _| {
        if !deleted.replace(true) {
            fs::remove_file(&vanishing).unwrap();
        }
    });

    result.expect("a deferred file that vanished before its RAW read must not fail the run");
    assert_eq!(archived_paths(&archive), vec!["a.json".to_string()]);
}

#[test]
fn vanished_file_does_not_mask_a_complete_archive_of_the_remaining_files() {
    let world = tempdir().unwrap();
    fs::write(world.path().join("a.json"), br#"{"a": 1}"#).unwrap();
    fs::write(world.path().join("keep.bin"), b"keep").unwrap();
    let vanishing = world.path().join("gone.bin");
    fs::write(&vanishing, b"gone").unwrap();
    fs::write(world.path().join("zz.bin"), b"last").unwrap();

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let deleted = Cell::new(false);
    sbk::compress::compress_with_progress(world.path(), &opts(&archive), |_, _, _| {
        if !deleted.replace(true) {
            fs::remove_file(&vanishing).unwrap();
        }
    })
    .unwrap();

    assert_eq!(
        archived_paths(&archive),
        vec![
            "a.json".to_string(),
            "keep.bin".to_string(),
            "zz.bin".to_string()
        ]
    );
    let restore = tempdir().unwrap();
    sbk::decompress::decompress(&archive, restore.path(), 2).unwrap();
    assert_eq!(fs::read(restore.path().join("keep.bin")).unwrap(), b"keep");
    assert_eq!(fs::read(restore.path().join("zz.bin")).unwrap(), b"last");
}

/// Permission bits do not restrict root, so this test cannot observe a read error there.
#[cfg(unix)]
#[test]
fn permission_denied_file_still_fails_compress_alongside_a_vanished_file() {
    use std::os::unix::fs::PermissionsExt;

    let world = tempdir().unwrap();
    let probe = world.path().join("probe");
    fs::write(&probe, b"x").unwrap();
    fs::set_permissions(&probe, fs::Permissions::from_mode(0o000)).unwrap();
    let enforced = fs::read(&probe).is_err();
    fs::remove_file(&probe).unwrap();
    if !enforced {
        return;
    }

    fs::write(world.path().join("a.json"), br#"{"a": 1}"#).unwrap();
    let vanishing = world.path().join("gone.bin");
    fs::write(&vanishing, b"gone").unwrap();
    let locked = world.path().join("locked.bin");
    fs::write(&locked, b"locked").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let deleted = Cell::new(false);
    let result = sbk::compress::compress_with_progress(world.path(), &opts(&archive), |_, _, _| {
        if !deleted.replace(true) {
            fs::remove_file(&vanishing).unwrap();
        }
    });
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();

    let err = result.expect_err("a permission error must still fail the run");
    let message = format!("{err:#}");
    assert!(message.contains("locked.bin"), "{message}");
    assert!(message.contains("1 file"), "{message}");
    assert!(
        !message.contains("gone.bin"),
        "a vanished file is not a failure: {message}"
    );
    assert!(!archive.exists());
}
