//! Compression must not silently drop files that passed the filters but could
//! not be archived (unreadable files, directories that cannot be walked), and
//! its summary must keep filter skips apart from unsupported entries.
//! Names that cannot be stored faithfully as UTF-8 index paths are unsupported
//! entries: they are skipped with a warning instead of being archived lossily.

#![cfg(unix)]

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use sbk::format::index::IndexEntry;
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

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Permission bits do not restrict root, so those tests cannot observe a read error.
fn permissions_are_enforced(probe: &Path) -> bool {
    let file = probe.join("permission_probe");
    fs::write(&file, b"x").unwrap();
    set_mode(&file, 0o000);
    let enforced = fs::read(&file).is_err();
    set_mode(&file, 0o600);
    fs::remove_file(&file).unwrap();
    enforced
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn unreadable_file_fails_compress_and_names_the_file() {
    let world = tempdir().unwrap();
    if !permissions_are_enforced(world.path()) {
        return;
    }
    fs::write(world.path().join("level.dat"), b"level").unwrap();
    fs::write(world.path().join("other.bin"), b"other").unwrap();
    set_mode(&world.path().join("level.dat"), 0o000);

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let result = sbk::compress::compress(world.path(), &opts(&archive));
    set_mode(&world.path().join("level.dat"), 0o600);

    let err = result.expect_err("an unreadable file must fail the run");
    let message = format!("{err:#}");
    assert!(
        message.contains("level.dat"),
        "error must name the file: {message}"
    );
    assert!(
        message.contains("1 file"),
        "error must state how many files were not archived: {message}"
    );
    assert!(!archive.exists(), "no incomplete archive may be published");
    let leftovers: Vec<_> = fs::read_dir(out_dir.path()).unwrap().collect();
    assert!(
        leftovers.is_empty(),
        "no partial file may remain: {leftovers:?}"
    );
}

#[test]
fn unreadable_file_leaves_existing_output_untouched() {
    let world = tempdir().unwrap();
    if !permissions_are_enforced(world.path()) {
        return;
    }
    fs::write(world.path().join("level.dat"), b"level").unwrap();
    set_mode(&world.path().join("level.dat"), 0o000);

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let previous = b"COMPLETE ARCHIVE FROM THE PREVIOUS RUN".to_vec();
    fs::write(&archive, &previous).unwrap();

    let result = sbk::compress::compress(world.path(), &opts(&archive));
    set_mode(&world.path().join("level.dat"), 0o600);

    assert!(result.is_err());
    assert_eq!(fs::read(&archive).unwrap(), previous);
}

#[test]
fn unwalkable_directory_fails_compress_and_names_the_directory() {
    let world = tempdir().unwrap();
    if !permissions_are_enforced(world.path()) {
        return;
    }
    fs::write(world.path().join("other.bin"), b"other").unwrap();
    let hidden = world.path().join("region");
    fs::create_dir(&hidden).unwrap();
    fs::write(hidden.join("r.0.0.mca"), b"region").unwrap();
    set_mode(&hidden, 0o000);

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let result = sbk::compress::compress(world.path(), &opts(&archive));
    set_mode(&hidden, 0o755);

    let err = result.expect_err("a directory that cannot be walked must fail the run");
    let message = format!("{err:#}");
    assert!(
        message.contains("region"),
        "error must name the directory: {message}"
    );
    assert!(!archive.exists());
}

#[test]
fn unwalkable_directory_covered_by_an_exclude_pattern_does_not_fail_compress() {
    let world = tempdir().unwrap();
    if !permissions_are_enforced(world.path()) {
        return;
    }
    fs::write(world.path().join("keep.bin"), b"keep").unwrap();
    let cache = world.path().join("cache");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("entry"), b"cached").unwrap();
    set_mode(&cache, 0o000);

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let mut options = opts(&archive);
    options.patterns = FilterMode::Exclude(vec![glob::Pattern::new("cache/**").unwrap()]);
    let result = sbk::compress::compress(world.path(), &options);
    set_mode(&cache, 0o755);

    result.expect("an excluded directory that cannot be read must not fail the run");
    assert!(archive.exists());
}

#[test]
fn unwalkable_directory_not_covered_by_an_exclude_pattern_still_fails_compress() {
    let world = tempdir().unwrap();
    if !permissions_are_enforced(world.path()) {
        return;
    }
    let cache = world.path().join("cache");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("entry"), b"cached").unwrap();
    set_mode(&cache, 0o000);

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let mut options = opts(&archive);
    options.patterns = FilterMode::Exclude(vec![glob::Pattern::new("*.tmp").unwrap()]);
    let result = sbk::compress::compress(world.path(), &options);
    set_mode(&cache, 0o755);

    assert!(result.is_err());
}

