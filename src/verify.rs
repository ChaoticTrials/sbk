use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::checksum::hash;
use crate::codec;
use crate::convert::load_frame_batch;
use crate::entry_stream::{StreamRangeReader, is_streamed};
use crate::format::frame_dir::read_frame_dir;
use crate::format::header::{open_archive, validate_counts};
use crate::format::index::{
    IndexEntry, check_file_checksum, check_streamed_checksum, read_index, validate_entries,
};
use crate::solid::extractor::slice_from_frames;
use std::collections::HashMap;

/// Maximum allowed compressed frame size for verification (256 MiB).
/// Guards against OOM when allocating a frame buffer from an untrusted archive.
const MAX_FRAME_COMPRESSED_SIZE: u32 = 256 * 1024 * 1024;

/// Display names of the four file groups, indexed by group id.
const GROUP_NAMES: [&str; 4] = ["MCA", "NBT", "JSON", "RAW"];

/// Verify all frame checksums, the index checksum and the per-file checksum of
/// every file in the archive.
/// Returns `Ok(true)` if everything passes, `Ok(false)` if any checksum fails.
/// Every mismatching frame and file is reported on stderr as it is found.
///
/// `RAW` files are compared with the checksum of the original (they are restored
/// byte-identically); MCA, NBT and JSON files with the checksum of their
/// preprocessed stream. Archives of format version 1 do not store the latter, so
/// only their `RAW` files can be compared, but every frame an entry refers to is
/// still decompressed, so a frame that does not decompress to its declared size is
/// reported just as `extract` would. Doing this means decompressing the groups,
/// which is why it runs after the cheaper frame checks.
///
/// Frames are read sequentially in batches of `threads` and hashed in
/// parallel, so peak memory usage is bounded by one batch of compressed
/// frames rather than the whole archive.
pub fn verify(archive: &Path, threads: usize) -> anyhow::Result<bool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .ok();

    let (mut f, header) = open_archive(archive)?;
    let codec = codec::from_algorithm(header.algorithm);

    f.seek(SeekFrom::Start(header.frame_dir_offset))?;
    let frame_dir = read_frame_dir(&mut f, header.frame_size_bytes)?;

    // Verify index checksum (read_index returns Err on mismatch).
    f.seek(SeekFrom::Start(header.index_offset))?;
    let entries = read_index(
        &mut f,
        header.format_version,
        &*codec,
        header.index_compressed_size,
        header.index_raw_size,
        header.index_checksum,
    )?;
    validate_counts(&header, &frame_dir, &entries)?;

    // Verify frame checksums: read each batch sequentially, hash in parallel.
    // Reading all frames at once would consume O(total compressed size) of RAM;
    // batching keeps peak usage at O(threads × largest single frame).
    use rayon::prelude::*;

    let batch_size = threads.max(1);
    let mut failed = 0usize;

    for (g, group_frames) in frame_dir.groups.iter().enumerate() {
        for (chunk_idx, chunk) in group_frames.chunks(batch_size).enumerate() {
            // Phase A: sequential reads
            let mut bufs: Vec<(u32, Vec<u8>)> = Vec::with_capacity(chunk.len());
            for (j, entry) in chunk.iter().enumerate() {
                let fi = chunk_idx * batch_size + j;
                if entry.frame_compressed_sz > MAX_FRAME_COMPRESSED_SIZE {
                    return Err(anyhow::anyhow!(
                        "Frame {} in group {} has compressed size {} B which exceeds the \
                         {}-B safety limit; the archive may be corrupt",
                        fi,
                        g,
                        entry.frame_compressed_sz,
                        MAX_FRAME_COMPRESSED_SIZE,
                    ));
                }
                let mut buf = vec![0u8; entry.frame_compressed_sz as usize];
                f.seek(SeekFrom::Start(entry.frame_offset))?;
                f.read_exact(&mut buf)?;
                bufs.push((entry.frame_checksum, buf));
            }

            // Phase B: hash the batch in parallel. Results are collected in frame
            // order so the report is the same regardless of thread count.
            let mismatches: Vec<bool> = bufs
                .par_iter()
                .map(|(expected, buf)| hash(buf) != *expected)
                .collect();
            for (j, _) in mismatches.iter().enumerate().filter(|(_, bad)| **bad) {
                eprintln!(
                    "Frame checksum mismatch: group {} ({}), frame {}",
                    g,
                    GROUP_NAMES[g],
                    chunk_idx * batch_size + j
                );
                failed += 1;
            }
        }
    }

    if failed != 0 {
        return Ok(false);
    }

    // Per-file checksums.
    validate_entries(&entries, &frame_dir, header.frame_size_bytes)?;
    let mut ordered: Vec<_> = entries.iter().collect();
    ordered.sort_by_key(|e| (e.group_id, e.stream_offset));
    verify_file_checksums(
        &mut f,
        &frame_dir,
        &*codec,
        header.frame_size_bytes,
        &ordered,
        batch_size,
    )
}

