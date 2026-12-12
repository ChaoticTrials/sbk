//! A RAW file larger than one frame is streamed to disk frame by frame during
//! extraction, so extraction memory does not grow with the size of the file.
//! The checksum is verified incrementally before the file is published.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use filetime::FileTime;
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
/// written at the wrong offset is detected.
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

/// Compares two files in chunks, so the check itself does not hold either file in memory.
fn assert_same_content(expected: &Path, actual: &Path) {
    let mut a = File::open(expected).unwrap();
    let mut b = File::open(actual).unwrap();
    assert_eq!(
        a.metadata().unwrap().len(),
        b.metadata().unwrap().len(),
        "length of {}",
        actual.display()
    );
    let mut buf_a = vec![0u8; 1 << 20];
    let mut buf_b = vec![0u8; 1 << 20];
    let mut offset = 0u64;
    loop {
        let n = a.read(&mut buf_a).unwrap();
        if n == 0 {
            break;
        }
        b.read_exact(&mut buf_b[..n]).unwrap();
        assert!(
            buf_a[..n] == buf_b[..n],
            "{} differs within the 1 MiB chunk at offset {offset}",
            actual.display()
        );
        offset += n as u64;
    }
}

struct Fixture {
    _tmp: TempDir,
    world: PathBuf,
    archive: PathBuf,
    out: PathBuf,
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
    let out = tmp.path().join("out");
    Fixture {
        _tmp: tmp,
        world,
        archive,
        out,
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

fn names_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn extracting_a_large_raw_file_keeps_memory_independent_of_its_size() {
    let _guard = serial();
    // Ten full frames and a partial one: about 160 MiB.
    let fx = fixture(&[("huge.bin", 10 * FRAME + 1000, 3)]);

    let baseline = CURRENT.load(Ordering::Relaxed);
    PEAK.store(baseline, Ordering::Relaxed);
    sbk::extract::extract(&fx.archive, &["**".to_string()], &fx.out, 2).unwrap();
    let growth = PEAK.load(Ordering::Relaxed).saturating_sub(baseline);

    assert_same_content(&fx.world.join("huge.bin"), &fx.out.join("huge.bin"));
    let limit = 100 * 1024 * 1024;
    assert!(
        growth < limit,
        "extraction peaked {growth} bytes above its starting heap for a {} byte file; \
         it must stay under {limit} however large the file is",
        10 * FRAME + 1000
    );
}

#[test]
fn raw_files_around_the_frame_size_round_trip_next_to_small_neighbors() {
    let _guard = serial();
    let fx = fixture(&[
        ("a_small.txt", 100, 1),
        ("b_exact_frame.bin", FRAME, 2),
        ("c_just_over.bin", FRAME + 1, 3),
        ("d_between.txt", 5000, 4),
        ("e_three_frames.bin", 3 * FRAME - 7, 5),
        ("sub/f_small.txt", 1, 6),
    ]);
    sbk::extract::extract(&fx.archive, &["**".to_string()], &fx.out, 2).unwrap();
    for rel in [
        "a_small.txt",
        "b_exact_frame.bin",
        "c_just_over.bin",
        "d_between.txt",
        "e_three_frames.bin",
        "sub/f_small.txt",
    ] {
        assert_same_content(&fx.world.join(rel), &fx.out.join(rel));
    }
}

#[test]
fn selecting_only_a_large_raw_file_extracts_it_alone() {
    let _guard = serial();
    let fx = fixture(&[
        ("before.txt", 300, 1),
        ("big.bin", 2 * FRAME + 5, 2),
        ("after.txt", 300, 3),
    ]);
    sbk::extract::extract(&fx.archive, &["big.bin".to_string()], &fx.out, 3).unwrap();
    assert_eq!(names_in(&fx.out), vec!["big.bin".to_string()]);
    assert_same_content(&fx.world.join("big.bin"), &fx.out.join("big.bin"));
}

#[test]
fn a_streamed_file_gets_its_archived_modification_time() {
    let _guard = serial();
    let tmp = tempdir().unwrap();
    let world = tmp.path().join("world");
    write_patterned(&world.join("big.bin"), FRAME + 10, 9);
    let stamp = FileTime::from_unix_time(1_600_000_123, 456_000_000);
    filetime::set_file_mtime(world.join("big.bin"), stamp).unwrap();
    let archive = tmp.path().join("world.sbk");
    sbk::compress::compress(&world, &opts(&archive)).unwrap();

    let out = tmp.path().join("out");
    sbk::extract::extract(&archive, &["**".to_string()], &out, 2).unwrap();
    let restored =
        FileTime::from_last_modification_time(&fs::metadata(out.join("big.bin")).unwrap());
    assert_eq!(restored, stamp);
}

#[test]
fn a_streamed_file_with_a_wrong_checksum_is_never_published() {
    let _guard = serial();
    let fx = fixture(&[("big.bin", 3 * FRAME, 4), ("small.txt", 50, 5)]);
    edit_index(&fx.archive, |entries| {
        for e in entries.iter_mut().filter(|e| e.path == "big.bin") {
            e.file_checksum ^= 1;
        }
    });

    let err = sbk::extract::extract(&fx.archive, &["big.bin".to_string()], &fx.out, 2)
        .expect_err("a checksum mismatch must fail the extraction");
    assert!(format!("{err:#}").contains("big.bin"), "{err:#}");
    assert!(
        names_in(&fx.out).is_empty(),
        "neither the file nor a temporary file may remain: {:?}",
        names_in(&fx.out)
    );
}

#[test]
fn a_streamed_file_with_a_wrong_checksum_leaves_an_existing_file_untouched() {
    let _guard = serial();
    let fx = fixture(&[("big.bin", 2 * FRAME + 1, 4)]);
    edit_index(&fx.archive, |entries| {
        for e in entries.iter_mut() {
            e.file_checksum ^= 1;
        }
    });
    fs::create_dir_all(&fx.out).unwrap();
    fs::write(fx.out.join("big.bin"), b"previous contents").unwrap();

    sbk::extract::extract(&fx.archive, &["**".to_string()], &fx.out, 2)
        .expect_err("a checksum mismatch must fail the extraction");
    assert_eq!(
        fs::read(fx.out.join("big.bin")).unwrap(),
        b"previous contents"
    );
    assert_eq!(names_in(&fx.out), vec!["big.bin".to_string()]);
}

#[test]
fn canceling_while_a_large_file_is_streaming_leaves_nothing_behind() {
    let _guard = serial();
    let fx = fixture(&[("big.bin", 4 * FRAME, 7)]);
    let decoded = AtomicUsize::new(0);
    let result = sbk::extract::extract_with_progress(
        &fx.archive,
        &["**".to_string()],
        &fx.out,
        1,
        |phase, _, _| {
            if phase == "decode" {
                return decoded.fetch_add(1, Ordering::Relaxed) + 1 < 2;
            }
            true
        },
    );
    assert!(result.is_err(), "canceling must abort the extraction");
    assert!(
        names_in(&fx.out).is_empty(),
        "no partial file may remain: {:?}",
        names_in(&fx.out)
    );
}

#[test]
fn an_archived_name_ending_in_part_does_not_collide_with_streaming() {
    let _guard = serial();
    let fx = fixture(&[
        ("big.bin", FRAME + 100, 1),
        ("big.bin.part", FRAME + 100, 2),
    ]);
    sbk::extract::extract(&fx.archive, &["**".to_string()], &fx.out, 2).unwrap();
    assert_same_content(&fx.world.join("big.bin"), &fx.out.join("big.bin"));
    assert_same_content(&fx.world.join("big.bin.part"), &fx.out.join("big.bin.part"));
}