#[test]
fn unreadable_world_directory_fails_even_when_a_pattern_matches_its_absolute_path() {
    let parent = tempdir().unwrap();
    if !permissions_are_enforced(parent.path()) {
        return;
    }
    let world = parent.path().join("backups").join("world");
    fs::create_dir_all(&world).unwrap();
    fs::write(world.join("level.dat"), b"level").unwrap();
    set_mode(&world, 0o000);

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let mut options = opts(&archive);
    options.patterns = FilterMode::Exclude(vec![glob::Pattern::new("*backups*").unwrap()]);
    let result = sbk::compress::compress(&world, &options);
    set_mode(&world, 0o755);

    assert!(
        result.is_err(),
        "exclude patterns apply to world-relative paths, never to the world directory itself"
    );
    assert!(!archive.exists());
}

#[test]
fn quiet_run_with_unreadable_file_exits_non_zero_and_reports_on_stderr() {
    let world = tempdir().unwrap();
    if !permissions_are_enforced(world.path()) {
        return;
    }
    fs::write(world.path().join("level.dat"), b"level").unwrap();
    set_mode(&world.path().join("level.dat"), 0o000);

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let output = run_cli(&[
        "compress",
        world.path().to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
        "-q",
    ]);
    set_mode(&world.path().join("level.dat"), 0o600);

    assert_ne!(output.status.code(), Some(0), "must exit non-zero");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("level.dat"),
        "stderr must name the file: {stderr}"
    );
    assert!(!archive.exists());
}

#[test]
fn summary_separates_filter_skips_from_unsupported_entries() {
    let world = tempdir().unwrap();
    fs::write(world.path().join("keep.bin"), b"keep").unwrap();
    fs::write(world.path().join("drop.tmp"), b"drop").unwrap();
    std::os::unix::fs::symlink(world.path().join("keep.bin"), world.path().join("link.bin"))
        .unwrap();
    fs::write(world.path().join("back\\slash.bin"), b"name").unwrap();

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let output = run_cli(&[
        "compress",
        world.path().to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
        "--exclude",
        "*.tmp",
    ]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "unsupported entries are not errors"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("1 skipped by filters"),
        "only the excluded file is a filter skip: {stdout}"
    );
    assert!(
        stdout.contains("2 unsupported"),
        "symlink and backslash name are unsupported entries: {stdout}"
    );
}

fn read_archive_index(archive: &Path) -> Vec<IndexEntry> {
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
}

/// Create a file whose name is `raw` (bytes that are not valid UTF-8). Returns
/// `None` when the filesystem refuses such names (some only accept UTF-8).
fn write_non_utf8_file(dir: &Path, raw: &[u8], contents: &[u8]) -> Option<PathBuf> {
    let path = dir.join(OsStr::from_bytes(raw));
    fs::write(&path, contents).ok().map(|()| path)
}

#[test]
fn non_utf8_names_are_skipped_instead_of_stored_lossily() {
    let world = tempdir().unwrap();
    fs::write(world.path().join("keep.bin"), b"keep").unwrap();
    // Two names that differ only in their invalid byte: stored lossily, both
    // would become the same index path.
    if write_non_utf8_file(world.path(), b"a\xE9.txt", b"first").is_none()
        || write_non_utf8_file(world.path(), b"a\xE8.txt", b"second").is_none()
    {
        return;
    }
    let dir = world.path().join(OsStr::from_bytes(b"dir\xFF"));
    if fs::create_dir(&dir).is_err() {
        return;
    }
    fs::write(dir.join("inner.bin"), b"inner").unwrap();

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    sbk::compress::compress(world.path(), &opts(&archive))
        .expect("unsupported names are skipped, not errors");

    let entries = read_archive_index(&archive);
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    assert!(
        paths.iter().all(|p| !p.contains('\u{FFFD}')),
        "no index path may contain a replacement character: {paths:?}"
    );
    let unique: HashSet<&str> = paths.iter().copied().collect();
    assert_eq!(
        unique.len(),
        paths.len(),
        "duplicate index paths: {paths:?}"
    );
    assert_eq!(paths, vec!["keep.bin"], "only the UTF-8 name is archived");
}

#[test]
fn non_utf8_name_is_reported_as_unsupported_with_a_warning() {
    let world = tempdir().unwrap();
    fs::write(world.path().join("keep.bin"), b"keep").unwrap();
    if write_non_utf8_file(world.path(), b"a\xE9.txt", b"name").is_none() {
        return;
    }

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let output = run_cli(&[
        "compress",
        world.path().to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);

    assert_eq!(
        output.status.code(),
        Some(0),
        "unsupported entries are not errors"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Warning: skipping") && stderr.contains("not valid UTF-8"),
        "stderr must warn about the skipped name: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("included 1 ") && stdout.contains("1 unsupported"),
        "the non-UTF-8 name is counted as unsupported: {stdout}"
    );
}
