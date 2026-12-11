//! `--threads` is validated by the argument parser before any file is read or
//! written, for every subcommand that accepts it.

use std::fs;
use std::process::{Command, Output};

use tempfile::tempdir;

const MAX_THREADS: u32 = 256;

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .args(args)
        .output()
        .unwrap()
}

/// Every subcommand that takes `--threads`, with arguments that would fail
/// later (missing input) if the thread count were not rejected first.
fn subcommands_with_threads() -> Vec<Vec<&'static str>> {
    vec![
        vec!["compress", "no-such-world"],
        vec!["decompress", "no-such.sbk"],
        vec!["extract", "no-such.sbk", "**"],
        vec!["verify", "no-such.sbk"],
        vec!["convert", "no-such.sbk", "--to", "zip"],
    ]
}

fn assert_rejected_by_parser(out: &Output, value: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected a usage error, got stderr: {stderr}"
    );
    assert!(
        stderr.contains(&format!("invalid value '{value}' for '--threads")),
        "stderr should name the rejected --threads value: {stderr}"
    );
}

#[test]
fn zero_threads_is_rejected_by_every_subcommand() {
    for base in subcommands_with_threads() {
        for flag in ["-t", "--threads"] {
            let mut args = base.clone();
            args.extend([flag, "0"]);
            let out = run(&args);
            assert_rejected_by_parser(&out, "0");
        }
    }
}

#[test]
fn thread_count_above_the_cap_is_rejected_by_every_subcommand() {
    let too_many = (MAX_THREADS + 1).to_string();
    for base in subcommands_with_threads() {
        let mut args = base.clone();
        args.extend(["-t", &too_many]);
        let out = run(&args);
        assert_rejected_by_parser(&out, &too_many);
    }
}

#[test]
fn rejected_thread_count_names_the_valid_range() {
    let out = run(&["verify", "no-such.sbk", "-t", "0"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("1..={MAX_THREADS}")),
        "stderr should state the accepted range: {stderr}"
    );
}

#[test]
fn rejected_thread_count_does_not_create_the_output_archive() {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    fs::write(world.join("notes.txt"), b"data").unwrap();
    let archive = tmp.path().join("world.sbk");

    let out = run(&[
        "compress",
        world.to_str().unwrap(),
        "-o",
        archive.to_str().unwrap(),
        "-t",
        "0",
    ]);

    assert_rejected_by_parser(&out, "0");
    assert!(!archive.exists());
}

#[test]
fn the_smallest_and_largest_accepted_thread_counts_round_trip() {
    for threads in ["1", &MAX_THREADS.to_string()] {
        let tmp = tempdir().unwrap();
        let world = tmp.path().join("world");
        fs::create_dir_all(&world).unwrap();
        fs::write(world.join("notes.txt"), b"plain text").unwrap();
        let archive = tmp.path().join("world.sbk");
        let restored = tmp.path().join("restored");

        let out = run(&[
            "compress",
            world.to_str().unwrap(),
            "-o",
            archive.to_str().unwrap(),
            "-t",
            threads,
            "-q",
        ]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let out = run(&[
            "decompress",
            archive.to_str().unwrap(),
            "-o",
            restored.to_str().unwrap(),
            "-t",
            threads,
            "-q",
        ]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(fs::read(restored.join("notes.txt")).unwrap(), b"plain text");
    }
}
