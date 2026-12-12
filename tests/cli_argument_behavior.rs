//! Behavior of the `sbk` command line itself, checked by running the binary:
//! exit status, stdout/stderr, filter list syntax, option validation order, and
//! `convert --to` handling.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::{TempDir, tempdir};

fn run_in(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap()
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(args)
        .output()
        .unwrap()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn path_str(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// A world with raw files and one JSON file, named so that the filter tests can
/// include or exclude them by extension.
fn make_world(root: &Path) -> PathBuf {
    let world = root.join("world");
    fs::create_dir_all(world.join("data")).unwrap();
    fs::write(world.join("level.dat.txt"), b"level").unwrap();
    fs::write(world.join("a.zip.txt"), b"a").unwrap();
    fs::write(world.join("b.log"), b"b").unwrap();
    fs::write(world.join("c.bin"), b"c").unwrap();
    fs::write(world.join("data").join("d.json"), b"{\"k\": 1}").unwrap();
    world
}

/// Which of the fixture files the archive lists. `info --list` prints a tree, so
/// files are identified by their leaf names.
fn archived_names(archive: &Path) -> Vec<String> {
    let out = run(&["info", path_str(archive), "--list"]);
    assert_eq!(out.status.code(), Some(0), "info failed: {}", stderr(&out));
    let listing = stdout(&out);
    ["level.dat.txt", "a.zip.txt", "b.log", "c.bin", "d.json"]
        .into_iter()
        .filter(|name| listing.contains(name))
        .map(str::to_string)
        .collect()
}

fn compress_ok(args: &[&str]) {
    let out = run(args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "compress failed: {}",
        stderr(&out)
    );
}

fn compressed_world() -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("world.sbk");
    compress_ok(&["compress", path_str(&world), "-o", path_str(&archive), "-q"]);
    (tmp, archive)
}

// ---- exit status and quiet mode --------------------------------------------

#[test]
fn successful_compress_exits_zero_and_prints_a_summary() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("world.sbk");

    let out = run(&["compress", path_str(&world), "-o", path_str(&archive)]);

    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(
        stdout(&out).contains("Done in "),
        "stdout: {}",
        stdout(&out)
    );
    assert!(archive.is_file());
}

#[test]
fn quiet_compress_prints_nothing_on_success() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("world.sbk");

    for flag in ["-q", "--quiet"] {
        let _ = fs::remove_file(&archive);
        let out = run(&["compress", path_str(&world), "-o", path_str(&archive), flag]);

        assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
        assert_eq!(stdout(&out), "", "{flag} must silence stdout");
        assert_eq!(stderr(&out), "", "{flag} must silence stderr");
        assert!(archive.is_file());
    }
}

#[test]
fn quiet_compress_still_reports_errors_and_exits_nonzero() {
    let tmp = tempdir().unwrap();
    let missing = tmp.path().join("no-such-world");

    let out = run(&["compress", path_str(&missing), "-q"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("does not exist"), "{}", stderr(&out));
}

#[test]
fn missing_input_archive_exits_with_status_one_and_names_the_path() {
    let tmp = tempdir().unwrap();
    let missing = tmp.path().join("missing.sbk");
    let out_dir = tmp.path().join("out");

    for args in [
        vec!["decompress", path_str(&missing), "-o", path_str(&out_dir)],
        vec![
            "extract",
            path_str(&missing),
            "**",
            "-o",
            path_str(&out_dir),
        ],
        vec!["info", path_str(&missing)],
        vec!["verify", path_str(&missing)],
    ] {
        let out = run(&args);
        assert_eq!(out.status.code(), Some(1), "{args:?}: {}", stderr(&out));
        assert!(
            stderr(&out).contains("missing.sbk"),
            "{args:?} must name the archive: {}",
            stderr(&out)
        );
    }
}

#[test]
fn unknown_subcommand_is_a_usage_error() {
    let out = run(&["frobnicate"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("frobnicate"), "{}", stderr(&out));
}

// ---- --exclude / --include list syntax --------------------------------------

#[test]
fn exclude_accepts_a_list_after_the_world_directory() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    compress_ok(&[
        "compress",
        path_str(&world),
        "-o",
        path_str(&archive),
        "-q",
        "--exclude",
        "*.zip.txt",
        "*.log",
    ]);

    assert_eq!(
        archived_names(&archive),
        ["level.dat.txt", "c.bin", "d.json"]
    );
}

#[test]
fn exclude_accepts_a_list_terminated_by_double_dash() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    compress_ok(&[
        "compress",
        "-o",
        path_str(&archive),
        "-q",
        "--exclude",
        "*.zip.txt",
        "*.log",
        "--",
        path_str(&world),
    ]);

    assert_eq!(
        archived_names(&archive),
        ["level.dat.txt", "c.bin", "d.json"]
    );
}

