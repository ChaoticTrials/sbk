//! `--max-age` values beyond the range of a signed millisecond timestamp mean
//! "no age limit". They must neither wrap into a cutoff in the future (which
//! would silently drop every file) nor overflow while the cutoff is computed.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use tempfile::tempdir;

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

#[test]
fn max_age_beyond_signed_range_keeps_every_file() {
    for age in [
        "9223372036854775807",
        "9223372036854775808",
        "18446744073709551615",
    ] {
        let tmp = tempdir().unwrap();
        let world = tmp.path().join("world");
        let archive = tmp.path().join("world.sbk");
        make_world(&world);

        let out = run_cli(&[
            "compress",
            world.to_str().unwrap(),
            "-o",
            archive.to_str().unwrap(),
            "--max-age",
            age,
        ]);
        assert!(
            out.status.success(),
            "--max-age {age} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let listing = run_cli(&["info", archive.to_str().unwrap(), "--list"]);
        let stdout = String::from_utf8_lossy(&listing.stdout);
        assert!(
            stdout.contains("level.dat") && stdout.contains("notes.txt"),
            "--max-age {age} must archive every file, listing was: {stdout}"
        );
    }
}
