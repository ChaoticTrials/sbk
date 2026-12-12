use std::collections::HashMap;
use std::ops::Range;

/// Returns the `stream_raw_size` bytes at `stream_offset` of a group's stream,
/// joined from the decompressed `frames`. Errors if a frame is missing or any
/// frame in the range is shorter than the stream layout requires.
pub fn slice_from_frames(
    frames: &HashMap<(u8, u32), Vec<u8>>,
    group_id: u8,
    stream_offset: u64,
    stream_raw_size: u64,
    frame_size: u64,
) -> anyhow::Result<Vec<u8>> {
    if stream_raw_size == 0 {
        return Ok(Vec::new());
    }
    let (start_frame, end_frame) = frame_span(stream_offset, stream_raw_size, frame_size);
    let mut result = Vec::with_capacity(stream_raw_size as usize);
    for fi in start_frame..=end_frame {
        let frame = frames
            .get(&(group_id, fi))
            .ok_or_else(|| anyhow::anyhow!("missing frame ({},{})", group_id, fi))?;
        let range = frame_slice_bounds(
            group_id,
            fi,
            (start_frame, end_frame),
            stream_offset,
            stream_raw_size,
            frame_size,
            frame.len(),
        )?;
        result.extend_from_slice(&frame[range]);
    }
    // A frame before the last one that is shorter than `frame_size` leaves the
    // slice short without tripping the per-frame bounds above.
    if result.len() as u64 != stream_raw_size {
        return Err(incomplete_stream_error(
            group_id,
            stream_offset,
            stream_raw_size,
            result.len() as u64,
        ));
    }
    Ok(result)
}

/// The error for a stream range whose frames held fewer bytes than the range needs.
pub fn incomplete_stream_error(
    group_id: u8,
    stream_offset: u64,
    stream_raw_size: u64,
    available: u64,
) -> anyhow::Error {
    anyhow::anyhow!(
        "stream in group {} at offset {} is incomplete: expected {} bytes, frames hold {}",
        group_id,
        stream_offset,
        stream_raw_size,
        available
    )
}

/// The first and last frame index covered by a non-empty stream range.
pub fn frame_span(stream_offset: u64, stream_raw_size: u64, frame_size: u64) -> (u32, u32) {
    (
        (stream_offset / frame_size) as u32,
        ((stream_offset + stream_raw_size - 1) / frame_size) as u32,
    )
}

/// The bytes of frame `fi` (of `frame_len` bytes) that belong to the stream range
/// `stream_offset .. stream_offset + stream_raw_size`, where `span` is the range's
/// [`frame_span`]. Errors if the frame is shorter than the range needs.
pub fn frame_slice_bounds(
    group_id: u8,
    fi: u32,
    span: (u32, u32),
    stream_offset: u64,
    stream_raw_size: u64,
    frame_size: u64,
    frame_len: usize,
) -> anyhow::Result<Range<usize>> {
    let (start_frame, end_frame) = span;
    let frame_start = fi as u64 * frame_size;
    let s = if fi == start_frame {
        (stream_offset - frame_start) as usize
    } else {
        0
    };
    let e = if fi == end_frame {
        ((stream_offset + stream_raw_size) - frame_start) as usize
    } else {
        frame_len
    };
    if s > frame_len || e > frame_len || s > e {
        return Err(anyhow::anyhow!(
            "frame ({},{}) is shorter than expected: need bytes {}..{}, frame has {}",
            group_id,
            fi,
            s,
            e,
            frame_len
        ));
    }
    Ok(s..e)
}