#[test]
fn repeated_exclude_flags_combine_like_a_list() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    compress_ok(&[
        "compress",
        path_str(&world),
        "-o",
        path_str(&archive),
        "-q",
        "--exclude",
        "*.zip.txt",
        "--exclude",
        "*.log",
    ]);

    assert_eq!(
        archived_names(&archive),
        ["level.dat.txt", "c.bin", "d.json"]
    );
}

#[test]
fn include_accepts_a_list_after_the_world_directory() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    compress_ok(&[
        "compress",
        path_str(&world),
        "-o",
        path_str(&archive),
        "-q",
        "--include",
        "*.log",
        "data/**",
    ]);

    assert_eq!(archived_names(&archive), ["b.log", "d.json"]);
}

#[test]
fn include_accepts_a_list_terminated_by_double_dash() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    compress_ok(&[
        "compress",
        "-o",
        path_str(&archive),
        "-q",
        "--include",
        "*.log",
        "data/**",
        "--",
        path_str(&world),
    ]);

    assert_eq!(archived_names(&archive), ["b.log", "d.json"]);
}

// ---- option validation happens before any I/O -------------------------------

#[test]
fn exclude_together_with_include_is_rejected_before_any_file_is_read() {
    let tmp = tempdir().unwrap();
    let missing_world = tmp.path().join("no-such-world");
    let archive = tmp.path().join("out.sbk");

    let out = run(&[
        "compress",
        path_str(&missing_world),
        "-o",
        path_str(&archive),
        "--exclude",
        "*.log",
        "--include",
        "*.bin",
    ]);

    // The world does not exist, so reaching the conflict message proves the
    // option check runs before the world directory is looked at.
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("mutually exclusive"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(!archive.exists());
}

#[test]
fn exclude_together_with_include_does_not_create_the_archive_for_an_existing_world() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    let out = run(&[
        "compress",
        path_str(&world),
        "-o",
        path_str(&archive),
        "--exclude",
        "*.log",
        "--include",
        "*.bin",
    ]);

    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("mutually exclusive"));
    assert!(!archive.exists(), "no archive may be written");
    let leftovers: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers.len(), 1, "only the world remains: {leftovers:?}");
}

#[test]
fn max_age_of_zero_is_rejected_before_any_file_is_read() {
    let tmp = tempdir().unwrap();
    let missing_world = tmp.path().join("no-such-world");
    let archive = tmp.path().join("out.sbk");

    let out = run(&[
        "compress",
        path_str(&missing_world),
        "-o",
        path_str(&archive),
        "--max-age",
        "0",
    ]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--max-age must be at least 1 millisecond"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(!archive.exists());
}

#[test]
fn max_age_of_one_is_accepted() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    let out = run(&[
        "compress",
        path_str(&world),
        "-o",
        path_str(&archive),
        "-q",
        "--max-age",
        "1",
    ]);

    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(archive.is_file());
}

