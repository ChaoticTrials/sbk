//! `sbk convert` from a tar.gz must read the whole gzip stream. A gzip file
//! may hold several concatenated members (RFC 1952, section 2.2), as produced
//! by `cat a.gz b.gz`, appending writers, or bgzip. Every tar entry in every
//! member belongs to the archive and must reach the SBK output.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use flate2::Compression;
use flate2::write::GzEncoder;
use sbk::format::header::Algorithm;
use sbk::format::index::IndexEntry;
use tempfile::TempDir;

/// Tar block size; every header and every padded data section is a multiple of it.
const TAR_BLOCK: usize = 512;

const ENTRIES: &[(&str, &[u8])] = &[
    ("first.txt", b"stored in the first gzip member"),
    ("data/second.txt", b"stored in the second gzip member"),
    ("data/third.bin", &[0x5Au8; 1000]),
];

fn tar_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, data) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(1_600_000_000);
        builder.append_data(&mut header, path, *data).unwrap();
    }
    builder.into_inner().unwrap()
}

fn gzip_member(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// A tar.gz whose first gzip member holds only the first tar entry and whose
/// second member holds the remaining entries and the end-of-archive blocks.
/// The split lies on an entry boundary, so a reader that stops after the
/// first member sees a clean end of stream instead of a truncated entry.
fn two_member_tar_gz(path: &Path) {
    let tar = tar_bytes(ENTRIES);
    let first_data_len = ENTRIES[0].1.len();
    let split = TAR_BLOCK + first_data_len.div_ceil(TAR_BLOCK) * TAR_BLOCK;
    let (first, rest) = tar.split_at(split);

    let mut bytes = gzip_member(first);
    bytes.extend_from_slice(&gzip_member(rest));
    std::fs::write(path, bytes).unwrap();
}

fn read_sbk_index(path: &Path) -> Vec<IndexEntry> {
    let mut f = File::open(path).unwrap();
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

#[test]
fn convert_from_multi_member_tar_gz_keeps_entries_from_every_gzip_member() {
    let tmp = TempDir::new().unwrap();
    let targz = tmp.path().join("world.tar.gz");
    two_member_tar_gz(&targz);

    let sbk_path = tmp.path().join("world.sbk");
    sbk::convert::convert_to_sbk(
        &targz,
        &sbk_path,
        sbk::convert::ConvertFormat::TarGz,
        1,
        1,
        Algorithm::Zstd,
    )
    .unwrap();

    let mut paths: Vec<String> = read_sbk_index(&sbk_path)
        .into_iter()
        .map(|e| e.path)
        .collect();
    paths.sort();
    let mut expected: Vec<String> = ENTRIES.iter().map(|(p, _)| p.to_string()).collect();
    expected.sort();
    assert_eq!(
        paths, expected,
        "entries missing from the converted archive"
    );

    let restored = tmp.path().join("restored");
    sbk::decompress::decompress(&sbk_path, &restored, 1).unwrap();
    for (path, data) in ENTRIES {
        let mut got = Vec::new();
        File::open(restored.join(path))
            .unwrap_or_else(|e| panic!("missing {path} after restore: {e}"))
            .read_to_end(&mut got)
            .unwrap();
        assert_eq!(&got[..], *data, "content mismatch for {path}");
    }
}
