//! `benchmark.sh` must not report a tool whose decompression failed as a
//! successful run with a zero decompression time.
//!
//! The script is copied next to stub `cargo` and `sbk` executables and a tiny
//! generated world archive, so no real build or benchmark world is involved.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::{TempDir, tempdir};

const SCRIPT: &str = include_str!("../benchmark.sh");

struct Harness {
    root: TempDir,
}

impl Harness {
    /// Lays out a script directory with a stub release binary, a stub `cargo`
    /// that builds nothing, and a one-world `benchmark-worlds.zip`.
    /// Returns `None` when the archivers the script itself requires are missing.
    fn new() -> Option<Self> {
        for tool in ["bash", "zip", "unzip"] {
            if Command::new(tool).arg("-h").output().is_err() {
                eprintln!("skipping: `{tool}` is not installed");
                return None;
            }
        }

        let root = tempdir().unwrap();
        let dir = root.path();
        write_executable(&dir.join("benchmark.sh"), SCRIPT);
        fs::write(dir.join("Cargo.toml"), "").unwrap();

        // Stub sbk: compress writes the output file, decompress exits with
        // the status requested through SBK_STUB_DECOMPRESS_EXIT.
        fs::create_dir_all(dir.join("target/release")).unwrap();
        write_executable(
            &dir.join("target/release/sbk"),
            r#"#!/usr/bin/env bash
case "$1" in
    --version) echo "sbk 0.0.0" ;;
    compress)
        while [ $# -gt 0 ]; do
            [ "$1" = "-o" ] && out="$2"
            shift
        done
        echo archive > "$out"
        ;;
    decompress) exit "${SBK_STUB_DECOMPRESS_EXIT:-0}" ;;
esac
"#,
        );

        fs::create_dir_all(dir.join("bin")).unwrap();
        write_executable(&dir.join("bin/cargo"), "#!/usr/bin/env bash\nexit 0\n");

        let world = dir.join("stage/1.0/world");
        fs::create_dir_all(world.join("region")).unwrap();
        fs::write(world.join("level.dat"), b"level").unwrap();
        fs::write(world.join("region/r.0.0.mca"), b"region").unwrap();
        fs::create_dir_all(dir.join("test-worlds")).unwrap();
        let zip = Command::new("zip")
            .current_dir(dir.join("stage"))
            .args(["-rq", "../test-worlds/benchmark-worlds.zip", "1.0"])
            .status()
            .unwrap();
        assert!(zip.success());

        Some(Self { root })
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    /// Makes `unzip` fail when the benchmark extracts the zip row's archive
    /// (into a `.../zip/` directory) while still unpacking the world archive.
    fn make_zip_extraction_fail(&self) {
        let real = Command::new("bash")
            .args(["-c", "command -v unzip"])
            .output()
            .unwrap();
        let real = String::from_utf8(real.stdout).unwrap();
        write_executable(
            &self.path("bin/unzip"),
            &format!(
                "#!/usr/bin/env bash\ncase \"$*\" in *\"/zip/\"*) exit 1 ;; esac\nexec {} \"$@\"\n",
                real.trim()
            ),
        );
    }

    fn run(&self, sbk_decompress_exit: u32) -> Output {
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new("bash")
            .arg(self.path("benchmark.sh"))
            .env("PATH", path)
            .env("LC_ALL", "C")
            .env("SBK_STUB_DECOMPRESS_EXIT", sbk_decompress_exit.to_string())
            .output()
            .unwrap()
    }

    fn report(&self) -> String {
        fs::read_to_string(self.path("BENCHMARK.md")).unwrap()
    }
}

fn write_executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The table row whose first cell is `method`.
fn row<'a>(report: &'a str, method: &str) -> &'a str {
    report
        .lines()
        .find(|line| {
            line.starts_with(&format!("| **{method}**"))
                || line.starts_with(&format!("| {method} "))
        })
        .unwrap_or_else(|| panic!("no row for {method} in:\n{report}"))
}

fn decompress_cell(row: &str) -> &str {
    row.trim_end_matches('|').rsplit('|').next().unwrap().trim()
}

#[test]
fn benchmark_succeeds_when_every_decompression_succeeds() {
    let Some(h) = Harness::new() else { return };

    let out = h.run(0);

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = h.report();
    assert!(
        !report.contains("FAILED"),
        "unexpected failure in:\n{report}"
    );
}

#[test]
fn sbk_decompression_failure_is_reported_instead_of_a_zero_second_time() {
    let Some(h) = Harness::new() else { return };

    let out = h.run(1);

    let report = h.report();
    for method in [
        "sbk lzma2 -l 1",
        "sbk lzma2 -l 9",
        "sbk zstd -l 1",
        "sbk zstd -l 9",
    ] {
        let row = row(&report, method);
        assert_eq!(decompress_cell(row), "FAILED", "row: {row}");
    }
    assert!(
        !out.status.success(),
        "the run must exit non-zero when a decompression failed"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("decompression"), "stderr: {stderr}");
}

#[test]
fn archiver_decompression_failure_marks_only_that_row() {
    let Some(h) = Harness::new() else { return };
    h.make_zip_extraction_fail();

    let out = h.run(0);

    let report = h.report();
    assert_eq!(decompress_cell(row(&report, "zip")), "FAILED");
    assert_ne!(
        decompress_cell(row(&report, "sbk lzma2 -l 1")),
        "FAILED",
        "unrelated rows must keep their measured time"
    );
    assert!(!out.status.success());
}