#[test]
fn negative_since_is_rejected_before_any_file_is_read() {
    let tmp = tempdir().unwrap();
    let missing_world = tmp.path().join("no-such-world");
    let archive = tmp.path().join("out.sbk");

    let out = run(&[
        "compress",
        path_str(&missing_world),
        "-o",
        path_str(&archive),
        "--since=-1",
    ]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--since must be a non-negative millisecond Unix timestamp"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(!archive.exists());
}

#[test]
fn since_of_zero_keeps_every_file() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    compress_ok(&[
        "compress",
        path_str(&world),
        "-o",
        path_str(&archive),
        "-q",
        "--since",
        "0",
    ]);

    assert_eq!(
        archived_names(&archive),
        ["level.dat.txt", "a.zip.txt", "b.log", "c.bin", "d.json"]
    );
}

#[test]
fn since_in_the_far_future_skips_every_file() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    compress_ok(&[
        "compress",
        path_str(&world),
        "-o",
        path_str(&archive),
        "-q",
        "--since",
        "9000000000000",
    ]);

    assert!(archived_names(&archive).is_empty());
}

#[test]
fn unknown_compress_algorithm_names_the_valid_values_and_writes_nothing() {
    let tmp = tempdir().unwrap();
    let world = make_world(tmp.path());
    let archive = tmp.path().join("out.sbk");

    let out = run(&[
        "compress",
        path_str(&world),
        "-o",
        path_str(&archive),
        "--algorithm",
        "bogus",
    ]);

    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("'bogus'"), "stderr: {err}");
    assert!(
        err.contains("lzma2") && err.contains("zstd"),
        "stderr: {err}"
    );
    assert!(!archive.exists());
}

// ---- convert --to handling ---------------------------------------------------

#[test]
fn converting_an_sbk_archive_requires_to() {
    let (tmp, archive) = compressed_world();

    let out = run_in(tmp.path(), &["convert", path_str(&archive)]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--to is required"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn converting_an_sbk_archive_rejects_unknown_target_formats() {
    let (tmp, archive) = compressed_world();

    for target in ["rar", "7z", ""] {
        let out = run_in(tmp.path(), &["convert", path_str(&archive), "--to", target]);

        assert_eq!(out.status.code(), Some(1), "--to '{target}'");
        assert!(
            stderr(&out).contains(&format!("unknown --to format '{target}'")),
            "--to '{target}' stderr: {}",
            stderr(&out)
        );
    }
}

#[test]
fn converting_an_sbk_archive_to_sbk_is_rejected() {
    let (tmp, archive) = compressed_world();

    let out = run_in(tmp.path(), &["convert", path_str(&archive), "--to", "sbk"]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("unknown --to format 'sbk'"),
        "stderr: {}",
        stderr(&out)
    );
}

#[test]
fn convert_to_names_a_default_output_file_per_format_in_the_current_directory() {
    let (tmp, archive) = compressed_world();
    let cwd = tempdir().unwrap();

    for (target, expected) in [
        ("zip", "world.zip"),
        ("tar.gz", "world.tar.gz"),
        ("tar.xz", "world.tar.xz"),
    ] {
        let out = run_in(
            cwd.path(),
            &["convert", path_str(&archive), "--to", target, "-l", "1"],
        );

        assert_eq!(
            out.status.code(),
            Some(0),
            "--to {target}: {}",
            stderr(&out)
        );
        assert!(
            cwd.path().join(expected).is_file(),
            "--to {target} must write {expected} in the current directory"
        );
        assert!(
            !tmp.path().join(expected).exists(),
            "the default output must not land next to the input"
        );
    }
}

#[test]
fn convert_to_accepts_the_format_name_in_any_letter_case() {
    let (tmp, archive) = compressed_world();
    let output = tmp.path().join("upper.zip");

    let out = run_in(
        tmp.path(),
        &[
            "convert",
            path_str(&archive),
            "--to",
            "ZIP",
            "-o",
            path_str(&output),
            "-l",
            "1",
        ],
    );

    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr(&out));
    assert!(output.is_file());
}

