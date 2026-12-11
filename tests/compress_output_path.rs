//! The compress output path is validated before any file is read, and the
//! default archive name is derived from the real name of the world directory
//! even when it is given as `.` or `..`.

use std::cell::Cell;
use std::fs;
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

fn run_cli(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .current_dir(cwd)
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

#[test]
fn output_that_is_an_existing_directory_is_rejected_before_any_file_is_read() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    make_world(&world);
    let out_dir = root.path().join("out");
    fs::create_dir(&out_dir).unwrap();

    let processed = Cell::new(0usize);
    let result = sbk::compress::compress_with_progress(&world, &opts(&out_dir), |_, _, _| {
        processed.set(processed.get() + 1);
    });

    let err = result.expect_err("an existing directory cannot be the archive path");
    let message = format!("{err:#}");
    assert!(
        message.contains("directory") && message.contains(&out_dir.display().to_string()),
        "error must name the directory and say why it was rejected: {message}"
    );
    assert_eq!(
        processed.get(),
        0,
        "no file may be processed once the output is known to be unusable"
    );
    assert!(
        entry_names(&out_dir).is_empty(),
        "nothing may be written into the directory"
    );
    assert_eq!(
        entry_names(root.path()),
        ["out", "world"],
        "no partial file may be left next to the directory"
    );
}

#[test]
fn cli_rejects_an_existing_directory_as_output_with_a_clear_error() {
    let root = tempdir().unwrap();
    make_world(&root.path().join("world"));
    fs::create_dir(root.path().join("out")).unwrap();

    let output = run_cli(root.path(), &["compress", "world", "-o", "out"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("out") && stderr.contains("directory"),
        "stderr must explain that the output is a directory: {stderr}"
    );
    assert!(entry_names(&root.path().join("out")).is_empty());
}

#[cfg(unix)]
#[test]
fn output_that_is_a_symlink_to_a_directory_is_rejected() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    make_world(&world);
    let target = root.path().join("target_dir");
    fs::create_dir(&target).unwrap();
    let link = root.path().join("link.sbk");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let err = sbk::compress::compress(&world, &opts(&link))
        .expect_err("a symlink to a directory cannot be the archive path");

    assert!(format!("{err:#}").contains("directory"));
    assert!(entry_names(&target).is_empty());
}

#[test]
fn default_output_for_dot_uses_the_name_of_the_current_directory() {
    let root = tempdir().unwrap();
    let world = root.path().join("my_world");
    make_world(&world);

    let output = run_cli(&world, &["compress", ".", "-q"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(world.join("my_world.sbk").is_file());
    assert!(
        !world.join(".sbk").exists(),
        "the hidden file name '.sbk' must not be used"
    );
}

#[test]
fn default_output_for_dot_dot_uses_the_name_of_the_parent_directory() {
    let root = tempdir().unwrap();
    let world = root.path().join("my_world");
    make_world(&world);
    let nested = world.join("region_backup");
    fs::create_dir(&nested).unwrap();

    let output = run_cli(&nested, &["compress", "..", "-q"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(nested.join("my_world.sbk").is_file());
    assert!(!nested.join(".sbk").exists());
    assert!(!nested.join("...sbk").exists());
}

#[test]
fn default_output_for_a_plain_directory_name_is_unchanged() {
    let root = tempdir().unwrap();
    make_world(&root.path().join("plain"));

    let output = run_cli(root.path(), &["compress", "plain", "-q"]);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(root.path().join("plain.sbk").is_file());
}
