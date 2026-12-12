use anyhow::Context;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;

use crate::checksum::{Hasher, hash};
use crate::classify::Group;
use crate::codec;
use crate::display::escape_path;
use crate::error::SbkError;
use crate::format::frame_dir::read_frame_dir;
use crate::format::header::{open_archive, validate_counts};
use crate::format::index::{
    IndexEntry, case_collision_warning, check_file_checksum, check_streamed_checksum,
    find_patterns, read_index, validate_entries, validate_entry_path,
};
use crate::part_file::PartFile;
use crate::preprocess::{json::reconstruct_json, mca::reconstruct_mca, nbt::reconstruct_nbt};
use crate::solid::extractor::{
    frame_slice_bounds, frame_span, incomplete_stream_error, slice_from_frames,
};

/// Converts milliseconds since the Unix epoch, which may be negative, to a
/// `FileTime`. Floor division keeps the nanosecond part within 0..1_000_000_000
/// for times before the epoch, as `FileTime::from_unix_time` requires.
fn file_time_from_unix_ms(mtime_ms: i64) -> filetime::FileTime {
    filetime::FileTime::from_unix_time(
        mtime_ms.div_euclid(1000),
        (mtime_ms.rem_euclid(1000) * 1_000_000) as u32,
    )
}

fn unrestorable_mtime_warning(path: &Path, mtime_ms: i64) -> String {
    format!(
        "Warning: could not restore the modification time of {} ({} ms is out of range for this system)",
        escape_path(path),
        mtime_ms
    )
}

/// Applies the archived modification time to an extracted file. A timestamp the
/// platform cannot represent (a hostile or foreign archive can store any `i64`)
/// is reported and skipped: the file contents are already verified and written,
/// and failing here would drop every file that has not been extracted yet. Other
/// failures, such as a permission error, still abort the extraction. `warn`
/// controls only whether the skipped timestamp is reported.
fn restore_mtime(path: &Path, mtime_ms: i64, warn: bool) -> anyhow::Result<()> {
    match filetime::set_file_mtime(path, file_time_from_unix_ms(mtime_ms)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
            if warn {
                eprintln!("{}", unrestorable_mtime_warning(path, mtime_ms));
            }
            Ok(())
        }
        Err(e) => Err(e).with_context(|| {
            format!(
                "failed to set the modification time of '{}'",
                escape_path(path)
            )
        }),
    }
}

/// How an extraction reports on itself. Errors are always returned to the caller.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reporting {
    /// Command-line use: progress bars and every non-fatal warning on stderr.
    Console,
    /// No progress bars and no warnings.
    Quiet,
    /// Progress goes to the caller's callback; only the warnings that concern the
    /// restored files (not the archive's naming) are printed.
    Callback,
}

pub fn extract(
    archive: &Path,
    patterns: &[String],
    output_dir: &Path,
    threads: usize,
) -> anyhow::Result<u64> {
    extract_with_quiet(archive, patterns, output_dir, threads, false)
}

/// Like [`extract`], and with `quiet` set suppresses the progress bars and the
/// non-fatal warnings. Errors are still returned.
pub fn extract_with_quiet(
    archive: &Path,
    patterns: &[String],
    output_dir: &Path,
    threads: usize,
    quiet: bool,
) -> anyhow::Result<u64> {
    let reporting = if quiet {
        Reporting::Quiet
    } else {
        Reporting::Console
    };
    extract_impl(
        archive,
        patterns,
        output_dir,
        threads,
        |_, _, _| true,
        reporting,
    )
}

/// Extraction with a progress callback for GUI use.
/// `on_progress(phase, completed, total)` is called after each frame/file is processed.
/// Returns `false` from the callback to cancel extraction.
pub fn extract_with_progress<F>(
    archive: &Path,
    patterns: &[String],
    output_dir: &Path,
    threads: usize,
    on_progress: F,
) -> anyhow::Result<u64>
where
    F: Fn(&str, usize, usize) -> bool + Send + Sync,
{
    extract_impl(
        archive,
        patterns,
        output_dir,
        threads,
        on_progress,
        Reporting::Callback,
    )
}

