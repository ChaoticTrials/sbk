//! Zip conversion keeps modification times independent of the local time zone.
//!
//! The DOS date and time stored in a zip entry is local wall-clock time with
//! no zone, so it cannot carry an absolute instant. The Info-ZIP extended
//! timestamp field (header ID 0x5455) stores seconds since the Unix epoch;
//! `sbk convert` writes it when producing a zip and prefers it when reading one.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use filetime::FileTime;
use sbk::convert::{ConvertFormat, convert_from_sbk, convert_to_sbk};
use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::Algorithm;
use sbk::format::index::IndexEntry;
use tempfile::TempDir;
use zip::extra_fields::ExtraField;
use zip::write::{SimpleFileOptions, ZipWriter};

/// An odd second count, so that the two-second resolution of DOS time would
/// visibly corrupt it.
const MTIME_SECS: i64 = 1_700_000_001;

/// Extended timestamp extra field: header ID 0x5455, flags byte 0x01 (only the
/// modification time follows), then the time as little-endian seconds.
fn extended_timestamp_field(secs: i32) -> Vec<u8> {
    let mut data = vec![0x01];
    data.extend_from_slice(&secs.to_le_bytes());
    data
}

fn read_sbk_index(path: &Path) -> Vec<IndexEntry> {
    use std::io::{Seek, SeekFrom};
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

/// Compress a one-file world whose file has the given modification time.
fn archive_with_mtime(tmp: &TempDir, secs: i64) -> PathBuf {
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    let file = world.join("level.txt");
    fs::write(&file, b"world data").unwrap();
    filetime::set_file_mtime(&file, FileTime::from_unix_time(secs, 0)).unwrap();

    let archive = tmp.path().join("world.sbk");
    let opts = CompressOptions {
        output: archive.clone(),
        threads: 1,
        level: 1,
        algorithm: Algorithm::Zstd,
        max_age: None,
        since: None,
        patterns: FilterMode::None,
        include_session_lock: false,
        quiet: true,
    };
    sbk::compress::compress(&world, &opts).unwrap();
    archive
}

fn mtime_ms_of(sbk_path: &Path, name: &str) -> i64 {
    read_sbk_index(sbk_path)
        .into_iter()
        .find(|e| e.path == name)
        .unwrap_or_else(|| panic!("{name} missing from the archive"))
        .mtime_ms
}

fn sbk_from_zip(zip_path: &Path, out: &Path) {
    convert_to_sbk(zip_path, out, ConvertFormat::Zip, 1, 1, Algorithm::Zstd).unwrap();
}

/// Write a zip with one entry whose DOS time is `dos` and, when given, whose
/// extended timestamp is `unix_secs`.
fn write_zip(path: &Path, dos: zip::DateTime, unix_secs: Option<i32>) {
    let mut writer = ZipWriter::new(File::create(path).unwrap());
    let mut opts = SimpleFileOptions::default()
        .last_modified_time(dos)
        .into_full_options();
    if let Some(secs) = unix_secs {
        opts.add_extra_data(0x5455, extended_timestamp_field(secs), false)
            .unwrap();
    }
    writer.start_file("level.txt", opts).unwrap();
    writer.write_all(b"world data").unwrap();
    writer.finish().unwrap();
}

#[test]
fn zip_output_records_the_modification_time_in_an_extended_timestamp_field() {
    let tmp = TempDir::new().unwrap();
    let archive = archive_with_mtime(&tmp, MTIME_SECS);
    let zip_path = tmp.path().join("world.zip");
    convert_from_sbk(&archive, &zip_path, ConvertFormat::Zip, 1, 1).unwrap();

    let mut zip = zip::ZipArchive::new(File::open(&zip_path).unwrap()).unwrap();
    let entry = zip.by_name("level.txt").unwrap();
    let recorded: Vec<u32> = entry
        .extra_data_fields()
        .filter_map(|field| match field {
            ExtraField::ExtendedTimestamp(ts) => ts.mod_time(),
            _ => None,
        })
        .collect();
    assert_eq!(recorded, vec![MTIME_SECS as u32]);
}

#[test]
fn zip_input_prefers_the_extended_timestamp_over_the_dos_time() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("foreign.zip");
    // The DOS time is 2001-02-03 04:05:06 and differs from the extended
    // timestamp by more than any local-time offset.
    let dos = zip::DateTime::from_date_and_time(2001, 2, 3, 4, 5, 6).unwrap();
    write_zip(&zip_path, dos, Some(MTIME_SECS as i32));

    let out = tmp.path().join("foreign.sbk");
    sbk_from_zip(&zip_path, &out);
    assert_eq!(mtime_ms_of(&out, "level.txt"), MTIME_SECS * 1000);
}

#[test]
fn zip_input_reads_a_pre_1970_extended_timestamp_as_signed() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("old.zip");
    let dos = zip::DateTime::from_date_and_time(2001, 2, 3, 4, 5, 6).unwrap();
    write_zip(&zip_path, dos, Some(-86_400));

    let out = tmp.path().join("old.sbk");
    sbk_from_zip(&zip_path, &out);
    assert_eq!(mtime_ms_of(&out, "level.txt"), -86_400 * 1000);
}

#[test]
fn zip_input_without_extended_timestamp_reads_the_dos_time() {
    let tmp = TempDir::new().unwrap();
    let zip_path = tmp.path().join("plain.zip");
    let dos = zip::DateTime::from_date_and_time(2001, 2, 3, 4, 5, 6).unwrap();
    write_zip(&zip_path, dos, None);

    let out = tmp.path().join("plain.sbk");
    sbk_from_zip(&zip_path, &out);
    // 2001-02-03 04:05:06 read as UTC.
    assert_eq!(mtime_ms_of(&out, "level.txt"), 981_173_106_000);
}

#[test]
fn sbk_to_zip_to_sbk_keeps_the_modification_time_to_the_second() {
    let tmp = TempDir::new().unwrap();
    let archive = archive_with_mtime(&tmp, MTIME_SECS);
    let zip_path = tmp.path().join("world.zip");
    convert_from_sbk(&archive, &zip_path, ConvertFormat::Zip, 1, 1).unwrap();

    let back = tmp.path().join("back.sbk");
    sbk_from_zip(&zip_path, &back);
    assert_eq!(mtime_ms_of(&back, "level.txt"), MTIME_SECS * 1000);
}
