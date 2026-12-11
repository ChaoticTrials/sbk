//! Extraction restores modification times exactly, including times before the
//! Unix epoch that have a fractional second.

use std::fs;
use std::path::Path;

use filetime::FileTime;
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

/// Stamps `path` with `unix_seconds` and `nanos`, compresses and extracts the
/// world, and returns the restored time of the file.
fn round_trip_mtime(unix_seconds: i64, nanos: u32) -> FileTime {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    let file = world.join("old.txt");
    fs::write(&file, b"payload").unwrap();
    filetime::set_file_mtime(&file, FileTime::from_unix_time(unix_seconds, nanos)).unwrap();

    let archive = tmp.path().join("world.sbk");
    sbk::compress::compress(&world, &opts(&archive)).unwrap();

    let out = tmp.path().join("out");
    sbk::extract::extract(&archive, &["**".to_string()], &out, 2).unwrap();
    assert_eq!(fs::read(out.join("old.txt")).unwrap(), b"payload");
    FileTime::from_last_modification_time(&fs::metadata(out.join("old.txt")).unwrap())
}

#[test]
fn negative_fractional_mtime_is_restored_exactly() {
    // 1969-12-31 23:59:58.5 UTC, which is -1500 ms.
    let restored = round_trip_mtime(-2, 500_000_000);
    assert_eq!(restored.unix_seconds(), -2);
    assert_eq!(restored.nanoseconds(), 500_000_000);
}

#[test]
fn negative_whole_second_mtime_is_restored_exactly() {
    let restored = round_trip_mtime(-3, 0);
    assert_eq!(restored.unix_seconds(), -3);
    assert_eq!(restored.nanoseconds(), 0);
}

#[test]
fn positive_fractional_mtime_is_restored_to_the_millisecond() {
    let restored = round_trip_mtime(1_600_000_000, 250_000_000);
    assert_eq!(restored.unix_seconds(), 1_600_000_000);
    assert_eq!(restored.nanoseconds(), 250_000_000);
}