fn extract_impl<F>(
    archive: &Path,
    patterns: &[String],
    output_dir: &Path,
    threads: usize,
    on_progress: F,
    reporting: Reporting,
) -> anyhow::Result<u64>
where
    F: Fn(&str, usize, usize) -> bool + Send + Sync,
{
    let show_bars = reporting == Reporting::Console;
    let warn_restore = reporting != Reporting::Quiet;
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .ok();

    // Stage 1: read header, frame dir, index
    let (mut f, header) = open_archive(archive)?;
    let codec = codec::from_algorithm(header.algorithm);
    let decode_label = match header.algorithm {
        crate::format::header::Algorithm::Lzma2 => "XZ Decode    ",
        crate::format::header::Algorithm::Zstd => "ZSTD Decode  ",
    };

    let frame_size = header.frame_size_bytes;

    f.seek(SeekFrom::Start(header.frame_dir_offset))?;
    let frame_dir = read_frame_dir(&mut f, frame_size)?;

    f.seek(SeekFrom::Start(header.index_offset))?;
    let all_entries = read_index(
        &mut f,
        header.format_version,
        &*codec,
        header.index_compressed_size,
        header.index_raw_size,
        header.index_checksum,
    )?;
    validate_counts(&header, &frame_dir, &all_entries)?;
    validate_entries(&all_entries, &frame_dir, frame_size)?;
    if show_bars && let Some(warning) = case_collision_warning(&all_entries) {
        eprintln!("Warning: {warning}");
    }

    // Match patterns
    let pattern_matches = find_patterns(&all_entries, patterns)?;

    // A pattern that selects nothing is almost always a typo, so refuse before
    // writing anything. "**" is exempt: it matches everything, including an
    // empty archive, which `decompress` relies on.
    let unmatched: Vec<String> = pattern_matches
        .unmatched
        .iter()
        .filter(|p| **p != "**")
        .map(|p| p.to_string())
        .collect();
    if !unmatched.is_empty() {
        return Err(SbkError::NoMatch(unmatched).into());
    }
    let matched = pattern_matches.entries;

    // Path traversal guard: no matched entry may escape the output directory.
    for entry in &matched {
        validate_entry_path(&entry.path)?;
    }
    if matched.is_empty() {
        // Only "**" on an empty archive (or no patterns) gets here.
        return Ok(0);
    }

    // A RAW entry larger than one frame is streamed to disk one batch of frames
    // at a time and hashed as it is written, so extraction memory does not grow
    // with its size. Every other entry is rebuilt in memory from cached frames:
    // an entry of at most one frame spans at most two, and the MCA, NBT and JSON
    // groups are reconstructed from their whole preprocessed stream.
    let is_streamed =
        |e: &IndexEntry| e.group_id == Group::Raw as u8 && e.stream_raw_size > frame_size;
    let streamed_indices: Vec<usize> = matched
        .iter()
        .enumerate()
        .filter(|(_, e)| is_streamed(e))
        .map(|(i, _)| i)
        .collect();

    // Collect unique frames needed by the in-memory entries, with per-entry
    // tracking and reference counts.
    let mut frames_needed: Vec<HashSet<(u8, u32)>> = Vec::with_capacity(matched.len());
    let mut frame_refcount: HashMap<(u8, u32), usize> = HashMap::new();

    for entry in &matched {
        let mut needed: HashSet<(u8, u32)> = HashSet::new();
        if entry.stream_raw_size > 0 && !is_streamed(entry) {
            let (start, end) = frame_span(entry.stream_offset, entry.stream_raw_size, frame_size);
            for fi in start..=end {
                let key = (entry.group_id, fi);
                needed.insert(key);
                *frame_refcount.entry(key).or_insert(0) += 1;
            }
        }
        frames_needed.push(needed);
    }

    let batch_size = threads.max(1);
    let mut unique_frames_sorted: Vec<(u8, u32)> = frame_refcount.keys().copied().collect();
    unique_frames_sorted.sort_unstable();
    // A frame shared by a streamed entry and a neighbor is read once for each.
    let total_frames = unique_frames_sorted.len()
        + streamed_indices
            .iter()
            .map(|&i| {
                let e = &matched[i];
                let (start, end) = frame_span(e.stream_offset, e.stream_raw_size, frame_size);
                (end - start) as usize + 1
            })
            .sum::<usize>();

    let mp = if show_bars {
        MultiProgress::new()
    } else {
        MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
    };
    let bar_style = ProgressStyle::with_template("{prefix} [{bar:40}] {pos}/{len} {wide_msg}")
        .unwrap()
        .progress_chars("=> ");

    let bar_decomp = mp.add(ProgressBar::new(total_frames as u64));
    bar_decomp.set_style(bar_style.clone());
    bar_decomp.set_prefix("Decompressing");

    let bar_decode = mp.add(ProgressBar::new(total_frames as u64));
    bar_decode.set_style(bar_style.clone());
    bar_decode.set_prefix(decode_label);

    let bar_write = mp.add(ProgressBar::new(matched.len() as u64));
    bar_write.set_style(bar_style.clone());
    bar_write.set_prefix("Writing      ");

    let mut decompressed_frames: HashMap<(u8, u32), Vec<u8>> = HashMap::new();
    let mut entry_written: Vec<bool> = vec![false; matched.len()];
    let total_files = matched.len();
    let completed = Arc::new(AtomicUsize::new(0));
    let created_dirs: Mutex<HashSet<PathBuf>> = Mutex::new(HashSet::new());
    let frames_read = Cell::new(0usize);
    let decode_count = AtomicUsize::new(0);

    // Reads one compressed frame and verifies its checksum.
    let read_frame = |f: &mut File, (group_id, frame_idx): (u8, u32)| -> anyhow::Result<Vec<u8>> {
        let group_frames = &frame_dir.groups[group_id as usize];
        if frame_idx as usize >= group_frames.len() {
            return Err(anyhow::anyhow!(
                "frame index {} out of bounds for group {}",
                frame_idx,
                group_id
            ));
        }
        let entry = &group_frames[frame_idx as usize];
        // Sanity-check compressed size before allocating (guards against corrupt/malicious archives).
        // 256 MiB is a generous upper bound; real compressed frames are typically far smaller.
        const MAX_COMPRESSED_FRAME: u32 = 256 * 1024 * 1024;
        if entry.frame_compressed_sz > MAX_COMPRESSED_FRAME {
            return Err(anyhow::anyhow!(
                "frame ({},{}) compressed size {} exceeds sanity limit",
                group_id,
                frame_idx,
                entry.frame_compressed_sz
            ));
        }
        let mut buf = vec![0u8; entry.frame_compressed_sz as usize];
        f.seek(SeekFrom::Start(entry.frame_offset))?;
        f.read_exact(&mut buf)?;
        if hash(&buf) != entry.frame_checksum {
            return Err(SbkError::FrameChecksumMismatch(frame_idx).into());
        }
        bar_decomp.inc(1);
        frames_read.set(frames_read.get() + 1);
        if !on_progress("decompress", frames_read.get(), total_frames) {
            return Err(anyhow::anyhow!("cancelled"));
        }
        Ok(buf)
    };

    // Decompresses a batch of frames in parallel, each bounded by its declared size.
    let decompress_batch = |batch: &[((u8, u32), Vec<u8>)]| -> anyhow::Result<Vec<Vec<u8>>> {
        batch
            .par_iter()
            .map(|(key, compressed)| {
                let expected_raw_sz = frame_dir.groups[key.0 as usize][key.1 as usize].frame_raw_sz;
                let raw = codec.decompress(compressed, expected_raw_sz).map_err(|e| {
                    anyhow::anyhow!("frame ({},{}) decompression failed: {}", key.0, key.1, e)
                })?;
                bar_decode.inc(1);
                let n = decode_count.fetch_add(1, Ordering::Relaxed) + 1;
                if !on_progress("decode", n, total_frames) {
                    return Err(anyhow::anyhow!("cancelled"));
                }
                Ok(raw)
            })
            .collect()
    };

    let ensure_parent = |out_path: &Path| -> anyhow::Result<()> {
        if let Some(parent) = out_path.parent() {
            let needs_create = {
                let dirs = created_dirs.lock().unwrap();
                !dirs.contains(parent)
            };
            if needs_create {
                std::fs::create_dir_all(parent)?;
                let mut dirs = created_dirs.lock().unwrap();
                dirs.insert(parent.to_path_buf());
            }
        }
        Ok(())
    };

    let finish_entry = || -> anyhow::Result<()> {
        bar_write.inc(1);
        let n = completed.fetch_add(1, Ordering::Relaxed) + 1;
        if !on_progress("write", n, total_files) {
            return Err(anyhow::anyhow!("cancelled"));
        }
        Ok(())
    };

    // Shared write logic for one in-memory matched entry (Phase C and the
    // zero-size pre-pass below). `frames` holds the decompressed frames the
    // entry needs.
    let write_entry = |i: usize, frames: &HashMap<(u8, u32), Vec<u8>>| -> anyhow::Result<()> {
        let entry = &matched[i];
        let preprocessed = slice_from_frames(
            frames,
            entry.group_id,
            entry.stream_offset,
            entry.stream_raw_size,
            frame_size,
        )?;
        // RAW files are restored verbatim: refuse to write one that no longer
        // matches the checksum recorded at compress time.
        check_file_checksum(entry, &preprocessed)?;
        let out_path = output_dir.join(&entry.path);
        ensure_parent(&out_path)?;
        let group = Group::from_u8(entry.group_id)
            .ok_or_else(|| anyhow::anyhow!("unknown group_id {}", entry.group_id))?;
        match group {
            Group::Mca => reconstruct_mca(&preprocessed, &out_path, header.format_version)?,
            Group::Nbt => reconstruct_nbt(&preprocessed, &out_path)?,
            Group::Json => reconstruct_json(&preprocessed, &out_path)?,
            Group::Raw => std::fs::write(&out_path, &preprocessed)?,
        }
        restore_mtime(&out_path, entry.mtime_ms, warn_restore)?;
        finish_entry()
    };

    // Writes one streamed entry: its frames are read and decompressed a batch at
    // a time and appended to a temporary file next to the destination while the
    // checksum is computed. The file is moved into place only after the checksum
    // matches, so a failed or canceled extraction never leaves a partial or
    // mismatching file at the destination.
    let stream_entry = |f: &mut File, i: usize| -> anyhow::Result<()> {
        let entry = &matched[i];
        let out_path = output_dir.join(&entry.path);
        ensure_parent(&out_path)?;
        let span = frame_span(entry.stream_offset, entry.stream_raw_size, frame_size);
        let (part, mut file) = PartFile::create_unique(&out_path)?;
        let mut hasher = Hasher::new();
        let mut written = 0u64;
        let frame_indices: Vec<u32> = (span.0..=span.1).collect();
        for chunk in frame_indices.chunks(batch_size) {
            let mut batch: Vec<((u8, u32), Vec<u8>)> = Vec::with_capacity(chunk.len());
            for &fi in chunk {
                let key = (entry.group_id, fi);
                batch.push((key, read_frame(f, key)?));
            }
            let raw_frames = decompress_batch(&batch)?;
            drop(batch);
            for (&fi, raw) in chunk.iter().zip(&raw_frames) {
                let range = frame_slice_bounds(
                    entry.group_id,
                    fi,
                    span,
                    entry.stream_offset,
                    entry.stream_raw_size,
                    frame_size,
                    raw.len(),
                )?;
                let bytes = &raw[range];
                hasher.update(bytes);
                file.write_all(bytes)?;
                written += bytes.len() as u64;
            }
        }
        // A frame before the last one that is shorter than `frame_size` leaves
        // the entry short without tripping the per-frame bounds above.
        if written != entry.stream_raw_size {
            return Err(incomplete_stream_error(
                entry.group_id,
                entry.stream_offset,
                entry.stream_raw_size,
                written,
            ));
        }
        check_streamed_checksum(entry, hasher.finish())?;
        drop(file);
        part.persist(&out_path)?;
        restore_mtime(&out_path, entry.mtime_ms, warn_restore)?;
        finish_entry()
    };

    // Zero-size entries need no frames, so the frame loop below may never run
    // (e.g. an archive containing only empty files). Write them up front.
    let empty_indices: Vec<usize> = matched
        .iter()
        .enumerate()
        .filter(|(_, e)| e.stream_raw_size == 0)
        .map(|(i, _)| i)
        .collect();
    let empty_results: Vec<anyhow::Result<()>> = empty_indices
        .par_iter()
        .map(|&i| write_entry(i, &decompressed_frames))
        .collect();
    for r in empty_results {
        r?;
    }
    for &i in &empty_indices {
        entry_written[i] = true;
    }

    for &i in &streamed_indices {
        stream_entry(&mut f, i)?;
        entry_written[i] = true;
    }

    for chunk in unique_frames_sorted.chunks(batch_size) {
        // --- Phase A: read compressed bytes sequentially ---
        let mut batch_compressed: Vec<((u8, u32), Vec<u8>)> = Vec::with_capacity(chunk.len());
        for &key in chunk {
            batch_compressed.push((key, read_frame(&mut f, key)?));
        }

        // --- Phase B: decompress batch in parallel ---
        let batch_decompressed = decompress_batch(&batch_compressed)?;
        for ((key, _), raw) in batch_compressed.iter().zip(batch_decompressed) {
            decompressed_frames.insert(*key, raw);
        }
        drop(batch_compressed);

        // --- Phase C: write every entry whose frames are now fully available ---
        let ready_indices: Vec<usize> = entry_written
            .iter()
            .enumerate()
            .filter(|&(i, &written)| {
                !written
                    && frames_needed[i]
                        .iter()
                        .all(|key| decompressed_frames.contains_key(key))
            })
            .map(|(i, _)| i)
            .collect();

        let write_results: Vec<anyhow::Result<()>> = ready_indices
            .par_iter()
            .map(|&i| write_entry(i, &decompressed_frames))
            .collect();

        for r in write_results {
            r?;
        }

        for &i in &ready_indices {
            entry_written[i] = true;
        }

        // --- Phase D: evict frames no longer needed by any unwritten entry ---
        for &i in &ready_indices {
            for key in &frames_needed[i] {
                if let Some(count) = frame_refcount.get_mut(key) {
                    *count -= 1;
                    if *count == 0 {
                        decompressed_frames.remove(key);
                    }
                }
            }
        }
    }

    bar_decomp.finish();
    bar_decode.finish();
    bar_write.finish();

    Ok(matched.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrestorable_mtime_warning_escapes_control_characters_in_the_path() {
        let warning = unrestorable_mtime_warning(Path::new("out/a\x1b[2J.txt"), i64::MAX);
        assert!(warning.contains("out/a\\u{1b}[2J.txt"), "{warning}");
        assert!(!warning.contains('\x1b'), "{warning:?}");
    }

    #[test]
    fn file_time_uses_floor_semantics_before_the_epoch() {
        let ft = file_time_from_unix_ms(-1500);
        assert_eq!((ft.unix_seconds(), ft.nanoseconds()), (-2, 500_000_000));
        let ft = file_time_from_unix_ms(-1);
        assert_eq!((ft.unix_seconds(), ft.nanoseconds()), (-1, 999_000_000));
        let ft = file_time_from_unix_ms(-2000);
        assert_eq!((ft.unix_seconds(), ft.nanoseconds()), (-2, 0));
        let ft = file_time_from_unix_ms(1_250);
        assert_eq!((ft.unix_seconds(), ft.nanoseconds()), (1, 250_000_000));
    }

    #[test]
    fn file_time_handles_the_extreme_stored_values_without_overflow() {
        for ms in [i64::MIN, i64::MAX] {
            let ft = file_time_from_unix_ms(ms);
            assert!(ft.nanoseconds() < 1_000_000_000);
        }
    }

    #[test]
    fn extreme_stored_mtimes_never_fail_the_restore() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("f.txt");
        std::fs::write(&f, b"x").unwrap();
        for ms in [i64::MIN, i64::MAX] {
            restore_mtime(&f, ms, true).unwrap();
        }
    }
}
