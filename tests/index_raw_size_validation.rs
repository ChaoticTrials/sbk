//! The header's `index_raw_size` is the exact length of the decompressed
//! index. Readers bound decompression by it, reject implausible values before
//! reading, and treat any length mismatch as a corrupt archive.

use std::fs;
use std::io::{Cursor, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::{Algorithm, read_header, write_header};
use tempfile::{TempDir, tempdir};

fn opts(output: &Path, algorithm: Algorithm) -> CompressOptions {
    CompressOptions {
        output: output.to_path_buf(),
        threads: 2,
        level: 1,
        algorithm,
        max_age: None,
        since: None,
        patterns: FilterMode::None,
        include_session_lock: false,
        quiet: true,
    }
}

fn archive(algorithm: Algorithm) -> (TempDir, PathBuf) {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    fs::write(world.join("notes.txt"), b"plain text that stays raw").unwrap();
    fs::write(world.join("config.json"), br#"{ "key": "value" }"#).unwrap();
    let archive = tmp.path().join("world.sbk");
    sbk::compress::compress(&world, &opts(&archive, algorithm)).unwrap();
    (tmp, archive)
}

/// Overwrite the header's `index_raw_size`, keeping the header checksum valid.
fn set_index_raw_size(archive: &Path, f: impl FnOnce(u64) -> u64) {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(archive)
        .unwrap();
    let mut header = read_header(&mut file).unwrap();
    header.index_raw_size = f(header.index_raw_size);
    file.seek(SeekFrom::Start(0)).unwrap();
    write_header(&mut file, &header).unwrap();
}

fn read_with_raw_size(
    algorithm: Algorithm,
    entry_count: u64,
    declared_raw_size: impl FnOnce(u64) -> u64,
) -> anyhow::Result<Vec<sbk::format::index::IndexEntry>> {
    let codec = sbk::codec::from_algorithm(algorithm);
    let mut raw = Vec::new();
    raw.extend_from_slice(&entry_count.to_le_bytes());
    let compressed = codec.compress(&raw, 1).unwrap();
    let checksum = sbk::checksum::hash(&compressed);
    let size = compressed.len() as u64;
    sbk::format::index::read_index(
        &mut Cursor::new(compressed),
        2,
        &*codec,
        size,
        declared_raw_size(raw.len() as u64),
        checksum,
    )
}

const ALGORITHMS: [Algorithm; 2] = [Algorithm::Lzma2, Algorithm::Zstd];

#[test]
fn index_with_matching_raw_size_is_read() {
    for algorithm in ALGORITHMS {
        let entries = read_with_raw_size(algorithm, 0, |actual| actual).unwrap();
        assert!(entries.is_empty());
    }
}

#[test]
fn index_decompressing_to_more_than_declared_raw_size_is_rejected() {
    for algorithm in ALGORITHMS {
        let err = read_with_raw_size(algorithm, 0, |actual| actual - 1).unwrap_err();
        assert!(
            err.to_string().contains("more than declared"),
            "{algorithm:?}: unexpected error: {err}"
        );
    }
}

#[test]
fn index_decompressing_to_less_than_declared_raw_size_is_rejected() {
    for algorithm in ALGORITHMS {
        let err = read_with_raw_size(algorithm, 0, |actual| actual + 1).unwrap_err();
        assert!(
            err.to_string().contains("fewer than declared"),
            "{algorithm:?}: unexpected error: {err}"
        );
    }
}

#[test]
fn index_raw_size_above_the_sanity_limit_is_rejected_before_reading() {
    let codec = sbk::codec::from_algorithm(Algorithm::Zstd);
    // The reader holds no bytes: a size check that ran after reading would
    // fail with an unexpected-EOF error instead.
    let err = sbk::format::index::read_index(
        &mut Cursor::new(Vec::<u8>::new()),
        2,
        &*codec,
        16,
        2 * 1024 * 1024 * 1024,
        0,
    )
    .unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("index raw size") && msg.contains("sanity limit"),
        "unexpected error: {msg}"
    );
}

#[test]
fn archive_with_understated_index_raw_size_is_rejected_by_every_reader() {
    for algorithm in ALGORITHMS {
        let (tmp, archive) = archive(algorithm);
        set_index_raw_size(&archive, |raw| raw - 1);

        assert!(sbk::info::info(&archive, false).is_err());
        assert!(sbk::verify::verify(&archive, 2).is_err());
        let out = tmp.path().join("out");
        assert!(sbk::decompress::decompress(&archive, &out, 2).is_err());
        let converted = tmp.path().join("world.zip");
        assert!(
            sbk::convert::convert_from_sbk(
                &archive,
                &converted,
                sbk::convert::ConvertFormat::Zip,
                2,
                1
            )
            .is_err()
        );
    }
}

#[test]
fn archive_with_overstated_index_raw_size_is_rejected_by_every_reader() {
    for algorithm in ALGORITHMS {
        let (tmp, archive) = archive(algorithm);
        set_index_raw_size(&archive, |raw| raw + 1);

        assert!(sbk::info::info(&archive, false).is_err());
        assert!(sbk::verify::verify(&archive, 2).is_err());
        let out = tmp.path().join("out");
        assert!(sbk::decompress::decompress(&archive, &out, 2).is_err());
        let converted = tmp.path().join("world.zip");
        assert!(
            sbk::convert::convert_from_sbk(
                &archive,
                &converted,
                sbk::convert::ConvertFormat::Zip,
                2,
                1
            )
            .is_err()
        );
    }
}

#[test]
fn archive_with_index_raw_size_above_the_limit_is_rejected() {
    let (_tmp, archive) = archive(Algorithm::Zstd);
    set_index_raw_size(&archive, |_| 8 * 1024 * 1024 * 1024);
    let err = sbk::info::info(&archive, false).unwrap_err();
    assert!(
        format!("{err:#}").contains("sanity limit"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn archive_with_exact_index_raw_size_round_trips() {
    for algorithm in ALGORITHMS {
        let (tmp, archive) = archive(algorithm);
        let out = tmp.path().join("out");
        sbk::decompress::decompress(&archive, &out, 2).unwrap();
        assert_eq!(
            fs::read(out.join("notes.txt")).unwrap(),
            b"plain text that stays raw"
        );
        assert!(sbk::verify::verify(&archive, 2).unwrap());
    }
}
