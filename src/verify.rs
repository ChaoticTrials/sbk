use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::checksum::hash;
use crate::classify::Group;
use crate::codec;
use crate::convert::load_frame_batch;
use crate::format::frame_dir::read_frame_dir;
use crate::format::header::read_header;
use crate::format::index::{check_raw_file_checksum, read_index, validate_entries};
use crate::solid::extractor::slice_from_frames;
use std::collections::HashMap;

/// Maximum allowed compressed frame size for verification (256 MiB).
/// Guards against OOM when allocating a frame buffer from an untrusted archive.
const MAX_FRAME_COMPRESSED_SIZE: u32 = 256 * 1024 * 1024;

/// Verify all frame checksums, the index checksum and the per-file checksum of
/// every `RAW` file in the archive.
/// Returns `Ok(true)` if everything passes, `Ok(false)` if any checksum fails.
///
/// Per-file checksums are only checked for `RAW` files (including files that fell
/// back to RAW): those are restored byte-identically. MCA, NBT and JSON files are
/// restored in a different (equivalent) form than the original, so the stored
/// checksum of the original cannot be compared. Checking them means decompressing
/// the RAW group, which is why this runs after the cheaper frame checks.
///
/// Frames are read sequentially in batches of `threads` and hashed in
/// parallel, so peak memory usage is bounded by one batch of compressed
/// frames rather than the whole archive.
pub fn verify(archive: &Path, threads: usize) -> anyhow::Result<bool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .ok();

    let mut f = File::open(archive)?;
    let header = read_header(&mut f)?;
    let codec = codec::from_algorithm(header.algorithm);

    f.seek(SeekFrom::Start(header.frame_dir_offset))?;
    let frame_dir = read_frame_dir(&mut f, header.frame_size_bytes)?;

    // Verify index checksum (read_index returns Err on mismatch).
    f.seek(SeekFrom::Start(header.index_offset))?;
    let entries = read_index(
        &mut f,
        &*codec,
        header.index_compressed_size,
        header.index_checksum,
    )?;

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

            // Phase B: hash the batch in parallel
            failed += bufs
                .par_iter()
                .filter(|(expected, buf)| hash(buf) != *expected)
                .count();
        }
    }

    if failed != 0 {
        return Ok(false);
    }

    // Per-file checksums of RAW files.
    validate_entries(&entries, &frame_dir, header.frame_size_bytes)?;
    let mut raw_entries: Vec<_> = entries
        .iter()
        .filter(|e| e.group_id == Group::Raw as u8)
        .collect();
    raw_entries.sort_by_key(|e| e.stream_offset);
    verify_raw_files(
        &mut f,
        &frame_dir,
        &*codec,
        header.frame_size_bytes,
        &raw_entries,
        batch_size,
    )
}

/// Decompress the RAW group once, in stream order, and compare every file with the
/// checksum stored in the index. Frames are loaded in batches and dropped as soon
/// as no later file needs them, so memory stays bounded by a few frames plus the
/// largest single file.
fn verify_raw_files(
    f: &mut File,
    frame_dir: &crate::format::frame_dir::FrameDir,
    codec: &dyn crate::codec::Codec,
    frame_size: u64,
    entries: &[&crate::format::index::IndexEntry],
    batch_size: usize,
) -> anyhow::Result<bool> {
    let raw_group = Group::Raw as u8;
    let frame_count = frame_dir.groups[raw_group as usize].len() as u32;
    let mut cache: HashMap<(u8, u32), Vec<u8>> = HashMap::new();
    let mut next_frame = 0u32; // first frame of the RAW group not loaded yet
    let mut all_ok = true;

    for (idx, e) in entries.iter().enumerate() {
        if e.stream_raw_size > 0 {
            let end_frame = ((e.stream_offset + e.stream_raw_size - 1) / frame_size) as u32;
            while next_frame <= end_frame {
                let batch_end = (next_frame + batch_size as u32).min(frame_count);
                let keys: Vec<(u8, u32)> =
                    (next_frame..batch_end).map(|fi| (raw_group, fi)).collect();
                load_frame_batch(f, frame_dir, codec, &keys, &mut cache)?;
                next_frame = batch_end;
            }
        }
        let bytes = slice_from_frames(
            &cache,
            raw_group,
            e.stream_offset,
            e.stream_raw_size,
            frame_size,
        )?;
        if check_raw_file_checksum(e, &bytes).is_err() {
            eprintln!("File checksum mismatch: {}", e.path);
            all_ok = false;
        }
        match entries.get(idx + 1) {
            Some(next) => {
                let keep_from = (next.stream_offset / frame_size) as u32;
                cache.retain(|&(_, fi), _| fi >= keep_from);
            }
            None => cache.clear(),
        }
    }
    Ok(all_ok)
}
