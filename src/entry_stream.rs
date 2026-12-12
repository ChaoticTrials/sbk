//! Reading one entry's stream out of the archive a batch of frames at a time.
//!
//! A RAW entry larger than one frame is never held in memory by `extract`,
//! `verify` or `convert`: its frames are read, checksum-verified and decompressed
//! in batches, handed on, and dropped, so memory depends on the batch size and not
//! on the size of the entry.

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::Read;
use std::ops::Range;

use crate::checksum::Hasher;
use crate::classify::Group;
use crate::codec::Codec;
use crate::convert::load_frame_batch;
use crate::format::frame_dir::FrameDir;
use crate::format::index::IndexEntry;
use crate::solid::extractor::{frame_slice_bounds, frame_span, incomplete_stream_error};

/// Whether `entry` is processed frame by frame instead of being held in memory:
/// a RAW entry larger than one frame. Entries of the other groups are rebuilt
/// from their whole preprocessed stream.
pub(crate) fn is_streamed(entry: &IndexEntry, frame_size: u64) -> bool {
    entry.group_id == Group::Raw as u8 && entry.stream_raw_size > frame_size
}

/// A [`Read`] over the bytes of one non-empty stream range, loading `batch_size`
/// frames at a time. Every byte handed out is also fed to an xxHash32 that
/// [`StreamRangeReader::checksum`] reports once the stream is read to its end.
///
/// Reaching the end of the frames with fewer bytes than the range needs is an
/// error, so a short stream is never mistaken for a complete one.
pub(crate) struct StreamRangeReader<'a> {
    file: &'a mut File,
    frame_dir: &'a FrameDir,
    codec: &'a dyn Codec,
    group_id: u8,
    stream_offset: u64,
    stream_raw_size: u64,
    frame_size: u64,
    batch_size: usize,
    span: (u32, u32),
    /// Next frame index to load, as a `u64` so one past the last frame fits.
    next_frame: u64,
    /// Decompressed frames of the current batch with the part of each that
    /// belongs to the range, in stream order.
    ready: VecDeque<(Vec<u8>, Range<usize>)>,
    /// How much of the front frame's range has been handed out.
    consumed: usize,
    delivered: u64,
    hasher: Hasher,
    error: Option<anyhow::Error>,
}

impl<'a> StreamRangeReader<'a> {
    /// `entry` must have a non-zero `stream_raw_size` and a range inside the
    /// group's frames, as `validate_entries` guarantees.
    pub(crate) fn new(
        file: &'a mut File,
        frame_dir: &'a FrameDir,
        codec: &'a dyn Codec,
        entry: &IndexEntry,
        frame_size: u64,
        batch_size: usize,
    ) -> Self {
        let span = frame_span(entry.stream_offset, entry.stream_raw_size, frame_size);
        Self {
            file,
            frame_dir,
            codec,
            group_id: entry.group_id,
            stream_offset: entry.stream_offset,
            stream_raw_size: entry.stream_raw_size,
            frame_size,
            batch_size: batch_size.max(1),
            span,
            next_frame: u64::from(span.0),
            ready: VecDeque::new(),
            consumed: 0,
            delivered: 0,
            hasher: Hasher::new(),
            error: None,
        }
    }

    /// xxHash32 of the bytes read so far.
    pub(crate) fn checksum(&self) -> u32 {
        self.hasher.finish()
    }

    /// The error that made a read fail, with its original type. A `Read` can only
    /// return an `io::Error`, so the caller takes the real one from here.
    pub(crate) fn take_error(&mut self) -> Option<anyhow::Error> {
        self.error.take()
    }

    fn fail(&mut self, error: anyhow::Error) -> std::io::Error {
        let message = format!("{error:#}");
        self.error = Some(error);
        std::io::Error::other(message)
    }

    /// Loads the next batch of frames, or returns `Ok(false)` at the end of the range.
    fn load_next_batch(&mut self) -> anyhow::Result<bool> {
        let last = u64::from(self.span.1);
        if self.next_frame > last {
            if self.delivered != self.stream_raw_size {
                return Err(incomplete_stream_error(
                    self.group_id,
                    self.stream_offset,
                    self.stream_raw_size,
                    self.delivered,
                ));
            }
            return Ok(false);
        }
        let end = (self.next_frame + self.batch_size as u64 - 1).min(last);
        let indices: Vec<u32> = (self.next_frame as u32..=end as u32).collect();
        let keys: Vec<(u8, u32)> = indices.iter().map(|&fi| (self.group_id, fi)).collect();
        let mut loaded: HashMap<(u8, u32), Vec<u8>> = HashMap::with_capacity(keys.len());
        load_frame_batch(self.file, self.frame_dir, self.codec, &keys, &mut loaded)?;
        for (fi, key) in indices.into_iter().zip(keys) {
            let raw = loaded
                .remove(&key)
                .ok_or_else(|| anyhow::anyhow!("missing frame ({},{})", key.0, key.1))?;
            let range = frame_slice_bounds(
                self.group_id,
                fi,
                self.span,
                self.stream_offset,
                self.stream_raw_size,
                self.frame_size,
                raw.len(),
            )?;
            self.ready.push_back((raw, range));
        }
        self.next_frame = end + 1;
        Ok(true)
    }
}

impl Read for StreamRangeReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.error.is_some() {
            return Err(std::io::Error::other("the entry stream already failed"));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some((raw, range)) = self.ready.front() {
                let remaining = &raw[range.clone()][self.consumed..];
                if remaining.is_empty() {
                    self.ready.pop_front();
                    self.consumed = 0;
                    continue;
                }
                let n = remaining.len().min(buf.len());
                buf[..n].copy_from_slice(&remaining[..n]);
                self.hasher.update(&buf[..n]);
                self.consumed += n;
                self.delivered += n as u64;
                return Ok(n);
            }
            match self.load_next_batch() {
                Ok(true) => {}
                Ok(false) => return Ok(0),
                Err(e) => return Err(self.fail(e)),
            }
        }
    }
}
