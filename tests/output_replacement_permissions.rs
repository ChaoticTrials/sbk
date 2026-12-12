//! Replacing an existing output archive keeps that file's permission bits,
//! so a restricted backup does not become readable by other users after the
//! next run. A new output follows the umask like any file created by the
//! shell.

#![cfg(unix)]

use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use sbk::convert::{ConvertFormat, convert_from_sbk};
use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use tempfile::{TempDir, tempdir};

const PREVIOUS: &[u8] = b"previous archive that the new one replaces";

const CONVERT_FORMATS: [(ConvertFormat, &str); 3] = [
    (ConvertFormat::Zip, "zip"),
    (ConvertFormat::TarGz, "tar.gz"),
    (ConvertFormat::TarXz, "tar.xz"),
];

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

fn make_world() -> TempDir {
    let world = tempdir().unwrap();
    fs::write(world.path().join("data.bin"), b"hello world").unwrap();
    world
}

/// Compress a small world into `<tmp>/world.sbk`.
fn small_archive() -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir(&world).unwrap();
    fs::write(world.join("data.bin"), b"hello world").unwrap();
    let archive = tmp.path().join("world.sbk");
    sbk::compress::compress(&world, &opts(&archive)).unwrap();
    (tmp, archive)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// The mode a file created without explicit permissions gets in `dir`, which
/// is what the umask allows.
fn umask_default_mode(dir: &Path) -> u32 {
    let control = dir.join("umask-control");
    File::create(&control).unwrap();
    let m = mode(&control);
    fs::remove_file(&control).unwrap();
    m
}

#[test]
fn compress_keeps_the_permissions_of_the_archive_it_replaces() {
    for existing_mode in [0o600, 0o640, 0o664] {
        let world = make_world();
        let out_dir = tempdir().unwrap();
        let archive = out_dir.path().join("backup.sbk");
        fs::write(&archive, PREVIOUS).unwrap();
        set_mode(&archive, existing_mode);

        sbk::compress::compress(world.path(), &opts(&archive)).unwrap();

        assert_ne!(fs::read(&archive).unwrap(), PREVIOUS, "archive replaced");
        assert_eq!(
            mode(&archive),
            existing_mode,
            "replaced archive must keep mode {existing_mode:o}"
        );
    }
}

#[test]
fn compress_keeps_a_read_only_mode_of_the_archive_it_replaces() {
    let world = make_world();
    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    fs::write(&archive, PREVIOUS).unwrap();
    set_mode(&archive, 0o400);

    sbk::compress::compress(world.path(), &opts(&archive)).unwrap();

    assert_ne!(fs::read(&archive).unwrap(), PREVIOUS, "archive replaced");
    assert_eq!(mode(&archive), 0o400);
}

#[test]
fn compress_to_a_new_output_follows_the_umask() {
    let world = make_world();
    let out_dir = tempdir().unwrap();
    let expected = umask_default_mode(out_dir.path());
    let archive = out_dir.path().join("backup.sbk");

    sbk::compress::compress(world.path(), &opts(&archive)).unwrap();

    assert_eq!(mode(&archive), expected);
}

#[test]
fn convert_keeps_the_permissions_of_the_archive_it_replaces() {
    let (tmp, archive) = small_archive();
    for (format, ext) in CONVERT_FORMATS {
        let output = tmp.path().join(format!("backup.{ext}"));
        fs::write(&output, PREVIOUS).unwrap();
        set_mode(&output, 0o600);

        convert_from_sbk(&archive, &output, format, 2, 1).unwrap();

        assert_ne!(fs::read(&output).unwrap(), PREVIOUS, "{ext} replaced");
        assert_eq!(
            mode(&output),
            0o600,
            "replaced {ext} output must keep mode 600"
        );
        fs::remove_file(&output).unwrap();
    }
}

#[test]
fn convert_to_a_new_output_follows_the_umask() {
    let (tmp, archive) = small_archive();
    let expected = umask_default_mode(tmp.path());
    for (format, ext) in CONVERT_FORMATS {
        let output = tmp.path().join(format!("backup.{ext}"));

        convert_from_sbk(&archive, &output, format, 2, 1).unwrap();

        assert_eq!(mode(&output), expected, "new {ext} output");
        fs::remove_file(&output).unwrap();
    }
}

