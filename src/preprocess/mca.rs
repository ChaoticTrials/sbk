use std::io::{Read, Write};
use std::path::Path;

use flate2::read::MultiGzDecoder;
use flate2::write::ZlibEncoder;
use flate2::{Compression, Decompress, FlushDecompress, Status};
use rayon::prelude::*;

use crate::error::SbkError;
use crate::hilbert::xy_to_hilbert;

/// MCAP magic ("MCAP").
const MCAP_MAGIC: [u8; 4] = *b"MCAP";

/// First SBK `format_version` whose MCAP streams carry a timestamp in every chunk
/// record. Older archives have no timestamps (they restore as 0). The stream itself
/// does not say which layout it has; the archive header does.
pub const MCAP_TIMESTAMPS_SINCE: u8 = 2;

/// Magic bytes prefixing each block in Java's `LZ4BlockOutputStream` framing.
const LZ4_BLOCK_MAGIC: &[u8; 8] = b"LZ4Block";

/// Size of the per-block header: magic + token + compressed_len + decompressed_len + checksum.
const LZ4_BLOCK_HEADER_LEN: usize = 8 + 1 + 4 + 4 + 4;

/// A block's low token nibble is added to this to form its compression level, and the
/// block may declare at most `1 << level` decompressed bytes
/// (`LZ4BlockOutputStream.COMPRESSION_LEVEL_BASE`). The largest level, 10 + 15, is the
/// 32 MiB cap on a block.
const LZ4_BLOCK_COMPRESSION_LEVEL_BASE: u32 = 10;

/// Seed of the XXH32 block checksum lz4-java's `LZ4BlockOutputStream` writes by default
/// (`LZ4BlockOutputStream.DEFAULT_SEED`).
const LZ4_BLOCK_CHECKSUM_SEED: u32 = 0x9747_b28c;

/// lz4-java stores the block checksum through `StreamingXXHash32.asChecksum()`, which
/// keeps only the low 28 bits of the hash.
const LZ4_BLOCK_CHECKSUM_MASK: u32 = 0x0FFF_FFFF;

/// Decode a stream in Java `LZ4BlockOutputStream` framing (MCA chunk compression type 4,
/// vanilla Minecraft 24w04a+ with `region-file-compression: lz4`).
///
/// Each block: 8-byte magic "LZ4Block", 1-byte token (high nibble = compression method:
/// 0x10 raw, 0x20 LZ4-block-compressed; low nibble = compression level, which caps
/// decompressed_len at `1 << (10 + level)`), compressed_len u32 LE, decompressed_len u32
/// LE, checksum u32 LE, then compressed_len payload bytes. A block with both lengths 0 is
/// the end marker (valid method nibble, checksum 0); clean EOF after a complete block
/// also terminates the stream.
///
/// Like lz4-java's `LZ4BlockInputStream` (which Minecraft uses to read these chunks), a
/// block must use a known method nibble, must not have only one of its lengths zero,
/// must declare no more bytes than its level allows, and must decode to exactly
/// decompressed_len bytes whose masked XXH32 matches the stored checksum. A block that
/// fails any of these checks is corrupt; decoding it anyway would turn data Minecraft
/// rejects into a valid chunk on restore.
fn decompress_lz4_block_stream(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + LZ4_BLOCK_HEADER_LEN > data.len() {
            return Err(anyhow::anyhow!(
                "truncated LZ4Block header at offset {}",
                pos
            ));
        }
        if &data[pos..pos + 8] != LZ4_BLOCK_MAGIC {
            return Err(anyhow::anyhow!("bad LZ4Block magic at offset {}", pos));
        }
        let token = data[pos + 8];
        let compressed_len = u32::from_le_bytes([
            data[pos + 9],
            data[pos + 10],
            data[pos + 11],
            data[pos + 12],
        ]) as usize;
        let decompressed_len = u32::from_le_bytes([
            data[pos + 13],
            data[pos + 14],
            data[pos + 15],
            data[pos + 16],
        ]) as usize;
        let checksum = u32::from_le_bytes([
            data[pos + 17],
            data[pos + 18],
            data[pos + 19],
            data[pos + 20],
        ]);
        let block_offset = pos;
        pos += LZ4_BLOCK_HEADER_LEN;

        // LZ4BlockInputStream.refill() validates the method nibble of every block,
        // including the end marker, before it recognizes an empty block.
        if !matches!(token & 0xF0, 0x10 | 0x20) {
            return Err(anyhow::anyhow!(
                "unknown LZ4Block compression method 0x{:02x} at offset {}",
                token & 0xF0,
                block_offset
            ));
        }
        if compressed_len == 0 && decompressed_len == 0 {
            // The end marker carries no data, so its checksum field must be zero.
            if checksum != 0 {
                return Err(anyhow::anyhow!(
                    "LZ4Block end marker at offset {} has nonzero checksum 0x{:08x}",
                    block_offset,
                    checksum
                ));
            }
            break;
        }
        // LZ4BlockInputStream.refill() rejects a block that declares a length without a
        // payload, a payload without a length, or more bytes than its level allows.
        if (decompressed_len == 0) != (compressed_len == 0) {
            return Err(anyhow::anyhow!(
                "LZ4Block at offset {} declares {} compressed and {} decompressed bytes",
                block_offset,
                compressed_len,
                decompressed_len
            ));
        }
        let max_decompressed_len =
            1usize << (LZ4_BLOCK_COMPRESSION_LEVEL_BASE + u32::from(token & 0x0F));
        if decompressed_len > max_decompressed_len {
            return Err(anyhow::anyhow!(
                "LZ4Block declared decompressed length {} exceeds the {} bytes its level allows",
                decompressed_len,
                max_decompressed_len
            ));
        }
        if pos + compressed_len > data.len() {
            return Err(anyhow::anyhow!(
                "truncated LZ4Block payload at offset {}",
                pos
            ));
        }
        let payload = &data[pos..pos + compressed_len];
        pos += compressed_len;

        let block_start = out.len();
        match token & 0xF0 {
            0x10 => {
                if compressed_len != decompressed_len {
                    return Err(anyhow::anyhow!(
                        "LZ4Block raw block length mismatch ({} != {})",
                        compressed_len,
                        decompressed_len
                    ));
                }
                out.extend_from_slice(payload);
            }
            0x20 => {
                let block = lz4_flex::block::decompress(payload, decompressed_len)
                    .map_err(|e| anyhow::anyhow!("LZ4 block decompress error: {}", e))?;
                out.extend_from_slice(&block);
            }
            method => {
                return Err(anyhow::anyhow!(
                    "unknown LZ4Block compression method 0x{:02x}",
                    method
                ));
            }
        }
        let block = &out[block_start..];
        if block.len() != decompressed_len {
            return Err(anyhow::anyhow!(
                "LZ4Block at offset {} decoded to {} bytes, but its header declares {}",
                block_offset,
                block.len(),
                decompressed_len
            ));
        }
        let actual =
            xxhash_rust::xxh32::xxh32(block, LZ4_BLOCK_CHECKSUM_SEED) & LZ4_BLOCK_CHECKSUM_MASK;
        if actual != checksum {
            return Err(anyhow::anyhow!(
                "LZ4Block checksum mismatch at offset {} (stored 0x{:08x}, computed 0x{:08x})",
                block_offset,
                checksum,
                actual
            ));
        }
    }
    Ok(out)
}

