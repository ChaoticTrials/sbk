//! The index stores each path length as a `u16`. A path that does not fit must
//! make the writer fail instead of storing a wrapped length that a reader would
//! parse into unrelated entries.

use std::io::Cursor;

use sbk::format::header::Algorithm;
use sbk::format::index::{IndexEntry, MAX_PATH_BYTES, read_index, write_index};

const ALGORITHMS: [Algorithm; 2] = [Algorithm::Lzma2, Algorithm::Zstd];

fn entry(path: String) -> IndexEntry {
    IndexEntry {
        path,
        mtime_ms: 0,
        group_id: 3,
        stream_offset: 0,
        stream_raw_size: 0,
        original_size: 0,
        file_checksum: 0,
        stream_checksum: Some(0),
    }
}

fn write(algorithm: Algorithm, version: u8, entries: &[IndexEntry]) -> anyhow::Result<Vec<u8>> {
    let codec = sbk::codec::from_algorithm(algorithm);
    let mut out = Vec::new();
    write_index(entries, version, &*codec, 1, &mut out)?;
    Ok(out)
}

#[test]
fn max_path_bytes_is_the_largest_value_a_u16_length_can_hold() {
    assert_eq!(MAX_PATH_BYTES, 65_535);
}

#[test]
fn write_index_rejects_a_path_longer_than_the_length_field_can_hold() {
    for algorithm in ALGORITHMS {
        for version in [1, 2] {
            let long = "a".repeat(MAX_PATH_BYTES + 1);
            let err = write(algorithm, version, &[entry(long), entry("b".into())]).unwrap_err();
            let message = format!("{err:#}");
            assert!(
                message.contains("65535") && message.contains("65536"),
                "{algorithm:?} v{version}: error must state the limit and the path length: {message}"
            );
        }
    }
}

#[test]
fn write_index_rejects_the_wrapping_length_from_the_original_report() {
    let err = write(
        Algorithm::Zstd,
        2,
        &[entry("a".repeat(66_001)), entry("b".into())],
    )
    .unwrap_err();
    assert!(format!("{err:#}").contains("66001"), "{err:#}");
}

#[test]
fn path_of_exactly_the_maximum_length_round_trips() {
    for algorithm in ALGORITHMS {
        let path = "a".repeat(MAX_PATH_BYTES);
        let entries = [entry(path.clone()), entry("b".into())];
        let codec = sbk::codec::from_algorithm(algorithm);
        let mut compressed = Vec::new();
        let (compressed_size, raw_size, checksum) =
            write_index(&entries, 2, &*codec, 1, &mut compressed).unwrap();
        let read = read_index(
            &mut Cursor::new(compressed),
            2,
            &*codec,
            compressed_size,
            raw_size,
            checksum,
        )
        .unwrap();
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].path, path);
        assert_eq!(read[1].path, "b");
    }
}

#[test]
fn path_length_is_counted_in_bytes_not_characters() {
    // 21,846 three-byte characters are 65,538 bytes but only 21,846 chars.
    let path = "\u{20ac}".repeat(21_846);
    assert!(path.chars().count() <= MAX_PATH_BYTES);
    assert!(write(Algorithm::Zstd, 2, &[entry(path)]).is_err());
}
