//! `sbk convert` from SBK must report every error it hits while writing the
//! output archive, including the last bytes of a compressed stream (the
//! final deflate/LZMA block and the gzip/xz trailer) that are only written
//! when the stream is finished. A run that cannot write its complete output
//! exits non-zero and never prints the success line.
//!
//! The tests cap the size of files the `sbk` process may write
//! (`RLIMIT_FSIZE`, with `SIGXFSZ` ignored so the write fails with `EFBIG`)
//! one byte below the size of the complete output, so only the very last
//! write of the archive fails.
#![cfg(unix)]

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use tempfile::{TempDir, tempdir};

/// Deterministic, poorly compressible bytes, so the compressed output spans
/// many writes instead of fitting in the encoder's internal buffer.
fn pseudo_random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed;
    (0..len)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect()
}

fn archive_with_incompressible_files() -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(world.join("data")).unwrap();
    fs::write(world.join("data/a.bin"), pseudo_random_bytes(150_000, 1)).unwrap();
    fs::write(world.join("data/b.bin"), pseudo_random_bytes(90_000, 2)).unwrap();
    fs::write(world.join("notes.txt"), b"plain text that stays raw").unwrap();
    let archive = tmp.path().join("world.sbk");
    let opts = CompressOptions {
        output: archive.clone(),
        threads: 2,
        level: 1,
        algorithm: Algorithm::Zstd,
        max_age: None,
        since: None,
        patterns: FilterMode::None,
        include_session_lock: false,
        quiet: true,
    };
    sbk::compress::compress(&world, &opts).unwrap();
    (tmp, archive)
}

