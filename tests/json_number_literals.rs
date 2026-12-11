//! A JSON file is only minified when every numeric literal survives with its
//! exact original text; otherwise it is stored verbatim (RAW group), so the
//! restored file always keeps the number forms that readers may interpret
//! differently (for example the sign of `-0` or the exponent spelling).

use std::fs;
use std::io::{Seek, SeekFrom};
use std::path::Path;

use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use sbk::format::index::IndexEntry;
use tempfile::tempdir;

const GROUP_JSON: u8 = 2;
const GROUP_RAW: u8 = 3;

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

fn read_archive_index(archive: &Path) -> Vec<IndexEntry> {
    let mut f = fs::File::open(archive).unwrap();
    let header = sbk::format::header::read_header(&mut f).unwrap();
    let codec = sbk::codec::from_algorithm(header.algorithm);
    f.seek(SeekFrom::Start(header.index_offset)).unwrap();
    sbk::format::index::read_index(
        &mut f,
        header.format_version,
        &*codec,
        header.index_compressed_size,
        header.index_raw_size,
        header.index_checksum,
    )
    .unwrap()
}

/// Archive a world holding only `data.json`, restore it, and return the
/// restored bytes with the group the file was stored in.
fn round_trip_json(original: &[u8]) -> (Vec<u8>, u8) {
    let world = tempdir().unwrap();
    fs::write(world.path().join("data.json"), original).unwrap();

    let out_dir = tempdir().unwrap();
    let archive = out_dir.path().join("test.sbk");
    sbk::compress::compress(world.path(), &opts(&archive)).unwrap();

    let group_id = read_archive_index(&archive)
        .iter()
        .find(|e| e.path == "data.json")
        .expect("data.json missing from archive index")
        .group_id;

    let restore = tempdir().unwrap();
    sbk::decompress::decompress(&archive, restore.path(), 2).unwrap();
    (
        fs::read(restore.path().join("data.json")).unwrap(),
        group_id,
    )
}

#[test]
fn negative_zero_is_restored_with_its_sign() {
    let original = b"[ -0, 1 ]".to_vec();
    let (restored, group_id) = round_trip_json(&original);
    assert_eq!(restored, original);
    assert_eq!(group_id, GROUP_RAW, "a rewritten number must force RAW");
}

#[test]
fn exponent_spellings_are_restored_unchanged() {
    let original = b"{\"a\": 1E5, \"b\": -3e2, \"c\": 2.5E-3}".to_vec();
    let (restored, group_id) = round_trip_json(&original);
    assert_eq!(restored, original);
    assert_eq!(group_id, GROUP_RAW, "a rewritten number must force RAW");
}

#[test]
fn json_with_only_exact_number_text_is_still_minified() {
    let original = b"{ \"a\": 0.30000000000000004, \"b\": -0.0, \"c\": 1.50, \"d\": 123456789012345678901234567890 }";
    let (restored, group_id) = round_trip_json(original);
    assert_eq!(
        restored,
        b"{\"a\":0.30000000000000004,\"b\":-0.0,\"c\":1.50,\"d\":123456789012345678901234567890}"
    );
    assert_eq!(group_id, GROUP_JSON);
}

#[test]
fn number_like_text_inside_strings_does_not_force_raw() {
    let original = b"{ \"note\": \"-0 and 1E5 \\\" -3e2\", \"n\": 7 }";
    let (restored, group_id) = round_trip_json(original);
    assert_eq!(restored, b"{\"note\":\"-0 and 1E5 \\\" -3e2\",\"n\":7}");
    assert_eq!(group_id, GROUP_JSON);
}
