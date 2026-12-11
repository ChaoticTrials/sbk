//! Errors reach the user complete: the message names the archive path when it
//! cannot be opened and includes the underlying cause of a wrapped failure,
//! not only the outermost context.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::tempdir;

fn run_sbk(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(args)
        .output()
        .unwrap()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_missing_archive_error_names_path(args_for: impl Fn(&str) -> Vec<String>) {
    let tmp = tempdir().unwrap();
    let missing = tmp.path().join("typo.sbk");
    let missing_str = missing.to_str().unwrap();
    let args = args_for(missing_str);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    let out = run_sbk(&args);

    assert_eq!(out.status.code(), Some(1), "args: {args:?}");
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains(missing_str),
        "error must name the missing archive path {missing_str}, got: {stderr}"
    );
    assert!(
        stderr.contains("No such file or directory"),
        "error must keep the operating system cause, got: {stderr}"
    );
}

#[test]
fn verify_of_missing_archive_names_the_path() {
    assert_missing_archive_error_names_path(|a| vec!["verify".into(), a.into()]);
}

#[test]
fn info_of_missing_archive_names_the_path() {
    assert_missing_archive_error_names_path(|a| vec!["info".into(), a.into()]);
}

#[test]
fn decompress_of_missing_archive_names_the_path() {
    let out_dir = tempdir().unwrap();
    let out_dir_str = out_dir.path().to_str().unwrap().to_string();
    assert_missing_archive_error_names_path(|a| {
        vec![
            "decompress".into(),
            a.into(),
            "-o".into(),
            out_dir_str.clone(),
        ]
    });
}

#[test]
fn extract_of_missing_archive_names_the_path() {
    let out_dir = tempdir().unwrap();
    let out_dir_str = out_dir.path().to_str().unwrap().to_string();
    assert_missing_archive_error_names_path(|a| {
        vec![
            "extract".into(),
            a.into(),
            "**".into(),
            "-o".into(),
            out_dir_str.clone(),
        ]
    });
}

fn assert_convert_error_shows_cause(file_name: &str, outer: &str, cause_fragment: &str) {
    let tmp = tempdir().unwrap();
    let archive = tmp.path().join(file_name);
    fs::write(&archive, b"this is neither gzip, xz nor zip data at all").unwrap();
    let output = tmp.path().join("out.sbk");

    let out = run_sbk(&[
        "convert",
        archive.to_str().unwrap(),
        "-o",
        output.to_str().unwrap(),
    ]);

    assert_eq!(out.status.code(), Some(1));
    let stderr = stderr_of(&out);
    let line = stderr
        .lines()
        .find(|l| l.contains(outer))
        .unwrap_or_else(|| panic!("expected an error mentioning {outer:?}, got: {stderr}"));
    // Remove the archive path so a fragment cannot match the file name.
    let without_path = line.replace(archive.to_str().unwrap(), "");
    assert!(
        without_path.to_lowercase().contains(cause_fragment),
        "error line must carry the underlying cause {cause_fragment:?}, got: {line}"
    );
    assert!(!Path::new(&output).exists());
}

#[test]
fn convert_of_corrupt_tar_gz_reports_the_gzip_cause() {
    assert_convert_error_shows_cause("corrupt.tar.gz", "failed to unpack tar.gz", "gzip");
}

#[test]
fn convert_of_corrupt_tar_xz_reports_the_xz_cause() {
    assert_convert_error_shows_cause("corrupt.tar.xz", "failed to unpack tar.xz", "stream");
}

#[test]
fn convert_of_corrupt_zip_reports_the_zip_cause() {
    assert_convert_error_shows_cause("corrupt.zip", "failed to read ZIP", "invalid");
}