/// Decompress the groups once, in stream order, and compare every entry's stream
/// with the checksum stored in the index, if it has one (see `check_file_checksum`).
/// Entries without a checksum still force their frames to be decompressed.
/// `entries` must be sorted by `(group_id, stream_offset)`. Frames are loaded in
/// batches and dropped as soon as no later entry needs them. A RAW entry larger
/// than one frame is hashed batch by batch without being held in memory, so
/// memory stays bounded by a few frames plus the preprocessed stream of the
/// largest MCA, NBT or JSON entry.
fn verify_file_checksums(
    f: &mut File,
    frame_dir: &crate::format::frame_dir::FrameDir,
    codec: &dyn crate::codec::Codec,
    frame_size: u64,
    entries: &[&crate::format::index::IndexEntry],
    batch_size: usize,
) -> anyhow::Result<bool> {
    let mut cache: HashMap<(u8, u32), Vec<u8>> = HashMap::new();
    // Per group: first frame not loaded yet.
    let mut next_frame = [0u32; 4];
    let mut all_ok = true;

    for (idx, e) in entries.iter().enumerate() {
        let g = e.group_id;
        let frame_count = frame_dir.groups[g as usize].len() as u32;
        let matches = if is_streamed(e, frame_size) {
            // The entry reads its own frames and leaves the loader where it was:
            // neighbors, including ones whose range overlaps this entry, load
            // the frames they need themselves.
            streamed_checksum_matches(f, frame_dir, codec, frame_size, e, batch_size)?
        } else {
            if e.stream_raw_size > 0 {
                let start_frame = (e.stream_offset / frame_size) as u32;
                let end_frame = ((e.stream_offset + e.stream_raw_size - 1) / frame_size) as u32;
                // Frames before this entry that no entry needs are never decompressed.
                next_frame[g as usize] = next_frame[g as usize].max(start_frame);
                while next_frame[g as usize] <= end_frame {
                    let start = next_frame[g as usize];
                    let batch_end = (start + batch_size as u32).min(frame_count);
                    let keys: Vec<(u8, u32)> = (start..batch_end).map(|fi| (g, fi)).collect();
                    load_frame_batch(f, frame_dir, codec, &keys, &mut cache)?;
                    next_frame[g as usize] = batch_end;
                }
            }
            let bytes =
                slice_from_frames(&cache, g, e.stream_offset, e.stream_raw_size, frame_size)?;
            check_file_checksum(e, &bytes).is_ok()
        };
        if !matches {
            eprintln!(
                "File checksum mismatch: {}",
                crate::display::escape_control_chars(&e.path)
            );
            all_ok = false;
        }
        match entries.get(idx + 1) {
            Some(next) => {
                let keep_from = (next.stream_offset / frame_size) as u32;
                cache.retain(|&(cg, fi), _| {
                    cg > next.group_id || (cg == next.group_id && fi >= keep_from)
                });
            }
            None => cache.clear(),
        }
    }
    Ok(all_ok)
}

/// Hashes `entry`'s stream one batch of frames at a time, without holding the
/// whole stream, and compares it with the entry's stored checksum.
fn streamed_checksum_matches(
    f: &mut File,
    frame_dir: &crate::format::frame_dir::FrameDir,
    codec: &dyn crate::codec::Codec,
    frame_size: u64,
    entry: &IndexEntry,
    batch_size: usize,
) -> anyhow::Result<bool> {
    let mut reader = StreamRangeReader::new(f, frame_dir, codec, entry, frame_size, batch_size);
    if let Err(error) = std::io::copy(&mut reader, &mut std::io::sink()) {
        return Err(reader.take_error().unwrap_or_else(|| error.into()));
    }
    Ok(check_streamed_checksum(entry, reader.checksum()).is_ok())
}
