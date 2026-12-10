//! Compression must not silently drop files that passed the filters but could
//! not be archived (unreadable files, directories that cannot be walked), and
//! its summary must keep filter skips apart from unsupported entries.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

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
