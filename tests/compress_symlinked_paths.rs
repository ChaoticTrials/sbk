//! Symlinks given on the compress command line: a symlinked output path keeps
//! its link and replaces the file it points to, and a symlinked world
//! directory is archived without being reported as a skipped entry.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use tempfile::tempdir;

const STALE: &[u8] = b"old";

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

fn run_cli(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(args)
        .output()
        .unwrap()
}

fn make_world(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::write(path.join("level.dat"), b"level").unwrap();
    fs::write(path.join("notes.txt"), b"notes").unwrap();
}

fn entry_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).unwrap().file_type().is_symlink()
}

/// Extract `archive` and return the sorted relative paths of its files.
fn archived_paths(archive: &Path) -> Vec<String> {
    let out = tempdir().unwrap();
    sbk::decompress::decompress(archive, out.path(), 2).unwrap();
    let mut paths = Vec::new();
    collect_files(out.path(), out.path(), &mut paths);
    paths.sort();
    paths
}

fn collect_files(root: &Path, dir: &Path, paths: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path: PathBuf = entry.unwrap().path();
        if path.is_dir() {
            collect_files(root, &path, paths);
        } else {
            let rel = path.strip_prefix(root).unwrap();
            paths.push(rel.to_string_lossy().into_owned());
        }
    }
}

#[test]
fn compress_to_a_symlinked_output_replaces_the_link_target_and_keeps_the_link() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    make_world(&world);
    let real_dir = root.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let target = real_dir.join("backup.sbk");
    fs::write(&target, STALE).unwrap();
    let link = root.path().join("backup.sbk");
    symlink("real/backup.sbk", &link).unwrap();

    sbk::compress::compress(&world, &opts(&link)).unwrap();

    assert!(is_symlink(&link), "the output symlink must stay in place");
    assert_eq!(archived_paths(&target), ["level.dat", "notes.txt"]);
    assert_eq!(entry_names(&real_dir), ["backup.sbk"]);
    assert_eq!(
        entry_names(root.path()),
        ["backup.sbk", "real", "world"],
        "no partial file may be left next to the link"
    );
}

#[test]
fn compress_to_a_chain_of_symlinks_replaces_the_final_target() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    make_world(&world);
    let real_dir = root.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let target = real_dir.join("backup.sbk");
    fs::write(&target, STALE).unwrap();
    symlink("backup.sbk", real_dir.join("middle.sbk")).unwrap();
    let link = root.path().join("backup.sbk");
    symlink("real/middle.sbk", &link).unwrap();

    sbk::compress::compress(&world, &opts(&link)).unwrap();

    assert!(is_symlink(&link));
    assert!(is_symlink(&real_dir.join("middle.sbk")));
    assert_eq!(archived_paths(&target), ["level.dat", "notes.txt"]);
    assert_eq!(entry_names(&real_dir), ["backup.sbk", "middle.sbk"]);
}

#[test]
fn compress_to_a_dangling_symlinked_output_creates_the_link_target() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    make_world(&world);
    let real_dir = root.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let link = root.path().join("backup.sbk");
    symlink("real/backup.sbk", &link).unwrap();

    sbk::compress::compress(&world, &opts(&link)).unwrap();

    assert!(is_symlink(&link));
    assert_eq!(
        archived_paths(&real_dir.join("backup.sbk")),
        ["level.dat", "notes.txt"]
    );
    assert_eq!(entry_names(&real_dir), ["backup.sbk"]);
}

#[test]
fn failed_compress_to_a_symlinked_output_keeps_the_link_and_its_target() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    make_world(&world);
    let unreadable = world.join("unreadable.bin");
    fs::write(&unreadable, b"data").unwrap();
    // A file that is listed but cannot be opened fails the run after the
    // output has been prepared. Skip when permissions are not enforced (root).
    fs::set_permissions(
        &unreadable,
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    if fs::File::open(&unreadable).is_ok() {
        return;
    }
    let real_dir = root.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let target = real_dir.join("backup.sbk");
    fs::write(&target, STALE).unwrap();
    let link = root.path().join("backup.sbk");
    symlink("real/backup.sbk", &link).unwrap();

    let result = sbk::compress::compress(&world, &opts(&link));
    fs::set_permissions(
        &unreadable,
        std::os::unix::fs::PermissionsExt::from_mode(0o644),
    )
    .unwrap();

    assert!(result.is_err());
    assert!(is_symlink(&link));
    assert_eq!(fs::read(&target).unwrap(), STALE);
    assert_eq!(entry_names(&real_dir), ["backup.sbk"]);
    assert_eq!(entry_names(root.path()), ["backup.sbk", "real", "world"]);
}

#[test]
fn symlinked_output_resolving_into_the_world_directory_is_not_archived_into_itself() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    make_world(&world);
    let inside = world.join("backup.sbk");
    fs::write(&inside, STALE).unwrap();
    let out_dir = root.path().join("out");
    fs::create_dir(&out_dir).unwrap();
    let link = out_dir.join("latest.sbk");
    symlink("../world/backup.sbk", &link).unwrap();

    sbk::compress::compress(&world, &opts(&link)).unwrap();

    assert!(is_symlink(&link));
    assert_eq!(
        archived_paths(&inside),
        ["level.dat", "notes.txt"],
        "the archive written inside the world must not contain a previous archive"
    );
}

#[test]
fn symlinked_world_directory_is_archived_without_a_skipped_symlink_report() {
    let root = tempdir().unwrap();
    let world = root.path().join("real-world");
    make_world(&world);
    let link = root.path().join("link-world");
    symlink("real-world", &link).unwrap();
    let archive = root.path().join("backup.sbk");

    let output = run_cli(&[
        "compress",
        link.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("skipping symlink"),
        "the world directory is not a skipped entry: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("unsupported"),
        "the world directory must not count as an unsupported entry: {stdout}"
    );
    assert!(
        stdout.contains("Scanned 2 files"),
        "only the two files are scanned: {stdout}"
    );
    assert_eq!(archived_paths(&archive), ["level.dat", "notes.txt"]);
}

#[test]
fn symlinks_inside_a_symlinked_world_directory_are_still_reported_as_skipped() {
    let root = tempdir().unwrap();
    let world = root.path().join("real-world");
    make_world(&world);
    symlink("level.dat", world.join("alias.dat")).unwrap();
    let link = root.path().join("link-world");
    symlink("real-world", &link).unwrap();
    let archive = root.path().join("backup.sbk");

    let output = run_cli(&[
        "compress",
        link.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
    ]);

    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("alias.dat"),
        "the symlink inside the world is reported: {stderr}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("1 unsupported"),
        "only the inner symlink is unsupported: {stdout}"
    );
}