/// Largest sector count a chunk can occupy: the location table stores it in one byte.
const MAX_CHUNK_SECTORS: usize = 255;
const SECTOR_SIZE: usize = 4096;

/// The timestamp table is the second sector of a region file (right after the
/// 4 KiB location table): 1024 big-endian u32 values, one per chunk slot.
const TIMESTAMP_TABLE_OFFSET: usize = SECTOR_SIZE;

/// Compress a chunk's NBT the way `reconstruct_mca_bytes` stores it (zlib level 6).
fn zlib_compress_chunk(nbt: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(6));
    enc.write_all(nbt)?;
    Ok(enc.finish()?)
}

/// Sectors needed for a chunk with `compressed_len` bytes of payload
/// (4-byte length + 1-byte compression type + payload).
fn sectors_for(compressed_len: usize) -> usize {
    (5 + compressed_len).div_ceil(SECTOR_SIZE)
}

/// Upper bound on zlib output size for `n` input bytes (the same shape as
/// zlib's `compressBound`, so it holds for any level).
fn zlib_worst_case(n: usize) -> usize {
    n + (n >> 12) + (n >> 14) + (n >> 25) + 13
}

/// Fail if `nbt` would not fit in 255 sectors once recompressed with zlib-6, as
/// `reconstruct_mca_bytes` does on restore. Without this check such a file would
/// be archived fine but could never be extracted.
fn ensure_recompressed_fits(x: u8, z: u8, nbt: &[u8]) -> anyhow::Result<()> {
    // Cheap path: even the worst case fits, so skip the extra compression.
    if sectors_for(zlib_worst_case(nbt.len())) <= MAX_CHUNK_SECTORS {
        return Ok(());
    }
    let sectors = sectors_for(zlib_compress_chunk(nbt)?.len());
    if sectors > MAX_CHUNK_SECTORS {
        return Err(anyhow::anyhow!(
            "chunk ({}, {}) would need {} sectors after recompression, exceeding the MCA limit of {}",
            x,
            z,
            sectors,
            MAX_CHUNK_SECTORS
        ));
    }
    Ok(())
}

/// Inflate a zlib stream (RFC 1950) and require that it reaches its end,
/// including the Adler-32 trailer. A stream that stops early is a torn chunk:
/// accepting its partial output would rebuild it as a valid stream of less data
/// instead of preserving the file verbatim through the RAW fallback. Bytes after
/// the stream end (sector padding) are ignored, as Minecraft does.
fn inflate_complete_zlib_stream(data: &[u8]) -> anyhow::Result<Vec<u8>> {
    const MIN_GROWTH: usize = 64 * 1024;
    let mut inflater = Decompress::new(true);
    let mut out: Vec<u8> = Vec::with_capacity(data.len().saturating_mul(4).max(MIN_GROWTH));
    loop {
        if out.len() == out.capacity() {
            out.reserve(out.capacity().max(MIN_GROWTH));
        }
        let consumed = inflater.total_in() as usize;
        let produced = inflater.total_out();
        let status =
            inflater.decompress_vec(&data[consumed..], &mut out, FlushDecompress::Finish)?;
        match status {
            Status::StreamEnd => return Ok(out),
            Status::Ok | Status::BufError => {
                let progressed =
                    inflater.total_in() as usize != consumed || inflater.total_out() != produced;
                if !progressed {
                    return Err(anyhow::anyhow!(
                        "zlib chunk ends before its stream end after {} compressed bytes",
                        consumed
                    ));
                }
            }
        }
    }
}

/// Decompress a single MCA chunk's data bytes given the compression type.
fn decompress_chunk(data: &[u8], ctype: u8) -> anyhow::Result<Vec<u8>> {
    match ctype {
        1 => {
            let mut out = Vec::new();
            MultiGzDecoder::new(data).read_to_end(&mut out)?;
            Ok(out)
        }
        2 => inflate_complete_zlib_stream(data),
        3 => Ok(data.to_vec()),
        4 => decompress_lz4_block_stream(data),
        t if t >= 128 => Err(anyhow::anyhow!(
            "MCA chunk compression type {} indicates an external .mcc chunk, which is not supported inline",
            t
        )),
        _ => Err(SbkError::UnknownChunkCompression(ctype).into()),
    }
}

/// Preprocess an MCA file: decompress all chunks, sort by Hilbert curve, write MCAP stream.
pub fn preprocess_mca(path: &Path) -> anyhow::Result<Vec<u8>> {
    preprocess_mca_from_bytes(&std::fs::read(path)?)
}

