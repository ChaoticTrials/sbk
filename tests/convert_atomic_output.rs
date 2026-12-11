//! `sbk convert` from SBK publishes its output atomically: the archive is
//! written to a temporary file next to the output and renamed into place only
//! after it is complete. A failed conversion leaves an existing file at the
//! output path untouched and no partial output or temporary file behind.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use sbk::convert::{ConvertFormat, convert_from_sbk};
use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::frame_dir::read_frame_dir;
use sbk::format::header::{Algorithm, read_header};
use tempfile::TempDir;

const SENTINEL: &[u8] = b"previous backup that a failed conversion must keep";

const OUTPUT_FORMATS: [(ConvertFormat, &str); 3] = [
    (ConvertFormat::Zip, "zip"),
    (ConvertFormat::TarGz, "tar.gz"),
    (ConvertFormat::TarXz, "tar.xz"),
];

/// Compress a small world into `<tmp>/world.sbk`. The archive is the only
/// file directly inside the returned directory.
fn small_archive() -> (TempDir, PathBuf) {
    let tmp = TempDir::new().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(world.join("data")).unwrap();
    fs::write(world.join("icon.png"), b"\x89PNG\r\n\x1a\nfakeicon").unwrap();
    fs::write(
        world.join("data/notes.txt"),
        b"hello world, this is a test file",
    )
    .unwrap();
    let archive = tmp.path().join("world.sbk");
    let opts = CompressOptions {
        output: archive.clone(),
        threads: 2,
        level: 1,
        algorithm: Algorithm::Zstd,
        max_age: None,
        since: None,
        patterns: FilterMode::None,
        include_session_lock: false,
        quiet: true,
    };
    sbk::compress::compress(&world, &opts).unwrap();
    fs::remove_dir_all(&world).unwrap();
    (tmp, archive)
}

/// Flip one byte inside the first data frame so its checksum no longer
/// matches the frame directory.
fn corrupt_first_frame(archive: &Path) {
    let mut f = File::open(archive).unwrap();
    let header = read_header(&mut f).unwrap();
    f.seek(SeekFrom::Start(header.frame_dir_offset)).unwrap();
    let frame_dir = read_frame_dir(&mut f, header.frame_size_bytes).unwrap();
    let offset = frame_dir
        .groups
        .iter()
        .flat_map(|g| g.iter())
        .next()
        .expect("archive should contain at least one frame")
        .frame_offset;
    let mut byte = [0u8; 1];
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.read_exact(&mut byte).unwrap();
    drop(f);
    let mut f = fs::OpenOptions::new().write(true).open(archive).unwrap();
    f.seek(SeekFrom::Start(offset)).unwrap();
    f.write_all(&[byte[0] ^ 0xFF]).unwrap();
}

fn file_names(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

fn names(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn failed_convert_keeps_the_existing_output_and_leaves_no_temporary_file() {
    let (tmp, archive) = small_archive();
    corrupt_first_frame(&archive);
    for (format, ext) in OUTPUT_FORMATS {
        let output_name = format!("backup.{ext}");
        let output = tmp.path().join(&output_name);
        fs::write(&output, SENTINEL).unwrap();

        let result = convert_from_sbk(&archive, &output, format, 2, 1);

        assert!(
            result.is_err(),
            "convert to {ext} from a corrupt archive must fail"
        );
        assert_eq!(
            fs::read(&output).unwrap(),
            SENTINEL,
            "a failed convert to {ext} must leave the existing output untouched"
        );
        assert_eq!(
            file_names(tmp.path()),
            names(&["world.sbk", &output_name]),
            "a failed convert to {ext} must not leave a temporary file behind"
        );
        fs::remove_file(&output).unwrap();
    }
}

#[test]
fn failed_convert_without_an_existing_output_leaves_nothing_behind() {
    let (tmp, archive) = small_archive();
    corrupt_first_frame(&archive);
    for (format, ext) in OUTPUT_FORMATS {
        let output = tmp.path().join(format!("backup.{ext}"));

        let result = convert_from_sbk(&archive, &output, format, 2, 1);

        assert!(
            result.is_err(),
            "convert to {ext} from a corrupt archive must fail"
        );
        assert_eq!(
            file_names(tmp.path()),
            names(&["world.sbk"]),
            "a failed convert to {ext} must leave neither partial output nor a temporary file"
        );
    }
}

#[test]
fn rejected_sbk_target_format_keeps_the_existing_output() {
    let (tmp, archive) = small_archive();
    let output = tmp.path().join("backup.sbk");
    fs::write(&output, SENTINEL).unwrap();

    let result = convert_from_sbk(&archive, &output, ConvertFormat::Sbk, 2, 1);

    assert!(result.is_err(), "SBK is not a valid target for SBK input");
    assert_eq!(fs::read(&output).unwrap(), SENTINEL);
    assert_eq!(file_names(tmp.path()), names(&["world.sbk", "backup.sbk"]));
}

fn zip_entry_names(path: &Path) -> BTreeSet<String> {
    let mut zip = zip::ZipArchive::new(File::open(path).unwrap()).unwrap();
    (0..zip.len())
        .map(|i| zip.by_index(i).unwrap().name().to_string())
        .collect()
}

fn tar_entry_names<R: Read>(reader: R) -> BTreeSet<String> {
    let mut tar = tar::Archive::new(reader);
    tar.entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect()
}

#[test]
fn successful_convert_replaces_the_existing_output_and_leaves_no_temporary_file() {
    let (tmp, archive) = small_archive();
    let expected_entries = names(&["data/notes.txt", "icon.png"]);
    for (format, ext) in OUTPUT_FORMATS {
        let output_name = format!("backup.{ext}");
        let output = tmp.path().join(&output_name);
        fs::write(&output, SENTINEL).unwrap();

        let written = convert_from_sbk(&archive, &output, format, 2, 1).unwrap();

        assert_eq!(written, 2);
        let entries = match format {
            ConvertFormat::Zip => zip_entry_names(&output),
            ConvertFormat::TarGz => {
                tar_entry_names(flate2::read::GzDecoder::new(File::open(&output).unwrap()))
            }
            ConvertFormat::TarXz => {
                tar_entry_names(xz2::read::XzDecoder::new(File::open(&output).unwrap()))
            }
            ConvertFormat::Sbk => unreachable!(),
        };
        assert_eq!(entries, expected_entries, "entries of the {ext} output");
        assert_eq!(
            file_names(tmp.path()),
            names(&["world.sbk", &output_name]),
            "a successful convert to {ext} must not leave a temporary file behind"
        );
        fs::remove_file(&output).unwrap();
    }
}

/// A FIFO cannot be replaced atomically; the archive is streamed into it and
/// the FIFO itself stays in place.
#[cfg(unix)]
#[test]
fn convert_writes_into_an_existing_fifo_without_replacing_it() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileTypeExt;

    let (tmp, archive) = small_archive();
    let fifo = tmp.path().join("pipe.tar.gz");
    let c_path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: `c_path` is a valid NUL-terminated path that outlives the call.
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);

    let reader_path = fifo.clone();
    let reader = std::thread::spawn(move || {
        let mut data = Vec::new();
        File::open(&reader_path)
            .unwrap()
            .read_to_end(&mut data)
            .unwrap();
        data
    });

    let written = convert_from_sbk(&archive, &fifo, ConvertFormat::TarGz, 2, 1).unwrap();
    // Checked before joining: if the FIFO had been replaced, no writer ever
    // opened it and the reader would block forever.
    assert!(
        fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo(),
        "the FIFO must not be replaced by a regular file"
    );
    let data = reader.join().unwrap();

    assert_eq!(written, 2);
    assert_eq!(
        tar_entry_names(flate2::read::GzDecoder::new(data.as_slice())),
        names(&["data/notes.txt", "icon.png"])
    );
    assert_eq!(file_names(tmp.path()), names(&["world.sbk", "pipe.tar.gz"]));
}