/// The file a symlinked output points to is the one replaced, so its mode is
/// the one that must be kept, not the mode of the link.
#[test]
fn convert_to_a_symlinked_output_keeps_the_permissions_of_the_link_target() {
    let (tmp, archive) = small_archive();
    let real_dir = tmp.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let target = real_dir.join("backup.zip");
    fs::write(&target, PREVIOUS).unwrap();
    set_mode(&target, 0o600);
    let link = tmp.path().join("backup.zip");
    std::os::unix::fs::symlink("real/backup.zip", &link).unwrap();

    convert_from_sbk(&archive, &link, ConvertFormat::Zip, 2, 1).unwrap();

    assert_ne!(fs::read(&target).unwrap(), PREVIOUS, "target replaced");
    assert_eq!(mode(&target), 0o600);
}

#[test]
fn compress_to_a_symlinked_output_keeps_the_permissions_of_the_link_target() {
    let world = make_world();
    let out_dir = tempdir().unwrap();
    let real_dir = out_dir.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let target = real_dir.join("backup.sbk");
    fs::write(&target, PREVIOUS).unwrap();
    set_mode(&target, 0o600);
    let link = out_dir.path().join("backup.sbk");
    std::os::unix::fs::symlink("real/backup.sbk", &link).unwrap();

    sbk::compress::compress(world.path(), &opts(&link)).unwrap();

    assert_ne!(fs::read(&target).unwrap(), PREVIOUS, "target replaced");
    assert_eq!(mode(&target), 0o600);
}

/// A run that fails after the temporary file was created must not alter the
/// existing output's permissions.
#[test]
fn failed_convert_leaves_the_permissions_of_the_existing_output_unchanged() {
    let (tmp, archive) = small_archive();
    // Truncating the archive makes the conversion fail.
    let len = fs::metadata(&archive).unwrap().len();
    File::options()
        .write(true)
        .open(&archive)
        .unwrap()
        .set_len(len / 2)
        .unwrap();
    let output = tmp.path().join("backup.zip");
    fs::write(&output, PREVIOUS).unwrap();
    set_mode(&output, 0o600);

    assert!(convert_from_sbk(&archive, &output, ConvertFormat::Zip, 2, 1).is_err());

    assert_eq!(fs::read(&output).unwrap(), PREVIOUS);
    assert_eq!(mode(&output), 0o600);
}

/// A `.part` file left behind by a killed run carries the read-only mode
/// copied from the output. It must not block the next run.
#[test]
fn compress_replaces_a_stale_read_only_part_file_left_by_an_interrupted_run() {
    let world = make_world();
    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let stale = out_dir.path().join("backup.sbk.part");
    fs::write(&archive, PREVIOUS).unwrap();
    set_mode(&archive, 0o400);
    fs::write(&stale, b"partial data").unwrap();
    set_mode(&stale, 0o400);

    sbk::compress::compress(world.path(), &opts(&archive)).unwrap();

    assert_ne!(fs::read(&archive).unwrap(), PREVIOUS, "archive replaced");
    assert_eq!(mode(&archive), 0o400);
    assert!(!stale.exists(), "no .part file may remain");
}

#[test]
fn convert_replaces_a_stale_read_only_part_file_left_by_an_interrupted_run() {
    let (tmp, archive) = small_archive();
    let output = tmp.path().join("backup.zip");
    let stale = tmp.path().join("backup.zip.part");
    fs::write(&output, PREVIOUS).unwrap();
    set_mode(&output, 0o400);
    fs::write(&stale, b"partial data").unwrap();
    set_mode(&stale, 0o400);

    convert_from_sbk(&archive, &output, ConvertFormat::Zip, 2, 1).unwrap();

    assert_ne!(fs::read(&output).unwrap(), PREVIOUS, "output replaced");
    assert_eq!(mode(&output), 0o400);
    assert!(!stale.exists(), "no .part file may remain");
}

/// The `.part` path is never written through: a symlink left there is
/// replaced, and the file it points to is untouched.
#[test]
fn a_symlink_at_the_part_path_is_replaced_not_followed() {
    let world = make_world();
    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("backup.sbk");
    let victim = out_dir.path().join("victim");
    fs::write(&victim, b"must stay as it is").unwrap();
    std::os::unix::fs::symlink(&victim, out_dir.path().join("backup.sbk.part")).unwrap();

    sbk::compress::compress(world.path(), &opts(&archive)).unwrap();

    assert_eq!(fs::read(&victim).unwrap(), b"must stay as it is");
    assert!(archive.is_file());
    assert!(!out_dir.path().join("backup.sbk.part").exists());
}
