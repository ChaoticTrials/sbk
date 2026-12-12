//! A RAW file larger than one frame is hashed (`verify`) or written to the
//! output archive (`convert`) one batch of frames at a time, so memory does not
//! grow with the size of the file. Checksums are still verified for every file.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use sbk::checksum::Hasher;
use sbk::convert::{ConvertFormat, convert_from_sbk};
use sbk::filter::{CompressOptions, FilterMode};
use sbk::format::header::{Algorithm, read_header, write_header};
use sbk::format::index::{IndexEntry, read_index, write_index};
use sbk::solid::FRAME_SIZE;
use tempfile::{TempDir, tempdir};

/// Counts live heap bytes and the highest value reached since the last reset.
struct TrackingAllocator;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn note_growth(bytes: usize) {
    let now = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            note_growth(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            note_growth(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new_ptr = unsafe { System.realloc(ptr, layout, new_size) };
        if !new_ptr.is_null() {
            if new_size >= layout.size() {
                note_growth(new_size - layout.size());
            } else {
                CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        new_ptr
    }
}

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator;

/// The tests share one allocator counter, so they run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

const FRAME: u64 = FRAME_SIZE;
const MEMORY_LIMIT: usize = 100 * 1024 * 1024;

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

/// Deterministic, compressible content that differs between frames, so a frame
/// read at the wrong offset is detected.
fn write_patterned(path: &Path, len: u64, seed: u8) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut f = File::create(path).unwrap();
    let mut block = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    while written < len {
        let n = (len - written).min(block.len() as u64) as usize;
        let mixed = (written / 4096) as u32;
        for (i, b) in block[..n].iter_mut().enumerate() {
            *b = seed
                .wrapping_add((i % 251) as u8)
                .wrapping_add(mixed as u8)
                .wrapping_add((mixed >> 8) as u8);
        }
        f.write_all(&block[..n]).unwrap();
        written += n as u64;
    }
}

/// Length and xxHash32 of everything `reader` yields, read in chunks so the
/// check itself does not hold the content in memory.
fn digest(mut reader: impl Read) -> (u64, u32) {
    let mut hasher = Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut len = 0u64;
    loop {
        let n = reader.read(&mut buf).unwrap();
        if n == 0 {
            return (len, hasher.finish());
        }
        hasher.update(&buf[..n]);
        len += n as u64;
    }
}

fn digest_of_file(path: &Path) -> (u64, u32) {
    digest(File::open(path).unwrap())
}

struct Fixture {
    _tmp: TempDir,
    world: PathBuf,
    archive: PathBuf,
    out_dir: PathBuf,
    files: Vec<String>,
}

fn fixture(files: &[(&str, u64, u8)]) -> Fixture {
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    fs::create_dir_all(&world).unwrap();
    for (rel, len, seed) in files {
        write_patterned(&world.join(rel), *len, *seed);
    }
    let archive = tmp.path().join("world.sbk");
    sbk::compress::compress(&world, &opts(&archive)).unwrap();
    let out_dir = tmp.path().join("out");
    fs::create_dir_all(&out_dir).unwrap();
    Fixture {
        _tmp: tmp,
        world,
        archive,
        out_dir,
        files: files.iter().map(|(rel, _, _)| rel.to_string()).collect(),
    }
}

/// Rewrites the index of `archive` after `edit`, keeping every frame as it is.
fn edit_index(archive: &Path, edit: impl FnOnce(&mut Vec<IndexEntry>)) {
    let mut f = File::open(archive).unwrap();
    let mut header = read_header(&mut f).unwrap();
    f.seek(SeekFrom::Start(header.index_offset)).unwrap();
    let codec = sbk::codec::from_algorithm(header.algorithm);
    let mut entries = read_index(
        &mut f,
        header.format_version,
        &*codec,
        header.index_compressed_size,
        header.index_raw_size,
        header.index_checksum,
    )
    .unwrap();
    drop(f);
    edit(&mut entries);

    let mut index_bytes = Vec::new();
    let (compressed, raw, checksum) = write_index(
        &entries,
        header.format_version,
        &*codec,
        1,
        &mut index_bytes,
    )
    .unwrap();
    header.index_compressed_size = compressed;
    header.index_raw_size = raw;
    header.index_checksum = checksum;
    let mut f = fs::OpenOptions::new().write(true).open(archive).unwrap();
    f.set_len(header.index_offset).unwrap();
    f.seek(SeekFrom::Start(header.index_offset)).unwrap();
    f.write_all(&index_bytes).unwrap();
    f.seek(SeekFrom::Start(0)).unwrap();
    write_header(&mut f, &header).unwrap();
}

fn flip_file_checksum(archive: &Path, path: &str) {
    edit_index(archive, |entries| {
        for e in entries.iter_mut().filter(|e| e.path == path) {
            e.file_checksum ^= 1;
        }
    });
}

/// Runs `action` and returns its result with how far the heap grew above its
/// starting size while it ran.
fn measure_growth<T>(action: impl FnOnce() -> T) -> (T, usize) {
    let baseline = CURRENT.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    let result = action();
    (
        result,
        PEAK.load(Ordering::Relaxed).saturating_sub(baseline),
    )
}

fn convert(fx: &Fixture, format: ConvertFormat, name: &str) -> PathBuf {
    let output = fx.out_dir.join(name);
    convert_from_sbk(&fx.archive, &output, format, 2, 1).unwrap();
    output
}

/// Checks that `output` holds every file of the fixture with its original content.
fn assert_output_matches_world(fx: &Fixture, output: &Path, format: ConvertFormat) {
    let file = File::open(output).unwrap();
    let mut found: Vec<(String, (u64, u32))> = Vec::new();
    match format {
        ConvertFormat::Zip => {
            let mut zip = zip::ZipArchive::new(file).unwrap();
            for i in 0..zip.len() {
                let entry = zip.by_index(i).unwrap();
                found.push((entry.name().to_string(), digest(entry)));
            }
        }
        ConvertFormat::TarGz => {
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
            for entry in tar.entries().unwrap() {
                let entry = entry.unwrap();
                let name = entry.path().unwrap().to_string_lossy().into_owned();
                found.push((name, digest(entry)));
            }
        }
        ConvertFormat::TarXz => {
            let mut tar = tar::Archive::new(xz2::read::XzDecoder::new(file));
            for entry in tar.entries().unwrap() {
                let entry = entry.unwrap();
                let name = entry.path().unwrap().to_string_lossy().into_owned();
                found.push((name, digest(entry)));
            }
        }
        ConvertFormat::Sbk => unreachable!(),
    }
    found.sort();
    let mut expected: Vec<(String, (u64, u32))> = fx
        .files
        .iter()
        .map(|rel| (rel.clone(), digest_of_file(&fx.world.join(rel))))
        .collect();
    expected.sort();
    assert_eq!(found, expected);
}

const NEIGHBOR_LAYOUT: &[(&str, u64, u8)] = &[
    ("a_small.txt", 100, 1),
    ("b_exact_frame.bin", FRAME, 2),
    ("c_just_over.bin", FRAME + 1, 3),
    ("d_between.txt", 5000, 4),
    ("e_three_frames.bin", 3 * FRAME - 7, 5),
    ("sub/f_small.txt", 1, 6),
];

#[test]
fn verifying_a_large_raw_file_keeps_memory_independent_of_its_size() {
    let _guard = serial();
    let fx = fixture(&[("huge.bin", 10 * FRAME + 1000, 3)]);

    let (result, growth) = measure_growth(|| sbk::verify::verify(&fx.archive, 2));

    assert!(result.unwrap(), "an intact archive must verify");
    assert!(
        growth < MEMORY_LIMIT,
        "verify peaked {growth} bytes above its starting heap for a {} byte file; \
         it must stay under {MEMORY_LIMIT} however large the file is",
        10 * FRAME + 1000
    );
}

#[test]
fn raw_files_around_the_frame_size_verify_next_to_small_neighbors() {
    let _guard = serial();
    let fx = fixture(NEIGHBOR_LAYOUT);
    assert!(sbk::verify::verify(&fx.archive, 2).unwrap());
    assert!(sbk::verify::verify(&fx.archive, 1).unwrap());
    assert!(sbk::verify::verify(&fx.archive, 5).unwrap());
}

#[test]
fn verify_fails_for_a_large_raw_file_with_a_wrong_checksum() {
    let _guard = serial();
    let fx = fixture(NEIGHBOR_LAYOUT);
    flip_file_checksum(&fx.archive, "e_three_frames.bin");
    assert!(!sbk::verify::verify(&fx.archive, 2).unwrap());
}

#[test]
fn verify_still_checks_the_files_that_share_a_frame_with_a_large_raw_file() {
    let _guard = serial();
    for neighbor in [
        "a_small.txt",
        "b_exact_frame.bin",
        "d_between.txt",
        "sub/f_small.txt",
    ] {
        let fx = fixture(NEIGHBOR_LAYOUT);
        flip_file_checksum(&fx.archive, neighbor);
        assert!(
            !sbk::verify::verify(&fx.archive, 2).unwrap(),
            "a wrong checksum on {neighbor} must fail verification"
        );
    }
}

#[test]
fn verify_fails_when_a_large_raw_file_is_longer_than_its_frames() {
    let _guard = serial();
    let fx = fixture(&[("big.bin", 2 * FRAME + 10, 7)]);
    edit_index(&fx.archive, |entries| {
        for e in entries.iter_mut() {
            e.stream_raw_size += 1;
        }
    });
    // Whether it reports the damage as a failed check or as an error, a
    // damaged archive must never verify as intact.
    assert!(!matches!(sbk::verify::verify(&fx.archive, 2), Ok(true)));
}

#[test]
fn converting_a_large_raw_file_to_zip_keeps_memory_independent_of_its_size() {
    let _guard = serial();
    let fx = fixture(&[("huge.bin", 10 * FRAME + 1000, 3)]);
    let output = fx.out_dir.join("world.zip");

    let (result, growth) =
        measure_growth(|| convert_from_sbk(&fx.archive, &output, ConvertFormat::Zip, 2, 1));

    assert_eq!(result.unwrap(), 1);
    assert!(
        growth < MEMORY_LIMIT,
        "convert peaked {growth} bytes above its starting heap for a {} byte file; \
         it must stay under {MEMORY_LIMIT} however large the file is",
        10 * FRAME + 1000
    );
    assert_output_matches_world(&fx, &output, ConvertFormat::Zip);
}

#[test]
fn converting_a_large_raw_file_to_tar_gz_keeps_memory_independent_of_its_size() {
    let _guard = serial();
    let fx = fixture(&[("huge.bin", 10 * FRAME + 1000, 3)]);
    let output = fx.out_dir.join("world.tar.gz");

    let (result, growth) =
        measure_growth(|| convert_from_sbk(&fx.archive, &output, ConvertFormat::TarGz, 2, 1));

    assert_eq!(result.unwrap(), 1);
    assert!(
        growth < MEMORY_LIMIT,
        "convert peaked {growth} bytes above its starting heap for a {} byte file; \
         it must stay under {MEMORY_LIMIT} however large the file is",
        10 * FRAME + 1000
    );
    assert_output_matches_world(&fx, &output, ConvertFormat::TarGz);
}

#[test]
fn raw_files_around_the_frame_size_convert_next_to_small_neighbors() {
    let _guard = serial();
    let fx = fixture(NEIGHBOR_LAYOUT);
    for (format, name) in [
        (ConvertFormat::Zip, "world.zip"),
        (ConvertFormat::TarGz, "world.tar.gz"),
        (ConvertFormat::TarXz, "world.tar.xz"),
    ] {
        let output = convert(&fx, format, name);
        assert_output_matches_world(&fx, &output, format);
    }
}

#[test]
fn converting_a_large_raw_file_with_a_wrong_checksum_publishes_nothing() {
    let _guard = serial();
    for (format, name) in [
        (ConvertFormat::Zip, "world.zip"),
        (ConvertFormat::TarGz, "world.tar.gz"),
    ] {
        let fx = fixture(&[("big.bin", 3 * FRAME, 4), ("small.txt", 50, 5)]);
        flip_file_checksum(&fx.archive, "big.bin");
        let output = fx.out_dir.join(name);

        let err = convert_from_sbk(&fx.archive, &output, format, 2, 1)
            .expect_err("a checksum mismatch must fail the conversion");

        assert!(format!("{err:#}").contains("big.bin"), "{err:#}");
        let left: Vec<_> = fs::read_dir(&fx.out_dir).unwrap().collect();
        assert!(
            left.is_empty(),
            "neither the output nor a partial file may remain: {left:?}"
        );
    }
}

/// An output that cannot be discarded, such as a pipe, receives bytes at once, so
/// a file whose checksum does not match must never reach it.
#[cfg(unix)]
#[test]
fn a_large_raw_file_with_a_wrong_checksum_is_never_sent_to_a_pipe() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let _guard = serial();
    let fx = fixture(&[("big.bin", 2 * FRAME + 5, 4)]);
    flip_file_checksum(&fx.archive, "big.bin");
    let fifo = fx.out_dir.join("pipe.tar.gz");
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

    let result = convert_from_sbk(&fx.archive, &fifo, ConvertFormat::TarGz, 2, 1);

    let received = reader.join().unwrap();
    let err = result.expect_err("a checksum mismatch must fail the conversion");
    assert!(format!("{err:#}").contains("big.bin"), "{err:#}");
    // Only archive framing may have been written; the file's content compresses
    // to far more than this.
    assert!(
        received.len() < 4096,
        "{} bytes reached the pipe although the file's checksum does not match",
        received.len()
    );
}

/// The index is untrusted and may describe overlapping ranges of one stream.
/// `extract` and `convert` handle them, so `verify` must check each entry too.
#[test]
fn verify_checks_an_entry_whose_range_lies_inside_a_large_raw_file() {
    let _guard = serial();
    let fx = fixture(&[
        ("a_big.bin", 2 * FRAME + FRAME / 2, 7),
        ("b_small.txt", 100, 8),
    ]);
    let inner_offset = FRAME + 10;
    let mut inner = vec![0u8; 100];
    let mut big = File::open(fx.world.join("a_big.bin")).unwrap();
    big.seek(SeekFrom::Start(inner_offset)).unwrap();
    big.read_exact(&mut inner).unwrap();
    edit_index(&fx.archive, |entries| {
        for e in entries.iter_mut().filter(|e| e.path == "b_small.txt") {
            e.stream_offset = inner_offset;
            e.file_checksum = sbk::checksum::hash(&inner);
        }
    });

    assert!(sbk::verify::verify(&fx.archive, 2).unwrap());
}