/// Writing through a symlinked output updates the link's target and keeps
/// the link, as writing the output directly would.
#[cfg(unix)]
#[test]
fn convert_to_a_symlinked_output_updates_the_link_target() {
    let (tmp, archive) = small_archive();
    let real_dir = tmp.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let target = real_dir.join("backup.zip");
    fs::write(&target, SENTINEL).unwrap();
    let link = tmp.path().join("backup.zip");
    std::os::unix::fs::symlink("real/backup.zip", &link).unwrap();

    let written = convert_from_sbk(&archive, &link, ConvertFormat::Zip, 2, 1).unwrap();

    assert_eq!(written, 2);
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the output symlink must stay in place"
    );
    assert_eq!(
        zip_entry_names(&target),
        names(&["data/notes.txt", "icon.png"])
    );
    assert_eq!(
        file_names(tmp.path()),
        names(&["world.sbk", "backup.zip", "real"])
    );
    assert_eq!(file_names(&real_dir), names(&["backup.zip"]));
}

/// A dangling symlinked output creates the link's target.
#[cfg(unix)]
#[test]
fn convert_to_a_dangling_symlinked_output_creates_the_link_target() {
    let (tmp, archive) = small_archive();
    let real_dir = tmp.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let link = tmp.path().join("backup.tar.gz");
    std::os::unix::fs::symlink("real/backup.tar.gz", &link).unwrap();

    convert_from_sbk(&archive, &link, ConvertFormat::TarGz, 2, 1).unwrap();

    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    let target = real_dir.join("backup.tar.gz");
    assert_eq!(
        tar_entry_names(flate2::read::GzDecoder::new(File::open(&target).unwrap())),
        names(&["data/notes.txt", "icon.png"])
    );
    assert_eq!(file_names(&real_dir), names(&["backup.tar.gz"]));
}

/// A failed conversion to a symlinked output keeps both the link and the
/// file it points to.
#[cfg(unix)]
#[test]
fn failed_convert_to_a_symlinked_output_keeps_the_link_target() {
    let (tmp, archive) = small_archive();
    corrupt_first_frame(&archive);
    let real_dir = tmp.path().join("real");
    fs::create_dir(&real_dir).unwrap();
    let target = real_dir.join("backup.zip");
    fs::write(&target, SENTINEL).unwrap();
    let link = tmp.path().join("backup.zip");
    std::os::unix::fs::symlink("real/backup.zip", &link).unwrap();

    assert!(convert_from_sbk(&archive, &link, ConvertFormat::Zip, 2, 1).is_err());

    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(&target).unwrap(), SENTINEL);
    assert_eq!(file_names(&real_dir), names(&["backup.zip"]));
    assert_eq!(
        file_names(tmp.path()),
        names(&["world.sbk", "backup.zip", "real"])
    );
}