/// Same as `preprocess_mca` but operates on already-loaded bytes.
pub fn preprocess_mca_from_bytes(file_bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    if file_bytes.len() < 8192 {
        // Empty or truncated MCA — cannot be preprocessed losslessly; the caller
        // falls back to storing the original bytes verbatim (RAW group).
        return Err(anyhow::anyhow!(
            "MCA file too small ({} bytes, expected at least 8192)",
            file_bytes.len()
        ));
    }

    // Parse 1024 location table entries (bytes 0–4095)
    let mut occupied_slots: Vec<(usize, usize, usize)> = Vec::new(); // (slot_index, sector_offset, sector_count)
    for slot in 0..1024usize {
        let base = slot * 4;
        let entry = u32::from_be_bytes([
            file_bytes[base],
            file_bytes[base + 1],
            file_bytes[base + 2],
            file_bytes[base + 3],
        ]);
        if entry != 0 {
            let sector_offset = (entry >> 8) as usize;
            let sector_count = (entry & 0xFF) as usize;
            occupied_slots.push((slot, sector_offset, sector_count));
        }
    }

    // Parallel chunk decompression
    let chunks: Vec<(u8, u8, u32, Vec<u8>)> = occupied_slots
        .par_iter()
        .map(|&(slot, sector_offset, sector_count)| {
            let pos = sector_offset * 4096;
            if pos + 5 > file_bytes.len() {
                return Err(anyhow::anyhow!(
                    "MCA sector offset {} out of bounds",
                    sector_offset
                ));
            }
            let len = u32::from_be_bytes([
                file_bytes[pos],
                file_bytes[pos + 1],
                file_bytes[pos + 2],
                file_bytes[pos + 3],
            ]) as usize;
            if len == 0 {
                return Err(anyhow::anyhow!(
                    "MCA chunk length is 0 at sector {}",
                    sector_offset
                ));
            }
            // The chunk (4-byte length field + `len` bytes) must stay inside the
            // sectors the location table gives it. A longer claim means the file is
            // damaged: its data would run into the next chunk's sectors, and for
            // uncompressed chunks that foreign data would end up in this chunk's NBT.
            if 4 + len > sector_count * SECTOR_SIZE {
                return Err(anyhow::anyhow!(
                    "MCA chunk ({}, {}) length {} does not fit in its {} sector(s)",
                    slot % 32,
                    slot / 32,
                    len,
                    sector_count
                ));
            }
            let ctype = file_bytes[pos + 4];
            let end = pos + 4 + len;
            if end > file_bytes.len() {
                return Err(anyhow::anyhow!(
                    "MCA chunk data out of bounds at sector {}",
                    sector_offset
                ));
            }
            let data = &file_bytes[pos + 5..end];
            let nbt = decompress_chunk(data, ctype)?;
            let (x, z) = ((slot % 32) as u8, (slot / 32) as u8);
            ensure_recompressed_fits(x, z, &nbt)?;
            // Timestamp table: second 4 KiB sector, one big-endian u32 per slot.
            let ts_pos = TIMESTAMP_TABLE_OFFSET + slot * 4;
            let timestamp = u32::from_be_bytes([
                file_bytes[ts_pos],
                file_bytes[ts_pos + 1],
                file_bytes[ts_pos + 2],
                file_bytes[ts_pos + 3],
            ]);
            Ok((x, z, timestamp, nbt))
        })
        .collect::<anyhow::Result<_>>()?;

    // Sort by Hilbert curve index
    let mut chunks = chunks;
    chunks.sort_by_key(|(x, z, _, _)| xy_to_hilbert(*x as u32, *z as u32));

    // Serialize to MCAP (with timestamps, SBK format version >= 2)
    let mut out = Vec::new();
    out.extend_from_slice(&MCAP_MAGIC);
    out.extend_from_slice(&(chunks.len() as u16).to_le_bytes());
    for (local_x, local_z, timestamp, nbt) in &chunks {
        out.push(*local_x);
        out.push(*local_z);
        out.extend_from_slice(&timestamp.to_le_bytes());
        out.extend_from_slice(&(nbt.len() as u32).to_le_bytes());
        out.extend_from_slice(nbt);
    }

    Ok(out)
}

/// Reconstruct an MCA file from an MCAP byte stream, returning the raw bytes.
/// `format_version` is the SBK header version of the archive the stream came from:
/// it decides whether chunk records carry a timestamp (`MCAP_TIMESTAMPS_SINCE`).
pub fn reconstruct_mca_bytes(mcap: &[u8], format_version: u8) -> anyhow::Result<Vec<u8>> {
    if mcap.len() < 6 {
        return Err(SbkError::InvalidMcap("too short").into());
    }
    if mcap[0..4] != MCAP_MAGIC {
        return Err(SbkError::InvalidMcap("bad magic").into());
    }
    // Streams of pre-timestamp archives have no timestamp field per chunk.
    let has_timestamps = format_version >= MCAP_TIMESTAMPS_SINCE;
    let record_header_len = if has_timestamps { 10 } else { 6 };

    let chunk_count = u16::from_le_bytes([mcap[4], mcap[5]]) as usize;
    if chunk_count > 1024 {
        return Err(SbkError::InvalidMcap("chunk count exceeds 1024").into());
    }

    let mut seen_slots = [false; 1024];
    let mut raw_chunks: Vec<(u8, u8, u32, Vec<u8>)> = Vec::with_capacity(chunk_count);
    let mut pos = 6;
    for _ in 0..chunk_count {
        if pos + record_header_len > mcap.len() {
            return Err(SbkError::InvalidMcap("truncated chunk entry").into());
        }
        let local_x = mcap[pos];
        let local_z = mcap[pos + 1];
        if local_x > 31 || local_z > 31 {
            return Err(SbkError::InvalidMcap("chunk coordinates out of range").into());
        }
        let slot = (local_z as usize) * 32 + (local_x as usize);
        if seen_slots[slot] {
            return Err(SbkError::InvalidMcap("duplicate chunk coordinates").into());
        }
        seen_slots[slot] = true;
        let (timestamp, len_at) = if has_timestamps {
            (
                u32::from_le_bytes([mcap[pos + 2], mcap[pos + 3], mcap[pos + 4], mcap[pos + 5]]),
                pos + 6,
            )
        } else {
            (0, pos + 2)
        };
        let raw_len = u32::from_le_bytes([
            mcap[len_at],
            mcap[len_at + 1],
            mcap[len_at + 2],
            mcap[len_at + 3],
        ]) as usize;
        pos += record_header_len;
        if pos + raw_len > mcap.len() {
            return Err(SbkError::InvalidMcap("truncated nbt data").into());
        }
        let nbt = mcap[pos..pos + raw_len].to_vec();
        pos += raw_len;
        raw_chunks.push((local_x, local_z, timestamp, nbt));
    }

    let compressed: Vec<(u8, u8, u32, Vec<u8>)> = raw_chunks
        .par_iter()
        .map(|(x, z, timestamp, nbt)| Ok((*x, *z, *timestamp, zlib_compress_chunk(nbt)?)))
        .collect::<anyhow::Result<_>>()?;

    // (x, z, timestamp, first sector, sector count, compressed data)
    let mut sector_assignments: Vec<(u8, u8, u32, u32, usize, Vec<u8>)> = Vec::new();
    let mut current_sector: u32 = 2;

    for (x, z, timestamp, cdata) in &compressed {
        let required_sectors = sectors_for(cdata.len());
        if required_sectors > MAX_CHUNK_SECTORS {
            return Err(anyhow::anyhow!(
                "chunk ({}, {}) needs {} sectors, exceeding the MCA limit of 255",
                x,
                z,
                required_sectors
            ));
        }
        sector_assignments.push((
            *x,
            *z,
            *timestamp,
            current_sector,
            required_sectors,
            cdata.clone(),
        ));
        current_sector += required_sectors as u32;
    }

    let total_sectors = current_sector as usize;
    let mut file_data = vec![0u8; total_sectors * SECTOR_SIZE];

    for (x, z, timestamp, sector_offset, sector_count, _) in &sector_assignments {
        let slot = (*z as usize) * 32 + (*x as usize);
        let base = slot * 4;
        let entry = (*sector_offset << 8) | (*sector_count as u32);
        file_data[base..base + 4].copy_from_slice(&entry.to_be_bytes());
        let ts_base = TIMESTAMP_TABLE_OFFSET + slot * 4;
        file_data[ts_base..ts_base + 4].copy_from_slice(&timestamp.to_be_bytes());
    }

    for (_, _, _, sector_offset, _, cdata) in &sector_assignments {
        let pos = (*sector_offset as usize) * SECTOR_SIZE;
        let length = (cdata.len() + 1) as u32;
        file_data[pos..pos + 4].copy_from_slice(&length.to_be_bytes());
        file_data[pos + 4] = 2;
        file_data[pos + 5..pos + 5 + cdata.len()].copy_from_slice(cdata);
    }

    Ok(file_data)
}