/// Run `sbk convert` with the largest file it may write capped at
/// `max_file_size` bytes.
fn convert_with_file_size_limit(
    archive: &Path,
    format: &str,
    output: &Path,
    max_file_size: u64,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sbk"));
    cmd.args([
        "convert",
        archive.to_str().unwrap(),
        "--to",
        format,
        "-o",
        output.to_str().unwrap(),
    ]);
    // SAFETY: the closure runs in the forked child before exec and only
    // makes the async-signal-safe `signal` and `setrlimit` system calls.
    unsafe {
        cmd.pre_exec(move || {
            if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            let limit = libc::rlimit {
                rlim_cur: max_file_size as libc::rlim_t,
                rlim_max: max_file_size as libc::rlim_t,
            };
            if libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.output().unwrap()
}

/// Size of the complete output archive for `format`, produced without a limit.
fn complete_output_size(archive: &Path, format: &str, dir: &Path) -> u64 {
    let output = dir.join(format!("complete.{format}"));
    let out = Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args([
            "convert",
            archive.to_str().unwrap(),
            "--to",
            format,
            "-o",
            output.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "unlimited convert to {format} must succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::metadata(&output).unwrap().len()
}

fn assert_convert_fails_when_last_byte_cannot_be_written(format: &str) {
    let (tmp, archive) = archive_with_incompressible_files();
    let full_size = complete_output_size(&archive, format, tmp.path());
    let output_name = format!("truncated.{format}");
    let output = tmp.path().join(&output_name);
    let previous = b"previous archive that a failed conversion must keep";
    fs::write(&output, previous).unwrap();
    let mut files_before: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    files_before.sort();

    let out = convert_with_file_size_limit(&archive, format, &output, full_size - 1);

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(
        out.status.code(),
        Some(0),
        "convert to {format} must fail when the last byte of the output cannot be written \
         (complete size {full_size}); stdout: {stdout:?}, stderr: {stderr:?}"
    );
    assert!(
        !stdout.contains("Converted"),
        "a failed convert to {format} must not report success: {stdout:?}"
    );
    // The message must carry the operating-system cause (its text is
    // locale-dependent, the "os error" suffix is not) and the output path.
    assert!(
        stderr.contains("os error") && stderr.contains(output.to_str().unwrap()),
        "a failed convert to {format} must name the output and the I/O cause: {stderr:?}"
    );
    assert_eq!(
        fs::read(&output).unwrap(),
        previous,
        "a failed convert to {format} must leave the existing output untouched"
    );
    let mut files_after: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    files_after.sort();
    assert_eq!(
        files_after, files_before,
        "a failed convert to {format} must not leave a temporary file behind"
    );
}

#[test]
fn convert_to_tar_gz_fails_when_the_gzip_trailer_cannot_be_written() {
    assert_convert_fails_when_last_byte_cannot_be_written("tar.gz");
}

#[test]
fn convert_to_tar_xz_fails_when_the_xz_trailer_cannot_be_written() {
    assert_convert_fails_when_last_byte_cannot_be_written("tar.xz");
}

#[test]
fn convert_to_zip_fails_when_the_central_directory_cannot_be_written() {
    assert_convert_fails_when_last_byte_cannot_be_written("zip");
}

/// A failed finish must leave only sbk's own error on stderr: the zip
/// writer's drop-time retry of the finalization must not print a diagnostic
/// of its own in front of it.
#[test]
fn failed_zip_finish_leaves_only_sbks_error_on_stderr() {
    let (tmp, archive) = archive_with_incompressible_files();
    let full_size = complete_output_size(&archive, "zip", tmp.path());
    let output = tmp.path().join("truncated.zip");

    let out = convert_with_file_size_limit(&archive, "zip", &output, full_size - 1);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "stderr: {stderr:?}");
    assert!(
        !stderr.contains("ZipWriter"),
        "the zip library's own diagnostic must not reach stderr: {stderr:?}"
    );
    assert!(
        stderr.starts_with("error: ") && stderr.trim_end().lines().count() == 1,
        "stderr must hold exactly sbk's one-line error: {stderr:?}"
    );
}

/// A write that fails while entries are still being added abandons a
/// half-written archive; dropping it must not make the zip library print a
/// diagnostic either.
#[test]
fn zip_write_failure_while_adding_entries_leaves_only_sbks_error_on_stderr() {
    let (tmp, archive) = archive_with_incompressible_files();
    let full_size = complete_output_size(&archive, "zip", tmp.path());
    let output = tmp.path().join("truncated.zip");

    let out = convert_with_file_size_limit(&archive, "zip", &output, full_size / 2);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_ne!(out.status.code(), Some(0), "stderr: {stderr:?}");
    assert!(
        stderr.starts_with("error: ") && stderr.trim_end().lines().count() == 1,
        "stderr must hold exactly sbk's one-line error: {stderr:?}"
    );
}

/// The limit itself must not make a conversion fail when the complete
/// archive fits, so the failures above come from the missing last byte.
#[test]
fn convert_succeeds_when_the_output_exactly_fits_the_file_size_limit() {
    let (tmp, archive) = archive_with_incompressible_files();
    for format in ["tar.gz", "tar.xz", "zip"] {
        let full_size = complete_output_size(&archive, format, tmp.path());
        let output = tmp.path().join(format!("fits.{format}"));

        let out = convert_with_file_size_limit(&archive, format, &output, full_size);

        assert_eq!(
            out.status.code(),
            Some(0),
            "convert to {format} must succeed when the output fits: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::metadata(&output).unwrap().len(), full_size);
    }
}

/// Outputs that are not regular files cannot be synced; writing the archive
/// to one must still succeed.
#[test]
fn convert_to_a_non_regular_output_file_succeeds() {
    let (_tmp, archive) = archive_with_incompressible_files();
    for format in ["tar.gz", "tar.xz", "zip"] {
        let out = Command::new(env!("CARGO_BIN_EXE_sbk"))
            .args([
                "convert",
                archive.to_str().unwrap(),
                "--to",
                format,
                "-o",
                "/dev/null",
            ])
            .output()
            .unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "convert to {format} on /dev/null must succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
