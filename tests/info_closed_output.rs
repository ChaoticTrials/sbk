//! `info` ends quietly when the program reading its output stops early, as in
//! `sbk info --list world.sbk | head -1`. Any other failure to write the report
//! is still an error.

#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use tempfile::{TempDir, tempdir};

/// Enough entries that the listing is far larger than a pipe buffer.
const FILE_COUNT: usize = 6000;

fn archive_with_many_files() -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    let data = world.join("data");
    fs::create_dir_all(&data).unwrap();
    for i in 0..FILE_COUNT {
        fs::write(data.join(format!("entry-{i:05}.txt")), b"x").unwrap();
    }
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

fn info_command(archive: &Path, list: bool) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_sbk"));
    cmd.arg("info").arg(archive);
    if list {
        cmd.arg("--list");
    }
    cmd
}

fn assert_ended_quietly(stderr: &str, status: std::process::ExitStatus) {
    assert!(
        !stderr.contains("panicked") && !stderr.contains("Broken pipe"),
        "stderr must stay clean: {stderr}"
    );
    assert!(stderr.is_empty(), "stderr must stay empty: {stderr}");
    assert!(status.success(), "exit status: {status}");
}

#[test]
fn info_list_ends_quietly_when_the_reader_closed_the_pipe_before_any_output() {
    let (_tmp, archive) = archive_with_many_files();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    let out = info_command(&archive, true)
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();

    assert_ended_quietly(&String::from_utf8_lossy(&out.stderr), out.status);
}

#[test]
fn info_summary_ends_quietly_when_the_reader_closed_the_pipe() {
    let (_tmp, archive) = archive_with_many_files();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);

    let out = info_command(&archive, false)
        .stdout(writer)
        .stderr(Stdio::piped())
        .output()
        .unwrap();

    assert_ended_quietly(&String::from_utf8_lossy(&out.stderr), out.status);
}

#[test]
fn info_list_ends_quietly_when_the_reader_stops_after_the_first_line() {
    let (_tmp, archive) = archive_with_many_files();

    let mut child = info_command(&archive, true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first_line = String::new();
    {
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        reader.read_line(&mut first_line).unwrap();
    }
    let out = child.wait_with_output().unwrap();

    assert!(first_line.starts_with("SBK Archive:"), "{first_line}");
    assert_ended_quietly(&String::from_utf8_lossy(&out.stderr), out.status);
}

#[test]
fn info_list_fails_when_the_report_cannot_be_written_for_another_reason() {
    let full = Path::new("/dev/full");
    if !full.exists() {
        return;
    }
    let (_tmp, archive) = archive_with_many_files();

    let out = info_command(&archive, true)
        .stdout(fs::OpenOptions::new().write(true).open(full).unwrap())
        .stderr(Stdio::piped())
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "a full device must be an error");
    assert!(stderr.starts_with("error: "), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}
