//! Header fields and decompressed frames must agree with the data they describe.
//! `flags` must be zero, `file_count` and `frame_dir_size` must match the parsed
//! index and frame directory, and a frame must decompress to exactly its declared
//! `frame_raw_sz`. Every reader refuses an archive that breaks one of these.

use std::collections::HashMap;
use std::fs;
use std::fs::File;
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};

use sbk::convert::{ConvertFormat, convert_from_sbk};
use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::frame_dir::read_frame_dir;
use sbk::format::header::{Algorithm, read_header, write_header};
use sbk::solid::extractor::slice_from_frames;
use tempfile::{TempDir, tempdir};

const ALGORITHMS: [Algorithm; 2] = [Algorithm::Lzma2, Algorithm::Zstd];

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

/// Archive with one RAW file and one JSON file, so two groups hold a frame.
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

/// Rewrite header fields and re-seal the header checksum.
fn edit_header(archive: &Path, edit: impl FnOnce(&mut sbk::format::header::Header)) {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(archive)
        .unwrap();
    let mut header = read_header(&mut file).unwrap();
    edit(&mut header);
    file.seek(SeekFrom::Start(0)).unwrap();
    write_header(&mut file, &header).unwrap();
}

/// Make the first frame of the first non-empty group declare one byte more than
/// it decompresses to. Frame checksums cover only the compressed bytes, so every
/// checksum stays valid.
fn declare_first_frame_one_byte_too_long(archive: &Path) {
    let mut file = File::open(archive).unwrap();
    let header = read_header(&mut file).unwrap();
    file.seek(SeekFrom::Start(header.frame_dir_offset)).unwrap();
    let frame_dir = read_frame_dir(&mut file, header.frame_size_bytes).unwrap();
    drop(file);

    let mut pos = header.frame_dir_offset;
    for group in &frame_dir.groups {
        pos += 4;
        if let Some(first) = group.first() {
            let raw_sz_at = pos + 8 + 4;
            let mut bytes = fs::read(archive).unwrap();
            let at = raw_sz_at as usize;
            bytes[at..at + 4].copy_from_slice(&(first.frame_raw_sz + 1).to_le_bytes());
            fs::write(archive, bytes).unwrap();
            return;
        }
    }
    panic!("archive should contain at least one frame");
}

/// Every reader must reject the archive with an error mentioning `needle`.
/// `info` only reads the header, frame directory and index, so it is included
/// only for defects visible there.
fn assert_every_reader_rejects(tmp: &TempDir, archive: &Path, needle: &str, include_info: bool) {
    let check = |what: &str, err: anyhow::Error| {
        let msg = format!("{err:#}");
        assert!(
            msg.contains(needle),
            "{what}: expected an error mentioning '{needle}', got: {msg}"
        );
    };
    if include_info {
        check("info", sbk::info::info(archive, false).unwrap_err());
    }
    check("verify", sbk::verify::verify(archive, 1).unwrap_err());
    check(
        "extract",
        sbk::extract::extract(archive, &["**".to_string()], &tmp.path().join("out"), 1)
            .unwrap_err(),
    );
    check(
        "convert",
        convert_from_sbk(
            archive,
            &tmp.path().join("out.tar.gz"),
            ConvertFormat::TarGz,
            1,
            1,
        )
        .unwrap_err(),
    );
    assert!(
        !tmp.path().join("out").join("notes.txt").exists(),
        "no file may be written from a rejected archive"
    );
}

#[test]
fn archive_with_nonzero_header_flags_is_rejected() {
    for algorithm in ALGORITHMS {
        let (tmp, archive) = archive(algorithm);
        edit_header(&archive, |h| h.flags = 1);
        assert_every_reader_rejects(&tmp, &archive, "flags", true);
    }
}

#[test]
fn archive_whose_file_count_differs_from_the_index_is_rejected() {
    for algorithm in ALGORITHMS {
        for delta in [1i64, -1] {
            let (tmp, archive) = archive(algorithm);
            edit_header(&archive, |h| {
                h.file_count = (h.file_count as i64 + delta) as u64;
            });
            assert_every_reader_rejects(&tmp, &archive, "file count", true);
        }
    }
}

#[test]
fn archive_whose_frame_directory_size_differs_from_its_contents_is_rejected() {
    for algorithm in ALGORITHMS {
        for delta in [1i64, -1] {
            let (tmp, archive) = archive(algorithm);
            edit_header(&archive, |h| {
                h.frame_dir_size = (h.frame_dir_size as i64 + delta) as u64;
            });
            assert_every_reader_rejects(&tmp, &archive, "frame directory size", true);
        }
    }
}

#[test]
fn frame_decompressing_to_fewer_bytes_than_declared_is_rejected() {
    for algorithm in ALGORITHMS {
        let (tmp, archive) = archive(algorithm);
        declare_first_frame_one_byte_too_long(&archive);
        assert_every_reader_rejects(&tmp, &archive, "decompression failed", false);
    }
}

#[test]
fn codec_rejects_output_shorter_than_the_declared_size() {
    for algorithm in ALGORITHMS {
        let codec = sbk::codec::from_algorithm(algorithm);
        let compressed = codec.compress(b"twelve bytes", 1).unwrap();
        assert_eq!(codec.decompress(&compressed, 12).unwrap(), b"twelve bytes");
        let err = codec.decompress(&compressed, 13).unwrap_err();
        assert!(
            err.to_string().contains("fewer than declared"),
            "{algorithm:?}: unexpected error: {err}"
        );
    }
}

#[test]
fn slice_from_frames_rejects_a_short_middle_frame() {
    let frame_size = 16u64;
    let mut frames: HashMap<(u8, u32), Vec<u8>> = HashMap::new();
    frames.insert((0, 0), vec![0u8; 16]);
    frames.insert((0, 1), vec![0u8; 10]); // should be 16 bytes
    frames.insert((0, 2), vec![0u8; 8]);

    let err = slice_from_frames(&frames, 0, 4, 36, frame_size).unwrap_err();
    assert!(
        err.to_string().contains("expected 36 bytes"),
        "unexpected error: {err}"
    );

    frames.insert((0, 1), vec![0u8; 16]);
    assert_eq!(
        slice_from_frames(&frames, 0, 4, 36, frame_size)
            .unwrap()
            .len(),
        36
    );
}

#[test]
fn unmodified_archives_still_pass_every_reader() {
    for algorithm in ALGORITHMS {
        let (tmp, archive) = archive(algorithm);
        sbk::info::info(&archive, false).unwrap();
        assert!(sbk::verify::verify(&archive, 1).unwrap());
        let out = tmp.path().join("out");
        sbk::extract::extract(&archive, &["**".to_string()], &out, 1).unwrap();
        assert!(out.join("notes.txt").exists());
    }
}