#[test]
fn converting_a_standard_archive_back_defaults_to_an_sbk_named_after_it() {
    let (tmp, archive) = compressed_world();
    let cwd = tempdir().unwrap();
    for (target, name) in [
        ("zip", "world.zip"),
        ("tar.gz", "world.tar.gz"),
        ("tar.xz", "world.tar.xz"),
    ] {
        let source = tmp.path().join(name);
        let made = run_in(
            tmp.path(),
            &[
                "convert",
                path_str(&archive),
                "--to",
                target,
                "-o",
                path_str(&source),
                "-l",
                "1",
            ],
        );
        assert_eq!(made.status.code(), Some(0), "stderr: {}", stderr(&made));

        let out = run_in(cwd.path(), &["convert", path_str(&source), "-l", "1"]);

        assert_eq!(out.status.code(), Some(0), "{name}: {}", stderr(&out));
        let produced = cwd.path().join("world.sbk");
        assert!(
            produced.is_file(),
            "{name} must convert to world.sbk, not to a name keeping the tar extension"
        );
        let verified = run(&["verify", path_str(&produced)]);
        assert_eq!(verified.status.code(), Some(0), "{}", stderr(&verified));
        fs::remove_file(&produced).unwrap();
    }
}

#[test]
fn converting_a_standard_archive_accepts_to_sbk_in_any_letter_case() {
    let (tmp, archive) = compressed_world();
    let source = tmp.path().join("world.zip");
    let made = run(&[
        "convert",
        path_str(&archive),
        "--to",
        "zip",
        "-o",
        path_str(&source),
        "-l",
        "1",
    ]);
    assert_eq!(made.status.code(), Some(0), "stderr: {}", stderr(&made));

    for target in ["sbk", "SBK"] {
        let output = tmp.path().join(format!("from-{target}.sbk"));
        let out = run(&[
            "convert",
            path_str(&source),
            "--to",
            target,
            "-o",
            path_str(&output),
            "-l",
            "1",
        ]);

        assert_eq!(
            out.status.code(),
            Some(0),
            "--to {target}: {}",
            stderr(&out)
        );
        assert!(output.is_file());
    }
}

#[test]
fn converting_a_standard_archive_to_another_standard_format_is_rejected() {
    let (tmp, archive) = compressed_world();
    let source = tmp.path().join("world.zip");
    let made = run(&[
        "convert",
        path_str(&archive),
        "--to",
        "zip",
        "-o",
        path_str(&source),
        "-l",
        "1",
    ]);
    assert_eq!(made.status.code(), Some(0), "stderr: {}", stderr(&made));
    let output = tmp.path().join("out.tar.gz");

    let out = run(&[
        "convert",
        path_str(&source),
        "--to",
        "tar.gz",
        "-o",
        path_str(&output),
    ]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("only --to sbk is valid"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(!output.exists());
}

#[test]
fn converting_a_standard_archive_rejects_an_unknown_algorithm() {
    let (tmp, archive) = compressed_world();
    let source = tmp.path().join("world.zip");
    let made = run(&[
        "convert",
        path_str(&archive),
        "--to",
        "zip",
        "-o",
        path_str(&source),
        "-l",
        "1",
    ]);
    assert_eq!(made.status.code(), Some(0), "stderr: {}", stderr(&made));
    let output = tmp.path().join("out.sbk");

    let out = run(&[
        "convert",
        path_str(&source),
        "-o",
        path_str(&output),
        "--algorithm",
        "bogus",
    ]);

    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("unknown algorithm 'bogus'"),
        "stderr: {}",
        stderr(&out)
    );
    assert!(!output.exists());
}

#[test]
fn converting_a_file_with_an_unrecognized_extension_lists_the_supported_formats() {
    let tmp = tempdir().unwrap();
    let input = tmp.path().join("world.rar");
    fs::write(&input, b"not an archive").unwrap();

    let out = run_in(tmp.path(), &["convert", path_str(&input), "--to", "zip"]);

    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("cannot detect format"), "stderr: {err}");
    assert!(
        err.contains(".tar.gz") && err.contains(".zip"),
        "stderr: {err}"
    );
}