#[test]
fn convert_of_missing_tar_gz_reports_the_operating_system_cause() {
    let tmp = tempdir().unwrap();
    let missing = tmp.path().join("gone.tar.gz");

    let out = run_sbk(&[
        "convert",
        missing.to_str().unwrap(),
        "-o",
        tmp.path().join("out.sbk").to_str().unwrap(),
    ]);

    assert_eq!(out.status.code(), Some(1));
    let stderr = stderr_of(&out);
    assert!(stderr.contains(missing.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("No such file or directory"), "{stderr}");
}

const GLOB_SYNTAX_ERROR: &str = "Pattern syntax error";

fn assert_invalid_pattern_reports_glob_error_once(out: &Output) {
    assert_eq!(out.status.code(), Some(1));
    let stderr = stderr_of(out);
    assert!(
        stderr.contains("Invalid glob pattern '['"),
        "error must name the pattern, got: {stderr}"
    );
    assert_eq!(
        stderr.matches(GLOB_SYNTAX_ERROR).count(),
        1,
        "the glob error must appear exactly once, got: {stderr}"
    );
}

#[test]
fn compress_with_invalid_exclude_pattern_reports_the_glob_error_once() {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    fs::write(world.join("a.txt"), b"data").unwrap();
    let archive = tmp.path().join("out.sbk");

    let out = run_sbk(&[
        "compress",
        world.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
        "--exclude",
        "[",
    ]);

    assert_invalid_pattern_reports_glob_error_once(&out);
}

#[test]
fn extract_with_invalid_pattern_reports_the_glob_error_once() {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    fs::write(world.join("a.txt"), b"data").unwrap();
    let archive = tmp.path().join("out.sbk");
    let compressed = run_sbk(&[
        "compress",
        world.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
        "--quiet",
    ]);
    assert_eq!(compressed.status.code(), Some(0));

    let out = run_sbk(&[
        "extract",
        archive.to_str().unwrap(),
        "[",
        "-o",
        tmp.path().join("restored").to_str().unwrap(),
    ]);

    assert_invalid_pattern_reports_glob_error_once(&out);
}

/// Runs `args_for(archive)` against an archive file holding `contents` and
/// checks that the error names the archive and explains the header problem.
fn assert_unreadable_header_error_names_path(
    contents: &[u8],
    reason_fragment: &str,
    args_for: impl Fn(&str, &str) -> Vec<String>,
) {
    let tmp = tempdir().unwrap();
    let archive = tmp.path().join("bad.sbk");
    fs::write(&archive, contents).unwrap();
    let archive_str = archive.to_str().unwrap();
    let out_str = tmp.path().join("out").to_str().unwrap().to_string();
    let args = args_for(archive_str, &out_str);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    let out = run_sbk(&args);

    assert_eq!(out.status.code(), Some(1), "args: {args:?}");
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains(&format!("failed to read SBK header from '{archive_str}'")),
        "error must name the archive path, got: {stderr}"
    );
    assert!(
        stderr.contains(reason_fragment),
        "error must say why the header is unreadable ({reason_fragment:?}), got: {stderr}"
    );
    assert!(
        !stderr.contains("failed to fill whole buffer"),
        "error must not expose the bare I/O message, got: {stderr}"
    );
}

const TOO_SHORT: &str = "too short to be an SBK archive";

/// Builds a command line from an archive path and an output path.
type CommandArgs = fn(&str, &str) -> Vec<String>;

fn archive_commands() -> Vec<(&'static str, CommandArgs)> {
    vec![
        ("info", |a, _| vec!["info".into(), a.into()]),
        ("verify", |a, _| vec!["verify".into(), a.into()]),
        ("decompress", |a, o| {
            vec!["decompress".into(), a.into(), "-o".into(), o.into()]
        }),
        ("extract", |a, o| {
            vec![
                "extract".into(),
                a.into(),
                "**".into(),
                "-o".into(),
                o.into(),
            ]
        }),
        ("convert", |a, o| {
            vec![
                "convert".into(),
                a.into(),
                "--to".into(),
                "zip".into(),
                "-o".into(),
                format!("{o}.zip"),
            ]
        }),
    ]
}

#[test]
fn every_archive_command_names_the_path_for_a_too_short_file() {
    for (name, args_for) in archive_commands() {
        println!("command: {name}");
        assert_unreadable_header_error_names_path(b"junk\n", TOO_SHORT, args_for);
    }
}

#[test]
fn every_archive_command_names_the_path_for_an_empty_file() {
    for (name, args_for) in archive_commands() {
        println!("command: {name}");
        assert_unreadable_header_error_names_path(b"", TOO_SHORT, args_for);
    }
}

#[test]
fn every_archive_command_names_the_path_for_a_file_with_the_wrong_magic() {
    let not_sbk = vec![b'x'; 200];
    for (name, args_for) in archive_commands() {
        println!("command: {name}");
        assert_unreadable_header_error_names_path(&not_sbk, "Not an SBK archive", args_for);
    }
}
