//! Archives store files only. Directories exist in a restored world solely as
//! parents of restored files, so a directory with no stored file below it is
//! not recreated. SPEC.md and README.md document this limitation.

use std::fs;
use std::path::{Path, PathBuf};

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

/// Sorted paths (relative, `/`-separated) of every file and directory below `root`.
fn tree(root: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path: PathBuf = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap();
            let rel = rel.to_string_lossy().replace('\\', "/");
            if path.is_dir() {
                out.push(format!("{rel}/"));
                walk(root, &path, out);
            } else {
                out.push(rel);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

#[test]
fn empty_directories_are_not_restored_and_directories_holding_files_are() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    fs::create_dir_all(world.join("empty")).unwrap();
    fs::create_dir_all(world.join("nested/also_empty")).unwrap();
    fs::create_dir_all(world.join("region")).unwrap();
    fs::write(world.join("level.dat"), b"level").unwrap();
    fs::write(world.join("nested/notes.txt"), b"notes").unwrap();
    let archive = root.path().join("world.sbk");

    sbk::compress::compress(&world, &opts(&archive)).unwrap();

    let out = tempdir().unwrap();
    sbk::decompress::decompress(&archive, out.path(), 2).unwrap();
    assert_eq!(
        tree(out.path()),
        ["level.dat", "nested/", "nested/notes.txt"],
        "files and their parent directories come back; empty directories do not"
    );
}

#[test]
fn a_world_made_only_of_empty_directories_still_compresses_and_restores_nothing() {
    let root = tempdir().unwrap();
    let world = root.path().join("world");
    fs::create_dir_all(world.join("a/b")).unwrap();
    let archive = root.path().join("world.sbk");

    sbk::compress::compress(&world, &opts(&archive)).unwrap();

    let out = tempdir().unwrap();
    sbk::decompress::decompress(&archive, out.path(), 2).unwrap();
    assert!(tree(out.path()).is_empty());
}
