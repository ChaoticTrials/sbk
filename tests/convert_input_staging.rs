//! `sbk convert` to SBK unpacks its input into a staging directory before
//! compressing it. The staging directory lives next to the output, not in the
//! system temporary directory, so a conversion needs free space only on the
//! drive that receives the archive. The staging data is removed on success and
//! on failure.
//!
//! Each test runs the CLI with `TMPDIR` pointing at a directory that does not
//! exist: a conversion that staged its data in the system temporary directory
//! would fail.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use flate2::Compression;
use flate2::write::GzEncoder;
use tempfile::TempDir;

const FILES: [(&str, &[u8]); 2] = [
    ("level.txt", b"top level file"),
    ("region/notes.txt", b"nested file"),
];

fn write_tar_gz(path: &Path) {
    let mut builder = tar::Builder::new(GzEncoder::new(
        File::create(path).unwrap(),
        Compression::default(),
    ));
    for (name, data) in FILES {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(1_600_000_000);
        header.set_cksum();
        builder.append_data(&mut header, name, data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap();
}

fn write_tar_xz(path: &Path) {
    let mut builder = tar::Builder::new(xz2::write::XzEncoder::new(File::create(path).unwrap(), 1));
    for (name, data) in FILES {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(1_600_000_000);
        header.set_cksum();
        builder.append_data(&mut header, name, data).unwrap();
    }
    builder.into_inner().unwrap().finish().unwrap();
}

fn write_zip(path: &Path) {
    let mut writer = zip::ZipWriter::new(File::create(path).unwrap());
    for (name, data) in FILES {
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap();
}

/// A tar.gz whose second entry has a `..` component, which cannot be unpacked.
fn write_tar_gz_with_unsafe_entry(path: &Path) {
    let mut builder = tar::Builder::new(Vec::new());
    for (name, data) in [("kept.txt", &b"kept"[..]), ("a/../b.txt", &b"unsafe"[..])] {
        let mut header = tar::Header::new_gnu();
        header.as_gnu_mut().unwrap().name[..name.len()].copy_from_slice(name.as_bytes());
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(1_600_000_000);
        header.set_cksum();
        builder.append(&header, data).unwrap();
    }
    let mut encoder = GzEncoder::new(File::create(path).unwrap(), Compression::default());
    encoder.write_all(&builder.into_inner().unwrap()).unwrap();
    encoder.finish().unwrap();
}

/// Run `sbk convert <input> -o <output>` in `cwd` with a system temporary
/// directory that does not exist.
fn convert(cwd: &Path, input: &Path, output: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_sbk"))
        .current_dir(cwd)
        .env("TMPDIR", cwd.join("no-such-system-temp-dir"))
        .arg("convert")
        .arg(input)
        .arg("-o")
        .arg(output)
        .output()
        .unwrap()
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn restored_files(archive: &Path, scratch: &Path) -> BTreeMap<String, Vec<u8>> {
    let restored = scratch.join("restored");
    sbk::decompress::decompress(archive, &restored, 1).unwrap();
    let mut files = BTreeMap::new();
    collect_files(&restored, &restored, &mut files);
    files
}

fn collect_files(root: &Path, dir: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_files(root, &path, files);
        } else {
            let rel = path.strip_prefix(root).unwrap();
            files.insert(
                rel.to_string_lossy().replace('\\', "/"),
                fs::read(&path).unwrap(),
            );
        }
    }
}

fn expected_files() -> BTreeMap<String, Vec<u8>> {
    FILES
        .iter()
        .map(|(name, data)| (name.to_string(), data.to_vec()))
        .collect()
}

fn assert_stages_next_to_output(input_name: &str, write_input: fn(&Path)) {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path().join("work");
    fs::create_dir(&work).unwrap();
    let input = work.join(input_name);
    write_input(&input);
    let output = work.join("out.sbk");

    let result = convert(tmp.path(), &input, &output);

    assert!(
        result.status.success(),
        "conversion must not need the system temporary directory: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(restored_files(&output, tmp.path()), expected_files());
    assert_eq!(
        names_in(&work),
        vec![input_name.to_string(), "out.sbk".to_string()],
        "no staging data may remain next to the output"
    );
}

#[test]
fn convert_from_tar_gz_stages_the_input_next_to_the_output() {
    assert_stages_next_to_output("in.tar.gz", write_tar_gz);
}

#[test]
fn convert_from_tar_xz_stages_the_input_next_to_the_output() {
    assert_stages_next_to_output("in.tar.xz", write_tar_xz);
}

#[test]
fn convert_from_zip_stages_the_input_next_to_the_output() {
    assert_stages_next_to_output("in.zip", write_zip);
}

#[test]
fn convert_with_an_output_path_without_a_directory_stages_in_the_current_directory() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path().join("work");
    fs::create_dir(&work).unwrap();
    write_tar_gz(&work.join("in.tar.gz"));

    let result = convert(&work, Path::new("in.tar.gz"), Path::new("out.sbk"));

    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        restored_files(&work.join("out.sbk"), tmp.path()),
        expected_files()
    );
    assert_eq!(
        names_in(&work),
        vec!["in.tar.gz".to_string(), "out.sbk".to_string()]
    );
}

#[cfg(unix)]
#[test]
fn convert_with_a_symlinked_output_stages_next_to_the_file_the_link_points_to() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path().join("work");
    let target_dir = tmp.path().join("target");
    fs::create_dir(&work).unwrap();
    fs::create_dir(&target_dir).unwrap();
    let input = work.join("in.tar.gz");
    write_tar_gz(&input);
    let link = work.join("out.sbk");
    let target = target_dir.join("real.sbk");
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let result = convert(tmp.path(), &input, &link);

    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(restored_files(&target, tmp.path()), expected_files());
    assert_eq!(names_in(&target_dir), vec!["real.sbk".to_string()]);
    assert_eq!(
        names_in(&work),
        vec!["in.tar.gz".to_string(), "out.sbk".to_string()]
    );
}

#[test]
fn a_failed_conversion_leaves_no_staging_data_next_to_the_output() {
    let tmp = TempDir::new().unwrap();
    let work = tmp.path().join("work");
    fs::create_dir(&work).unwrap();
    let input = work.join("in.tar.gz");
    write_tar_gz_with_unsafe_entry(&input);
    let output = work.join("out.sbk");

    let result = convert(tmp.path(), &input, &output);

    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("a/../b.txt"),
        "the failure must come from the unsafe entry, got: {stderr}"
    );
    assert_eq!(names_in(&work), vec!["in.tar.gz".to_string()]);
}

#[test]
fn convert_to_an_output_in_a_missing_directory_names_that_directory() {
    let tmp = TempDir::new().unwrap();
    let input = tmp.path().join("in.tar.gz");
    write_tar_gz(&input);
    let missing: PathBuf = tmp.path().join("missing-dir");
    let output = missing.join("out.sbk");

    let result = convert(tmp.path(), &input, &output);

    assert_eq!(result.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains(missing.to_str().unwrap()),
        "the error must name the output directory, got: {stderr}"
    );
    assert!(!missing.exists());
}
