//! A zip archive is written with a seekable output, because each local file
//! header is patched with the final sizes once its data is written. Zip
//! output to a pipe or FIFO therefore cannot work, and `sbk convert` must say
//! so, naming the output and the alternative, instead of failing with a bare
//! "Illegal seek" error. tar.gz and tar.xz stream and keep working.
#![cfg(unix)]

use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use tempfile::TempDir;

fn small_archive() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(world.join("data")).unwrap();
    fs::write(world.join("data/notes.txt"), b"hello world, a test file").unwrap();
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

fn make_fifo(path: &Path) {
    let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated string for the whole call.
    let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo: {}", std::io::Error::last_os_error());
}

/// Run `sbk convert` writing to the FIFO at `fifo` while a reader drains it,
/// and return the process output with the bytes the reader received.
fn convert_to_fifo(archive: &Path, format: &str, fifo: &Path) -> (Output, Vec<u8>) {
    let reader_path = fifo.to_path_buf();
    let reader = thread::spawn(move || {
        let mut data = Vec::new();
        fs::File::open(reader_path)
            .unwrap()
            .read_to_end(&mut data)
            .unwrap();
        data
    });
    let out = Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args([
            "convert",
            archive.to_str().unwrap(),
            "--to",
            format,
            "-o",
            fifo.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    // A run that never opened the FIFO leaves the reader blocked in open();
    // a non-blocking write open releases it and fails harmlessly if the
    // reader is already gone.
    let _ = fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(fifo);
    (out, reader.join().unwrap())
}

#[test]
fn zip_output_to_a_fifo_fails_naming_the_output_and_the_seekable_requirement() {
    let (tmp, archive) = small_archive();
    let fifo = tmp.path().join("pipe.zip");
    make_fifo(&fifo);

    let (out, _received) = convert_to_fifo(&archive, "zip", &fifo);

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr:?}");
    assert!(
        stderr.contains(fifo.to_str().unwrap()),
        "the error must name the output: {stderr:?}"
    );
    assert!(
        stderr.contains("seekable") && stderr.contains("tar.gz"),
        "the error must state the seekable requirement and the alternative: {stderr:?}"
    );
    assert!(
        !stderr.contains("Illegal seek") && !stderr.contains("ZipWriter"),
        "the error must not leak the raw seek failure: {stderr:?}"
    );
}

#[test]
fn zip_output_to_stdout_pipe_fails_with_the_seekable_requirement() {
    let (_tmp, archive) = small_archive();

    let out = Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args([
            "convert",
            archive.to_str().unwrap(),
            "--to",
            "zip",
            "-o",
            "/dev/stdout",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr:?}");
    assert!(out.stdout.is_empty(), "no archive bytes may reach the pipe");
    assert!(
        stderr.contains("/dev/stdout") && stderr.contains("seekable"),
        "the error must name the output and the seekable requirement: {stderr:?}"
    );
}

#[test]
fn zip_output_to_a_seekable_character_device_still_succeeds() {
    let (_tmp, archive) = small_archive();

    let out = Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args([
            "convert",
            archive.to_str().unwrap(),
            "--to",
            "zip",
            "-o",
            "/dev/null",
        ])
        .output()
        .unwrap();

    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn tar_gz_output_to_a_fifo_streams_a_readable_archive() {
    let (tmp, archive) = small_archive();
    let fifo = tmp.path().join("pipe.tar.gz");
    make_fifo(&fifo);

    let (out, received) = convert_to_fifo(&archive, "tar.gz", &fifo);

    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut tar_bytes = Vec::new();
    flate2::read::GzDecoder::new(received.as_slice())
        .read_to_end(&mut tar_bytes)
        .unwrap();
    let names: Vec<String> = tar::Archive::new(tar_bytes.as_slice())
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["data/notes.txt"]);
}
