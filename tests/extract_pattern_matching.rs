//! `extract` fails, before writing anything, when any pattern other than `**`
//! matches no archive entry, and the error names every such pattern.

use std::fs;
use std::path::{Path, PathBuf};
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

/// Builds an archive holding `a.txt` and `sub/b.txt`.
fn make_archive(root: &Path) -> PathBuf {
    let world = root.join("world");
    fs::create_dir_all(world.join("sub")).unwrap();
    fs::write(world.join("a.txt"), b"alpha").unwrap();
    fs::write(world.join("sub").join("b.txt"), b"beta").unwrap();
    let archive = root.join("world.sbk");
    sbk::compress::compress(&world, &opts(&archive)).unwrap();
    archive
}

fn patterns(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

fn run_sbk(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(args)
        .output()
        .unwrap()
}

fn is_empty_dir(path: &Path) -> bool {
    !path.exists() || fs::read_dir(path).unwrap().next().is_none()
}

#[test]
fn two_patterns_that_match_nothing_are_an_error_naming_both() {
    let tmp = tempdir().unwrap();
    let archive = make_archive(tmp.path());
    let out = tmp.path().join("out");

    let err = sbk::extract::extract(&archive, &patterns(&["typo1", "typo2"]), &out, 2)
        .unwrap_err()
        .to_string();

    assert!(err.contains("typo1"), "error must name typo1: {err}");
    assert!(err.contains("typo2"), "error must name typo2: {err}");
    assert!(is_empty_dir(&out), "nothing may be written");
}

#[test]
fn an_unmatched_pattern_next_to_a_matching_one_is_an_error_and_writes_nothing() {
    let tmp = tempdir().unwrap();
    let archive = make_archive(tmp.path());
    let out = tmp.path().join("out");

    let err = sbk::extract::extract(&archive, &patterns(&["a.txt", "typo"]), &out, 2)
        .unwrap_err()
        .to_string();

    assert!(err.contains("typo"), "error must name the pattern: {err}");
    assert!(
        !err.contains("a.txt"),
        "a pattern that matched must not be reported: {err}"
    );
    assert!(
        is_empty_dir(&out),
        "no file may be written when a pattern is unmatched"
    );
}

#[test]
fn a_single_unmatched_pattern_keeps_its_error_message() {
    let tmp = tempdir().unwrap();
    let archive = make_archive(tmp.path());
    let out = tmp.path().join("out");

    let err = sbk::extract::extract(&archive, &patterns(&["typo"]), &out, 2)
        .unwrap_err()
        .to_string();

    assert_eq!(err, "No files matched pattern 'typo'");
}

#[test]
fn the_error_lists_every_unmatched_pattern_in_the_order_given() {
    let tmp = tempdir().unwrap();
    let archive = make_archive(tmp.path());
    let out = tmp.path().join("out");

    let err = sbk::extract::extract(&archive, &patterns(&["zzz", "a.txt", "yyy"]), &out, 2)
        .unwrap_err()
        .to_string();

    assert_eq!(err, "No files matched patterns 'zzz', 'yyy'");
}

#[test]
fn all_patterns_matching_extracts_the_union() {
    let tmp = tempdir().unwrap();
    let archive = make_archive(tmp.path());
    let out = tmp.path().join("out");

    let n = sbk::extract::extract(&archive, &patterns(&["a.txt", "sub/*"]), &out, 2).unwrap();

    assert_eq!(n, 2);
    assert_eq!(fs::read(out.join("a.txt")).unwrap(), b"alpha");
    assert_eq!(fs::read(out.join("sub").join("b.txt")).unwrap(), b"beta");
}

#[test]
fn match_everything_pattern_next_to_an_unmatched_pattern_is_still_an_error() {
    let tmp = tempdir().unwrap();
    let archive = make_archive(tmp.path());
    let out = tmp.path().join("out");

    let err = sbk::extract::extract(&archive, &patterns(&["**", "typo"]), &out, 2)
        .unwrap_err()
        .to_string();

    assert_eq!(err, "No files matched pattern 'typo'");
    assert!(is_empty_dir(&out));
}

#[test]
fn match_everything_pattern_on_an_empty_archive_extracts_zero_files() {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    let archive = tmp.path().join("empty.sbk");
    sbk::compress::compress(&world, &opts(&archive)).unwrap();
    let out = tmp.path().join("out");

    let n = sbk::extract::extract(&archive, &patterns(&["**"]), &out, 2).unwrap();

    assert_eq!(n, 0);
}

#[test]
fn cli_extract_with_two_unmatched_patterns_exits_with_an_error_naming_them() {
    let tmp = tempdir().unwrap();
    let archive = make_archive(tmp.path());
    let out = tmp.path().join("out");

    let result = run_sbk(&[
        "extract",
        archive.to_str().unwrap(),
        "typo1",
        "typo2",
        "-o",
        out.to_str().unwrap(),
    ]);

    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(stderr.contains("'typo1'"), "stderr: {stderr}");
    assert!(stderr.contains("'typo2'"), "stderr: {stderr}");
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        !stdout.contains("Extracted"),
        "no success line may be printed: {stdout}"
    );
}