/// Reconstruct an MCA file from an MCAP byte stream.
pub fn reconstruct_mca(mcap: &[u8], out_path: &Path, format_version: u8) -> anyhow::Result<()> {
    let file_data = reconstruct_mca_bytes(mcap, format_version)?;
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(out_path, &file_data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write as IoWrite;
    use tempfile::tempdir;

    fn make_synthetic_mca(chunks: &[(u8, u8, &[u8])]) -> Vec<u8> {
        let with_ts: Vec<(u8, u8, &[u8], u32)> =
            chunks.iter().map(|(x, z, d)| (*x, *z, *d, 0)).collect();
        make_synthetic_mca_with_timestamps(&with_ts)
    }

    /// Build a synthetic MCA file. Each chunk: (local_x, local_z, nbt_data, timestamp).
    fn make_synthetic_mca_with_timestamps(chunks: &[(u8, u8, &[u8], u32)]) -> Vec<u8> {
        let compressed: Vec<(u8, u8, Vec<u8>, u32)> = chunks
            .iter()
            .map(|(x, z, nbt, ts)| {
                let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(6));
                enc.write_all(nbt).unwrap();
                (*x, *z, enc.finish().unwrap(), *ts)
            })
            .collect();

        let mut current_sector: usize = 2;
        let mut placed: Vec<(usize, usize, Vec<u8>)> = Vec::new(); // (slot, sector, cdata)
        let mut entries: Vec<(usize, u32, usize, u32)> = Vec::new(); // (slot, sector, count, ts)
        for (x, z, cdata, ts) in &compressed {
            let slot = (*z as usize) * 32 + (*x as usize);
            let sectors = (5 + cdata.len()).div_ceil(4096);
            entries.push((slot, current_sector as u32, sectors, *ts));
            placed.push((slot, current_sector, cdata.clone()));
            current_sector += sectors;
        }

        let mut file = vec![0u8; current_sector * 4096];
        for (slot, sector, count, ts) in &entries {
            let entry = (*sector << 8) | (*count as u32);
            file[slot * 4..slot * 4 + 4].copy_from_slice(&entry.to_be_bytes());
            file[4096 + slot * 4..4096 + slot * 4 + 4].copy_from_slice(&ts.to_be_bytes());
        }
        for (_, sector, cdata) in &placed {
            let pos = sector * 4096;
            file[pos..pos + 4].copy_from_slice(&((cdata.len() + 1) as u32).to_be_bytes());
            file[pos + 4] = 2; // zlib
            file[pos + 5..pos + 5 + cdata.len()].copy_from_slice(cdata);
        }
        file
    }

    /// Read the timestamp table entry for a local chunk position.
    fn timestamp_at(mca: &[u8], x: u8, z: u8) -> u32 {
        let off = 4096 + ((z as usize) * 32 + x as usize) * 4;
        u32::from_be_bytes([mca[off], mca[off + 1], mca[off + 2], mca[off + 3]])
    }

    /// Build a synthetic MCA file with a single chunk at slot 0 using the given
    /// compression type byte and pre-encoded payload.
    fn make_mca_single_chunk_raw_payload(ctype: u8, payload: &[u8]) -> Vec<u8> {
        let total_len = 5 + payload.len();
        let required_sectors = total_len.div_ceil(4096);
        let mut file = vec![0u8; (2 + required_sectors) * 4096];

        // Location table entry for slot 0: sector 2
        let entry = (2u32 << 8) | (required_sectors as u32);
        file[0..4].copy_from_slice(&entry.to_be_bytes());

        // Chunk data at sector 2
        let pos = 2 * 4096;
        let length = (payload.len() + 1) as u32;
        file[pos..pos + 4].copy_from_slice(&length.to_be_bytes());
        file[pos + 4] = ctype;
        file[pos + 5..pos + 5 + payload.len()].copy_from_slice(payload);

        file
    }

    /// Checksum lz4-java's `LZ4BlockOutputStream` stores for a block's decoded bytes:
    /// XXH32 with seed `0x9747b28c`, masked to 28 bits by `StreamingXXHash32.asChecksum()`.
    fn lz4_java_checksum(decoded: &[u8]) -> u32 {
        xxhash_rust::xxh32::xxh32(decoded, 0x9747_b28c) & 0x0FFF_FFFF
    }

    /// Build a Java `LZ4BlockOutputStream`-framed block with explicit header fields.
    fn make_lz4_block_with_header(
        token: u8,
        payload: &[u8],
        decompressed_len: u32,
        checksum: u32,
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"LZ4Block");
        out.push(token);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&decompressed_len.to_le_bytes());
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Build a valid Java `LZ4BlockOutputStream`-framed block whose payload decodes to `decoded`.
    fn make_lz4_block(token: u8, payload: &[u8], decoded: &[u8]) -> Vec<u8> {
        make_lz4_block_with_header(
            token,
            payload,
            decoded.len() as u32,
            lz4_java_checksum(decoded),
        )
    }

    /// The end-of-stream block `LZ4BlockOutputStream.finish()` writes.
    fn lz4_end_marker() -> Vec<u8> {
        make_lz4_block_with_header(0x10, &[], 0, 0)
    }

    /// Decoded text of `LZ4_JAVA_SAMPLE`.
    const LZ4_JAVA_SAMPLE_TEXT: &[u8] =
        b"sbk lz4-java sample: sbk lz4-java sample: sbk lz4-java sample";

    /// `LZ4_JAVA_SAMPLE_TEXT` written by lz4-java 1.8.0's `new LZ4BlockOutputStream(out)`
    /// (the constructor Minecraft uses for region compression type 4): one LZ4-compressed
    /// block followed by the end marker.
    const LZ4_JAVA_SAMPLE: &[u8] = &[
        0x4c, 0x5a, 0x34, 0x42, 0x6c, 0x6f, 0x63, 0x6b, 0x26, 0x20, 0x00, 0x00, 0x00, 0x3d, 0x00,
        0x00, 0x00, 0x43, 0xf1, 0x58, 0x00, 0xff, 0x06, 0x73, 0x62, 0x6b, 0x20, 0x6c, 0x7a, 0x34,
        0x2d, 0x6a, 0x61, 0x76, 0x61, 0x20, 0x73, 0x61, 0x6d, 0x70, 0x6c, 0x65, 0x3a, 0x20, 0x15,
        0x00, 0x10, 0x50, 0x61, 0x6d, 0x70, 0x6c, 0x65, 0x4c, 0x5a, 0x34, 0x42, 0x6c, 0x6f, 0x63,
        0x6b, 0x16, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];

    /// Byte range of the first block's payload in `LZ4_JAVA_SAMPLE`: it follows the
    /// 21-byte header, whose compressed_len field is 32.
    const LZ4_JAVA_SAMPLE_PAYLOAD: std::ops::Range<usize> = 21..53;

    /// Parse an MCAP stream (with timestamps) into (local_x, local_z, nbt) tuples.
    fn parse_mcap(mcap: &[u8]) -> Vec<(u8, u8, Vec<u8>)> {
        parse_mcap_with_timestamps(mcap)
            .into_iter()
            .map(|(x, z, _, nbt)| (x, z, nbt))
            .collect()
    }

    /// Parse an MCAP stream (with timestamps) into (local_x, local_z, timestamp, nbt) tuples.
    fn parse_mcap_with_timestamps(mcap: &[u8]) -> Vec<(u8, u8, u32, Vec<u8>)> {
        assert_eq!(&mcap[0..4], b"MCAP");
        let count = u16::from_le_bytes([mcap[4], mcap[5]]) as usize;
        let mut chunks = Vec::new();
        let mut pos = 6;
        for _ in 0..count {
            let x = mcap[pos];
            let z = mcap[pos + 1];
            let ts =
                u32::from_le_bytes([mcap[pos + 2], mcap[pos + 3], mcap[pos + 4], mcap[pos + 5]]);
            let len =
                u32::from_le_bytes([mcap[pos + 6], mcap[pos + 7], mcap[pos + 8], mcap[pos + 9]])
                    as usize;
            pos += 10;
            chunks.push((x, z, ts, mcap[pos..pos + len].to_vec()));
            pos += len;
        }
        chunks
    }

    /// Build a legacy (format version 1) MCAP stream without timestamps from (local_x, local_z, nbt) tuples.
    fn make_mcap_v1(chunks: &[(u8, u8, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"MCAP");
        out.extend_from_slice(&(chunks.len() as u16).to_le_bytes());
        for (x, z, nbt) in chunks {
            out.push(*x);
            out.push(*z);
            out.extend_from_slice(&(nbt.len() as u32).to_le_bytes());
            out.extend_from_slice(nbt);
        }
        out
    }

    /// Build an MCAP stream with timestamps from (local_x, local_z, timestamp, nbt) tuples.
    fn make_mcap_v2(chunks: &[(u8, u8, u32, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"MCAP");
        out.extend_from_slice(&(chunks.len() as u16).to_le_bytes());
        for (x, z, ts, nbt) in chunks {
            out.push(*x);
            out.push(*z);
            out.extend_from_slice(&ts.to_le_bytes());
            out.extend_from_slice(&(nbt.len() as u32).to_le_bytes());
            out.extend_from_slice(nbt);
        }
        out
    }

    #[test]
    fn tiny_mca_inputs_error() {
        // Files smaller than the 8192-byte MCA header must be rejected so the
        // caller can fall back to lossless RAW storage.
        assert!(preprocess_mca_from_bytes(&[0u8; 100]).is_err());
        assert!(preprocess_mca_from_bytes(&[]).is_err());
    }

    #[test]
    fn lz4_chunk_round_trip() {
        let nbt = b"some nbt payload for the lz4 chunk test, repeated a bit to compress \
                    some nbt payload for the lz4 chunk test"
            .to_vec();
        let compressed = lz4_flex::block::compress(&nbt);
        let mut stream = make_lz4_block(0x20, &compressed, &nbt);
        stream.extend_from_slice(&lz4_end_marker());

        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        let mcap = preprocess_mca_from_bytes(&mca).unwrap();
        let chunks = parse_mcap(&mcap);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], (0, 0, nbt));
    }

    #[test]
    fn lz4_raw_method_block() {
        let nbt = b"uncompressed raw block payload".to_vec();
        // Token 0x10 = raw/uncompressed method, no end marker (clean EOF)
        let stream = make_lz4_block(0x10, &nbt, &nbt);

        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        let mcap = preprocess_mca_from_bytes(&mca).unwrap();
        let chunks = parse_mcap(&mcap);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0], (0, 0, nbt));
    }

    #[test]
    fn lz4_java_written_chunk_is_preprocessed() {
        let mca = make_mca_single_chunk_raw_payload(4, LZ4_JAVA_SAMPLE);
        let chunks = parse_mcap(&preprocess_mca_from_bytes(&mca).unwrap());
        assert_eq!(chunks, vec![(0, 0, LZ4_JAVA_SAMPLE_TEXT.to_vec())]);
    }

    #[test]
    fn lz4_block_with_flipped_payload_bit_is_rejected() {
        let mut stream = LZ4_JAVA_SAMPLE.to_vec();
        // The payload starts with a literal run, so flipping a bit in the first
        // literal still decodes to the declared length, just with a different byte.
        stream[LZ4_JAVA_SAMPLE_PAYLOAD.start + 2] ^= 0x01;
        let payload = &stream[LZ4_JAVA_SAMPLE_PAYLOAD];
        let decoded = lz4_flex::block::decompress(payload, LZ4_JAVA_SAMPLE_TEXT.len()).unwrap();
        assert_eq!(decoded.len(), LZ4_JAVA_SAMPLE_TEXT.len());
        assert_ne!(decoded, LZ4_JAVA_SAMPLE_TEXT);

        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn lz4_raw_block_with_wrong_checksum_is_rejected() {
        let nbt = b"uncompressed raw block payload".to_vec();
        let stream =
            make_lz4_block_with_header(0x10, &nbt, nbt.len() as u32, lz4_java_checksum(&nbt) ^ 1);
        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn lz4_block_decoding_to_fewer_bytes_than_declared_is_rejected() {
        let nbt = b"a block that decodes to fewer bytes than its header declares".to_vec();
        let compressed = lz4_flex::block::compress(&nbt);
        // Checksum over what the payload really decodes to, so only the length differs.
        let mut stream = make_lz4_block_with_header(
            0x20,
            &compressed,
            nbt.len() as u32 + 8,
            lz4_java_checksum(&nbt),
        );
        stream.extend_from_slice(&lz4_end_marker());
        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    /// A single LZ4-compressed block of `len` compressible bytes with the given token.
    fn lz4_block_of_len(token: u8, len: usize) -> Vec<u8> {
        let decoded: Vec<u8> = (0..len).map(|i| (i % 7) as u8).collect();
        let compressed = lz4_flex::block::compress(&decoded);
        let mut stream = make_lz4_block(token, &compressed, &decoded);
        stream.extend_from_slice(&lz4_end_marker());
        stream
    }

    #[test]
    fn lz4_block_larger_than_its_token_level_allows_is_rejected() {
        // Level nibble 4 allows 1 << 14 = 16384 bytes; lz4-java rejects a longer block.
        let stream = lz4_block_of_len(0x24, (1 << 14) + 1);
        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn lz4_block_lowered_level_nibble_of_a_default_block_is_rejected() {
        // lz4-java writes 0x26 for a block of up to 64 KiB; a flipped level nibble (0x24)
        // shrinks the limit below this 20000-byte block.
        let intact = lz4_block_of_len(0x26, 20_000);
        let mca = make_mca_single_chunk_raw_payload(4, &intact);
        assert!(preprocess_mca_from_bytes(&mca).is_ok());

        let mut flipped = intact;
        flipped[8] = 0x24;
        let mca = make_mca_single_chunk_raw_payload(4, &flipped);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn lz4_raw_block_larger_than_its_token_level_allows_is_rejected() {
        // Level nibble 0 allows 1 << 10 = 1024 bytes, for the raw method too.
        let nbt = vec![0x5au8; 1025];
        let stream = make_lz4_block(0x10, &nbt, &nbt);
        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn lz4_block_exactly_at_its_token_level_limit_is_accepted() {
        for (token, len) in [(0x24u8, 1usize << 14), (0x20, 1 << 10), (0x25, 1 << 15)] {
            let stream = lz4_block_of_len(token, len);
            let mca = make_mca_single_chunk_raw_payload(4, &stream);
            let chunks = parse_mcap(&preprocess_mca_from_bytes(&mca).unwrap());
            assert_eq!(chunks.len(), 1, "token 0x{token:02x}");
            assert_eq!(chunks[0].2.len(), len, "token 0x{token:02x}");
        }
    }

    #[test]
    fn lz4_block_declaring_zero_length_with_a_payload_is_rejected() {
        // lz4-java rejects originalLen == 0 with compressedLen != 0. The payload (a token
        // with no literals and no match) decodes to nothing, and the checksum is of the
        // empty input, so only this header check can reject the block.
        let stream = make_lz4_block_with_header(0x20, &[0x00], 0, lz4_java_checksum(&[]));
        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn lz4_block_declaring_a_length_without_a_payload_is_rejected() {
        // lz4-java rejects originalLen != 0 with compressedLen == 0.
        for token in [0x10u8, 0x26] {
            let stream = make_lz4_block_with_header(token, &[], 16, lz4_java_checksum(&[0; 16]));
            let mca = make_mca_single_chunk_raw_payload(4, &stream);
            assert!(
                preprocess_mca_from_bytes(&mca).is_err(),
                "token 0x{token:02x}"
            );
        }
    }

    /// A valid LZ4 block followed by the given end-marker block.
    fn lz4_stream_with_end_marker(end_marker: &[u8]) -> Vec<u8> {
        let nbt = b"lz4 end marker validation payload, lz4 end marker validation payload";
        let compressed = lz4_flex::block::compress(nbt);
        let mut stream = make_lz4_block(0x20, &compressed, nbt);
        stream.extend_from_slice(end_marker);
        stream
    }

    #[test]
    fn lz4_end_marker_with_unknown_method_is_rejected() {
        // lz4-java checks the method nibble before it recognizes the end marker.
        for token in [0x00u8, 0x30, 0x40, 0xF0] {
            let stream = lz4_stream_with_end_marker(&make_lz4_block_with_header(token, &[], 0, 0));
            let mca = make_mca_single_chunk_raw_payload(4, &stream);
            assert!(
                preprocess_mca_from_bytes(&mca).is_err(),
                "token 0x{token:02x}"
            );
        }
    }

    #[test]
    fn lz4_end_marker_with_nonzero_checksum_is_rejected() {
        // lz4-java throws "Stream is corrupted" for an empty block whose checksum is not 0.
        for checksum in [1u32, 0x0FFF_FFFF, 0x8000_0000] {
            let stream =
                lz4_stream_with_end_marker(&make_lz4_block_with_header(0x10, &[], 0, checksum));
            let mca = make_mca_single_chunk_raw_payload(4, &stream);
            assert!(
                preprocess_mca_from_bytes(&mca).is_err(),
                "checksum 0x{checksum:08x}"
            );
        }
    }

    #[test]
    fn lz4_end_marker_with_either_known_method_is_accepted() {
        // lz4-java accepts both known method nibbles and any level on the end marker.
        for token in [0x10u8, 0x20, 0x26, 0x2F] {
            let stream = lz4_stream_with_end_marker(&make_lz4_block_with_header(token, &[], 0, 0));
            let mca = make_mca_single_chunk_raw_payload(4, &stream);
            assert!(
                preprocess_mca_from_bytes(&mca).is_ok(),
                "token 0x{token:02x}"
            );
        }
    }

    #[test]
    fn lz4_bad_magic_errors() {
        let mut stream = make_lz4_block(0x20, &[1, 2, 3], &[1, 2, 3]);
        stream[0] = b'X'; // corrupt the magic
        let mca = make_mca_single_chunk_raw_payload(4, &stream);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    /// A complete zlib stream for `nbt`, as Minecraft writes chunk type 2.
    fn zlib_stream(nbt: &[u8]) -> Vec<u8> {
        zlib_compress_chunk(nbt).unwrap()
    }

    /// Incompressible-looking NBT-sized payload so a mid-stream cut loses real data.
    fn sample_chunk_nbt() -> Vec<u8> {
        (0..4000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect()
    }

    #[test]
    fn zlib_chunk_cut_mid_stream_is_rejected() {
        let stream = zlib_stream(&sample_chunk_nbt());
        let cut = &stream[..stream.len() / 2];
        let mca = make_mca_single_chunk_raw_payload(2, cut);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn zlib_chunk_missing_only_its_adler32_is_rejected() {
        let stream = zlib_stream(&sample_chunk_nbt());
        let cut = &stream[..stream.len() - 4];
        let mca = make_mca_single_chunk_raw_payload(2, cut);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn zlib_chunk_with_wrong_adler32_is_rejected() {
        let mut stream = zlib_stream(&sample_chunk_nbt());
        let last = stream.len() - 1;
        stream[last] ^= 0x01;
        let mca = make_mca_single_chunk_raw_payload(2, &stream);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn complete_zlib_chunk_is_accepted() {
        let nbt = sample_chunk_nbt();
        let mca = make_mca_single_chunk_raw_payload(2, &zlib_stream(&nbt));
        let chunks = parse_mcap(&preprocess_mca_from_bytes(&mca).unwrap());
        assert_eq!(chunks, vec![(0, 0, nbt)]);
    }

    #[test]
    fn zlib_chunk_with_trailing_sector_padding_is_accepted() {
        let nbt = sample_chunk_nbt();
        let mut payload = zlib_stream(&nbt);
        payload.extend_from_slice(&[0u8; 16]);
        let mca = make_mca_single_chunk_raw_payload(2, &payload);
        let chunks = parse_mcap(&preprocess_mca_from_bytes(&mca).unwrap());
        assert_eq!(chunks, vec![(0, 0, nbt)]);
    }

    #[test]
    fn external_mcc_chunk_type_errors() {
        // High bit set (128 | 2 = 130) marks an external .mcc chunk
        let mca = make_mca_single_chunk_raw_payload(130, b"x");
        let err = preprocess_mca_from_bytes(&mca).unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("mcc") || msg.contains("external"),
            "unexpected error message: {msg}"
        );
    }

    #[test]
    fn reconstruct_rejects_out_of_range_coords() {
        let mcap = make_mcap_v1(&[(40, 0, b"nbt")]);
        assert!(reconstruct_mca_bytes(&mcap, 1).is_err());

        let mcap = make_mcap_v1(&[(0, 32, b"nbt")]);
        assert!(reconstruct_mca_bytes(&mcap, 1).is_err());
    }

    #[test]
    fn reconstruct_rejects_duplicate_slots() {
        let mcap = make_mcap_v1(&[(3, 7, b"first"), (3, 7, b"second")]);
        assert!(reconstruct_mca_bytes(&mcap, 1).is_err());
    }

    #[test]
    fn reconstruct_rejects_excessive_chunk_count() {
        let mut out = Vec::new();
        out.extend_from_slice(b"MCAP");
        out.extend_from_slice(&1025u16.to_le_bytes());
        assert!(reconstruct_mca_bytes(&out, 2).is_err());
    }

    #[test]
    fn reconstruct_rejects_chunk_over_255_sectors() {
        // ~2 MiB of incompressible (PRNG) data: zlib-6 output stays near 2 MiB,
        // which needs > 255 sectors and must be rejected instead of silently
        // overflowing the location-table sector count.
        let mut state = 0x12345678u32;
        let mut nbt = Vec::with_capacity(2 * 1024 * 1024);
        for _ in 0..(2 * 1024 * 1024 / 4) {
            // xorshift32
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            nbt.extend_from_slice(&state.to_le_bytes());
        }
        let mcap = make_mcap_v1(&[(0, 0, &nbt)]);
        assert!(reconstruct_mca_bytes(&mcap, 1).is_err());
    }

    #[test]
    fn preprocess_rejects_chunk_that_would_exceed_255_sectors_after_recompression() {
        // A stored (type 3) chunk of 1,044,450 incompressible bytes fits in 255
        // sectors, but zlib-6 adds framing overhead that pushes it to 256. The
        // preprocessor must refuse it so the caller stores the file RAW instead of
        // producing an archive that cannot be restored.
        let mut state = 0x9E3779B9u32;
        let mut nbt = Vec::with_capacity(1_044_450);
        for _ in 0..1_044_450 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            nbt.push((state >> 24) as u8);
        }
        let mca = make_mca_single_chunk_raw_payload(3, &nbt);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn preprocess_accepts_large_but_compressible_chunk() {
        // 2 MiB of raw NBT that zlib shrinks far below the limit must still be accepted.
        let nbt = vec![7u8; 2 * 1024 * 1024];
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::new(6));
        enc.write_all(&nbt).unwrap();
        let mca = make_mca_single_chunk_raw_payload(2, &enc.finish().unwrap());
        assert!(preprocess_mca_from_bytes(&mca).is_ok());
    }

    #[test]
    fn preprocess_writes_v2_stream_with_timestamps() {
        let mca = make_synthetic_mca_with_timestamps(&[
            (0, 0, b"aaa", 1_700_000_000),
            (3, 2, b"bbb", 1_700_000_123),
        ]);
        let chunks = parse_mcap_with_timestamps(&preprocess_mca_from_bytes(&mca).unwrap());
        let ts_of = |x, z| chunks.iter().find(|c| c.0 == x && c.1 == z).unwrap().2;
        assert_eq!(ts_of(0, 0), 1_700_000_000);
        assert_eq!(ts_of(3, 2), 1_700_000_123);
    }

    #[test]
    fn timestamps_round_trip() {
        let mca = make_synthetic_mca_with_timestamps(&[
            (0, 0, b"first", 1_700_000_000),
            (31, 31, b"last", 0xFFFF_FFFF), // largest value must survive (no signed casts)
            (7, 9, b"zero", 0),
            (1, 0, b"other", 42),
        ]);
        let restored = reconstruct_mca_bytes(&preprocess_mca_from_bytes(&mca).unwrap(), 2).unwrap();
        assert_eq!(timestamp_at(&restored, 0, 0), 1_700_000_000);
        assert_eq!(timestamp_at(&restored, 31, 31), 0xFFFF_FFFF);
        assert_eq!(timestamp_at(&restored, 7, 9), 0);
        assert_eq!(timestamp_at(&restored, 1, 0), 42);
        // Slots without a chunk stay zero.
        assert_eq!(timestamp_at(&restored, 2, 2), 0);
        // The whole timestamp table is exactly 4 KiB of the restored file.
        assert!(restored.len() >= 8192);
    }

    #[test]
    fn reconstruct_writes_timestamps_from_v2_stream() {
        let mcap = make_mcap_v2(&[(4, 5, 0xDEAD_BEEF, b"nbt"), (6, 7, 1, b"nbt2")]);
        let restored = reconstruct_mca_bytes(&mcap, 2).unwrap();
        assert_eq!(timestamp_at(&restored, 4, 5), 0xDEAD_BEEF);
        assert_eq!(timestamp_at(&restored, 6, 7), 1);
    }

    #[test]
    fn reconstruct_reads_legacy_v1_stream_with_zero_timestamps() {
        // Streams of format-version-1 archives have no per-chunk timestamp field.
        // They must keep restoring.
        let mcap = make_mcap_v1(&[(0, 0, b"old chunk"), (2, 1, b"other old chunk")]);
        let restored = reconstruct_mca_bytes(&mcap, 1).unwrap();
        assert_eq!(timestamp_at(&restored, 0, 0), 0);
        assert_eq!(timestamp_at(&restored, 2, 1), 0);
        let again = parse_mcap(&preprocess_mca_from_bytes(&restored).unwrap());
        assert_eq!(again.len(), 2);
        assert!(again.contains(&(0, 0, b"old chunk".to_vec())));
        assert!(again.contains(&(2, 1, b"other old chunk".to_vec())));
    }

    #[test]
    fn reconstruct_rejects_truncated_v2_timestamp() {
        let mut mcap = Vec::new();
        mcap.extend_from_slice(b"MCAP");
        mcap.extend_from_slice(&1u16.to_le_bytes());
        mcap.extend_from_slice(&[0, 0, 1, 2]); // x, z, then only 2 of 4 timestamp bytes
        assert!(reconstruct_mca_bytes(&mcap, 2).is_err());
    }

    #[test]
    fn reconstruct_rejects_unknown_magic() {
        let mut mcap = make_mcap_v2(&[(0, 0, 1, b"nbt")]);
        mcap[3] = b'9'; // "MCA9"
        assert!(reconstruct_mca_bytes(&mcap, 2).is_err());
    }

    /// Two single-sector zlib chunks at slots (0,0) and (1,0); sectors 2 and 3.
    fn two_small_chunks() -> Vec<u8> {
        make_synthetic_mca(&[(0, 0, b"first chunk nbt"), (1, 0, b"second chunk nbt")])
    }

    /// Overwrite the 4-byte length field of the chunk stored at `sector`.
    fn set_chunk_length(mca: &mut [u8], sector: usize, length: u32) {
        let pos = sector * 4096;
        mca[pos..pos + 4].copy_from_slice(&length.to_be_bytes());
    }

    #[test]
    fn chunk_length_reaching_into_next_sector_is_rejected() {
        // Chunk (0,0) owns sector 2 only, but its length field claims 100 more
        // bytes, i.e. it runs into chunk (1,0)'s sector. The data stays inside the
        // file, so only a check against the sector count catches it.
        let mut mca = two_small_chunks();
        set_chunk_length(&mut mca, 2, 4096 - 4 + 100);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn uncompressed_chunk_overrunning_its_sectors_is_rejected() {
        // For type 3 the overrun would be stored as part of this chunk's NBT,
        // silently mixing in the neighbour's bytes. Turn chunk (0,0) into an
        // uncompressed chunk; chunk (1,0) stays in the next sector.
        let mut mca = two_small_chunks();
        mca[2 * 4096 + 4] = 3; // compression type: none
        // 4 + 4000 bytes still fit in the one sector it owns: accepted (padding
        // is simply part of the claimed length).
        set_chunk_length(&mut mca, 2, 4000);
        assert!(preprocess_mca_from_bytes(&mca).is_ok());
        // 4 + 5000 bytes spill into the neighbour's sector: rejected.
        set_chunk_length(&mut mca, 2, 5000);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn chunk_exactly_filling_its_sector_is_accepted() {
        // 4 (length) + 4092 (type byte + payload) = 4096: the largest valid chunk
        // in a single sector.
        let payload = vec![0x11u8; 4091];
        let mca = make_mca_single_chunk_raw_payload(3, &payload);
        let chunks = parse_mcap(&preprocess_mca_from_bytes(&mca).unwrap());
        assert_eq!(chunks, vec![(0, 0, payload)]);
    }

    #[test]
    fn chunk_one_byte_over_its_sector_is_rejected() {
        // Same chunk, length field one larger than the sector can hold.
        let payload = vec![0x11u8; 4091];
        let mut mca = make_mca_single_chunk_raw_payload(3, &payload);
        // Keep the file big enough that the data would still be "in bounds".
        mca.extend_from_slice(&[0u8; 4096]);
        set_chunk_length(&mut mca, 2, 4093);
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn location_entry_with_zero_sector_count_is_rejected() {
        // Offset set but sector count 0: the chunk owns no sectors at all.
        let mut mca = two_small_chunks();
        let entry = u32::from_be_bytes(mca[0..4].try_into().unwrap()) & !0xFF;
        mca[0..4].copy_from_slice(&entry.to_be_bytes());
        assert!(preprocess_mca_from_bytes(&mca).is_err());
    }

    #[test]
    fn well_formed_multi_sector_chunks_are_accepted() {
        // A chunk whose data needs several sectors, followed by a small one.
        let big: Vec<u8> = (0..20_000u32).flat_map(|i| i.to_le_bytes()).collect();
        let mca = make_synthetic_mca(&[(0, 0, &big), (1, 0, b"small")]);
        let chunks = parse_mcap(&preprocess_mca_from_bytes(&mca).unwrap());
        assert_eq!(chunks.len(), 2);
    }

    #[test]
    fn mca_round_trip_5_chunks() {
        let dir = tempdir().unwrap();
        let in_path = dir.path().join("r.0.0.mca");
        let out_path = dir.path().join("r.0.0_out.mca");

        let chunks: Vec<(u8, u8, Vec<u8>)> = vec![
            (0, 0, b"nbt_data_0".to_vec()),
            (1, 0, b"nbt_data_1".to_vec()),
            (2, 0, b"nbt_data_2".to_vec()),
            (0, 1, b"nbt_data_3".to_vec()),
            (1, 1, b"nbt_data_4".to_vec()),
        ];

        let refs: Vec<(u8, u8, &[u8])> = chunks
            .iter()
            .map(|(x, z, d)| (*x, *z, d.as_slice()))
            .collect();

        let mca_bytes = make_synthetic_mca(&refs);
        std::fs::write(&in_path, &mca_bytes).unwrap();

        let mcap = preprocess_mca(&in_path).unwrap();
        reconstruct_mca(&mcap, &out_path, 2).unwrap();

        // Verify: re-preprocess the output and check we get the same data
        let mcap2 = preprocess_mca(&out_path).unwrap();

        // Both should have same chunk count
        let count1 = u16::from_le_bytes([mcap[4], mcap[5]]);
        let count2 = u16::from_le_bytes([mcap2[4], mcap2[5]]);
        assert_eq!(count1, count2);
        assert_eq!(count1, 5);
    }
}
