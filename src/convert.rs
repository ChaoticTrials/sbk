use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Context;

use crate::checksum::hash;
use crate::classify::Group;
use crate::codec;
use crate::display::{escape_control_chars, escape_path};
use crate::entry_stream::{StreamRangeReader, is_streamed};
use crate::error::SbkError;
use crate::format::frame_dir::read_frame_dir;
use crate::format::header::{open_archive, validate_counts};
use crate::format::index::{
    IndexEntry, check_file_checksum, check_streamed_checksum, read_index, validate_entries,
    validate_entry_path,
};
use crate::part_file::{PartFile, resolve_symlinks};
use crate::preprocess::{mca::reconstruct_mca_bytes, nbt::reconstruct_nbt_bytes};
use crate::solid::extractor::slice_from_frames;

/// The target archive format for `sbk convert`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConvertFormat {
    Sbk,
    Zip,
    TarGz,
    TarXz,
}

impl ConvertFormat {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "sbk" => Some(Self::Sbk),
            "zip" => Some(Self::Zip),
            "tar.gz" => Some(Self::TarGz),
            "tar.xz" => Some(Self::TarXz),
            _ => None,
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Sbk => ".sbk",
            Self::Zip => ".zip",
            Self::TarGz => ".tar.gz",
            Self::TarXz => ".tar.xz",
        }
    }
}

/// Detect the archive format from a file path's extension.
/// Returns `None` if the format is unrecognised.
pub fn detect_format(path: &Path) -> Option<ConvertFormat> {
    let name = path.file_name()?.to_str()?;
    if name.ends_with(".sbk") {
        Some(ConvertFormat::Sbk)
    } else if name.ends_with(".tar.gz") {
        Some(ConvertFormat::TarGz)
    } else if name.ends_with(".tar.xz") {
        Some(ConvertFormat::TarXz)
    } else if name.ends_with(".zip") {
        Some(ConvertFormat::Zip)
    } else {
        None
    }
}

/// Convert a zip/tar.gz/tar.xz archive to an SBK archive.
///
/// The input archive is extracted into a temporary directory next to the
/// output, so the conversion needs free space only on the drive that receives
/// the archive, then compressed with `sbk compress`. The directory is removed
/// when the conversion ends, whether it succeeds or fails. Returns the number
/// of files written (always 0, cosmetic).
pub fn convert_to_sbk(
    archive: &Path,
    output: &Path,
    from_format: ConvertFormat,
    threads: usize,
    level: u32,
    algorithm: crate::format::header::Algorithm,
) -> anyhow::Result<u64> {
    let temp_dir = create_staging_dir(output)?;

    match from_format {
        ConvertFormat::Zip => {
            let file = File::open(archive)
                .with_context(|| format!("failed to open '{}'", archive.display()))?;
            let mut zip_archive = zip::ZipArchive::new(file)
                .with_context(|| format!("failed to read ZIP '{}'", archive.display()))?;
            for i in 0..zip_archive.len() {
                let mut entry = zip_archive.by_index(i)?;
                if entry.is_dir() {
                    continue;
                }
                // Zip-slip guard: `enclosed_name()` rejects absolute paths and
                // `..` components that would escape the extraction directory.
                let rel_path = entry.enclosed_name().ok_or_else(|| {
                    anyhow::anyhow!(
                        "zip entry has unsafe path: '{}'",
                        escape_control_chars(entry.name())
                    )
                })?;
                let out_path = temp_dir.path().join(rel_path);
                if let Some(parent) = out_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out_file = File::create(&out_path)
                    .with_context(|| format!("failed to create '{}'", escape_path(&out_path)))?;
                std::io::copy(&mut entry, &mut out_file)?;
                drop(out_file);
                // Restore the entry's mtime so it survives into the SBK
                // index. Entries without any usable time keep the extraction
                // time.
                if let Some(secs) = zip_entry_unix_seconds(&entry) {
                    let ft = filetime::FileTime::from_unix_time(secs, 0);
                    filetime::set_file_mtime(&out_path, ft).with_context(|| {
                        format!("failed to set mtime on '{}'", escape_path(&out_path))
                    })?;
                }
            }
        }
        ConvertFormat::TarGz => {
            let file = File::open(archive)
                .with_context(|| format!("failed to open '{}'", archive.display()))?;
            // A gzip file may consist of several concatenated members
            // (RFC 1952, section 2.2). `GzDecoder` stops after the first one,
            // and the tar reader would then end cleanly at an entry boundary
            // and drop every entry stored in later members.
            let decoder = flate2::read::MultiGzDecoder::new(file);
            unpack_tar_strict(tar::Archive::new(decoder), temp_dir.path())
                .with_context(|| format!("failed to unpack tar.gz '{}'", archive.display()))?;
        }
        ConvertFormat::TarXz => {
            let file = File::open(archive)
                .with_context(|| format!("failed to open '{}'", archive.display()))?;
            let decoder = xz2::read::XzDecoder::new(file);
            unpack_tar_strict(tar::Archive::new(decoder), temp_dir.path())
                .with_context(|| format!("failed to unpack tar.xz '{}'", archive.display()))?;
        }
        ConvertFormat::Sbk => {
            return Err(anyhow::anyhow!("cannot convert SBK to SBK"));
        }
    }

    let opts = crate::filter::CompressOptions {
        output: output.to_path_buf(),
        threads,
        level,
        algorithm,
        max_age: None,
        since: None,
        patterns: crate::filter::FilterMode::None,
        include_session_lock: false,
        quiet: false,
    };
    crate::compress::compress(temp_dir.path(), &opts)?;

    Ok(0)
}

/// Create the directory the input archive is extracted into, next to the file
/// the output archive will be written to.
///
/// It sits in the same directory as the output's `.part` file, so the
/// conversion competes for space only with the archive itself and never with
/// the system temporary directory, which is often a small tmpfs. For a
/// symlinked output that is the directory of the link's final target, as for
/// the `.part` file. The directory is deleted on drop. It is a sibling of the
/// output, never an ancestor, so the compression walk cannot reach the output
/// from it.
fn create_staging_dir(output: &Path) -> anyhow::Result<tempfile::TempDir> {
    let destination = resolve_symlinks(output)?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    tempfile::Builder::new()
        .prefix(".sbk-convert-")
        .tempdir_in(parent)
        .with_context(|| {
            format!(
                "failed to create a temporary directory for extraction in '{}', next to the output '{}'",
                parent.display(),
                output.display()
            )
        })
}

/// Unpack every entry of `tar` below `dst`, failing on any entry that cannot
/// be unpacked.
///
/// `tar::Archive::unpack` silently skips an entry whose path contains a `..`
/// component (a directory traversal guard) and reports success, which would
/// leave files missing from the converted archive. Entries are unpacked one by
/// one here so that a skipped entry becomes an error that names it. Directory
/// entries are applied last, in reverse path order, as the tar crate does, so
/// restrictive directory permissions cannot block their contents.
fn unpack_tar_strict<R: Read>(mut tar: tar::Archive<R>, dst: &Path) -> anyhow::Result<()> {
    let mut directories = Vec::new();
    for entry in tar.entries().context("failed to read tar entries")? {
        let mut entry = entry.context("failed to read tar entry")?;
        if entry.header().entry_type() == tar::EntryType::Directory {
            directories.push(entry);
        } else {
            unpack_entry_in(&mut entry, dst)?;
        }
    }
    directories.sort_by_key(|dir| std::cmp::Reverse(dir.path_bytes().into_owned()));
    for mut dir in directories {
        unpack_entry_in(&mut dir, dst)?;
    }
    Ok(())
}

fn unpack_entry_in<R: Read>(entry: &mut tar::Entry<'_, R>, dst: &Path) -> anyhow::Result<()> {
    let name = escape_control_chars(&String::from_utf8_lossy(&entry.path_bytes())).into_owned();
    let unpacked = entry
        .unpack_in(dst)
        .with_context(|| format!("failed to unpack tar entry '{name}'"))?;
    if !unpacked {
        anyhow::bail!(
            "tar entry '{name}' has an unsafe path (it contains a '..' component) and cannot be converted"
        );
    }
    Ok(())
}

/// Reconstruct the original file bytes from the preprocessed stream bytes.
/// This is the inverse of the preprocessing done at compress time.
pub fn reconstruct_bytes(
    group_id: u8,
    preprocessed: &[u8],
    format_version: u8,
) -> anyhow::Result<Vec<u8>> {
    match Group::from_u8(group_id) {
        Some(Group::Mca) => reconstruct_mca_bytes(preprocessed, format_version),
        Some(Group::Nbt) => reconstruct_nbt_bytes(preprocessed),
        Some(Group::Json) | Some(Group::Raw) | None => Ok(preprocessed.to_vec()),
    }
}

/// Convert an SBK archive to a standard archive format.
///
/// The output is written to a `.part` file next to `output` and renamed into
/// place only once it is complete, so a failed conversion leaves an existing
/// file at `output` untouched and no partial output behind. An existing
/// output that is not a regular file (such as `/dev/null` or a FIFO) cannot
/// be replaced atomically and is written to directly.
///
/// Returns the number of files written into the output archive.
pub fn convert_from_sbk(
    archive: &Path,
    output: &Path,
    format: ConvertFormat,
    threads: usize,
    level: u32,
) -> anyhow::Result<u64> {
    if format == ConvertFormat::Sbk {
        return Err(anyhow::anyhow!(
            "cannot convert SBK to SBK: use a different --to format"
        ));
    }

    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .ok();

    // Stage 1: read header, frame dir, index
    let (mut f, header) = open_archive(archive)?;
    let codec = codec::from_algorithm(header.algorithm);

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

    // Path traversal guard: no entry may escape the output.
    for entry in &all_entries {
        validate_entry_path(&entry.path)?;
    }

    // Stage 2: stream entries into the target archive with bounded memory.
    //
    // Entries are processed in (group_id, stream_offset) order, the order
    // their bytes appear in the frame streams, so frames can be loaded once,
    // in batches of `threads`, and evicted as soon as no later entry needs
    // them. A RAW entry larger than one frame is read straight from its frames
    // into the output, a batch at a time, and checksummed on the way. Memory is
    // therefore O(threads x frame_size) plus the preprocessed stream and the
    // reconstructed copy of the largest MCA, NBT or JSON entry, not O(archive).
    // Note this writes archive members in stream order, which may differ from
    // the index (path) order.
    let mut sorted_entries: Vec<IndexEntry> = all_entries.clone();
    sorted_entries.sort_by(|a, b| {
        (a.group_id, a.stream_offset, &a.path).cmp(&(b.group_id, b.stream_offset, &b.path))
    });

    // Ordered load schedule of all unique frames needed by entries that are held
    // in memory. A streamed entry reads its own frames (see `is_streamed`), so a
    // frame it shares with a neighbor is decompressed once for each of them.
    let mut needed_set: HashSet<(u8, u32)> = HashSet::new();
    for entry in &sorted_entries {
        if entry.stream_raw_size == 0 || is_streamed(entry, frame_size) {
            continue;
        }
        let start = (entry.stream_offset / frame_size) as u32;
        let end = ((entry.stream_offset + entry.stream_raw_size - 1) / frame_size) as u32;
        for fi in start..=end {
            let group_frames = &frame_dir.groups[entry.group_id as usize];
            if fi as usize >= group_frames.len() {
                return Err(anyhow::anyhow!(
                    "frame index {} out of bounds for group {}",
                    fi,
                    entry.group_id
                ));
            }
            needed_set.insert((entry.group_id, fi));
        }
    }
    let mut needed_frames: Vec<(u8, u32)> = needed_set.into_iter().collect();
    needed_frames.sort_unstable();

    // Declared before `sink` so that on an error path the sink, and with it
    // the output file handle, is dropped before the `.part` file is deleted.
    let (part_file, out) = open_output(output)?;
    let mut sink: Box<dyn EntrySink> = match format {
        ConvertFormat::Zip => Box::new(ZipSink::new(out, output, level)?),
        ConvertFormat::TarGz => Box::new(TarSink {
            builder: tar::Builder::new(flate2::write::GzEncoder::new(
                out,
                flate2::Compression::new(level),
            )),
        }),
        ConvertFormat::TarXz => Box::new(TarSink {
            builder: tar::Builder::new(xz2::write::XzEncoder::new(out, level)),
        }),
        ConvertFormat::Sbk => {
            return Err(anyhow::anyhow!(
                "cannot convert SBK to SBK: use a different --to format"
            ));
        }
    };

    let batch_size = threads.max(1);
    let mut cache: HashMap<(u8, u32), Vec<u8>> = HashMap::new();
    let mut cursor = 0usize; // next unloaded frame in `needed_frames`

    for (idx, e) in sorted_entries.iter().enumerate() {
        if is_streamed(e, frame_size) {
            if part_file.is_none() {
                // Output written directly (a pipe or device) cannot be discarded
                // afterwards, so the checksum is confirmed before the first byte
                // of the entry is sent.
                let mut check =
                    StreamRangeReader::new(&mut f, &frame_dir, &*codec, e, frame_size, batch_size);
                if let Err(error) = std::io::copy(&mut check, &mut std::io::sink()) {
                    return Err(check.take_error().unwrap_or_else(|| error.into()));
                }
                check_streamed_checksum(e, check.checksum())?;
            }
            let mut reader =
                StreamRangeReader::new(&mut f, &frame_dir, &*codec, e, frame_size, batch_size);
            if let Err(error) = sink.add(e, e.stream_raw_size, &mut reader) {
                return Err(reader.take_error().unwrap_or(error));
            }
            // Output with a `.part` file is discarded on failure, so it is checked
            // while it is written.
            check_streamed_checksum(e, reader.checksum())?;
        } else {
            // Load frame batches until this entry's last frame is cached. Frames
            // are loaded in sorted order, matching the sorted entry order, so the
            // entry's earlier frames are already cached (or still retained).
            if e.stream_raw_size > 0 {
                let end_frame = ((e.stream_offset + e.stream_raw_size - 1) / frame_size) as u32;
                let last_key = (e.group_id, end_frame);
                while !cache.contains_key(&last_key) {
                    if cursor >= needed_frames.len() {
                        return Err(anyhow::anyhow!(
                            "frame ({},{}) missing from load schedule (corrupt index?)",
                            last_key.0,
                            last_key.1
                        ));
                    }
                    let end = (cursor + batch_size).min(needed_frames.len());
                    load_frame_batch(
                        &mut f,
                        &frame_dir,
                        &*codec,
                        &needed_frames[cursor..end],
                        &mut cache,
                    )?;
                    cursor = end;
                }
            }

            let preprocessed = slice_from_frames(
                &cache,
                e.group_id,
                e.stream_offset,
                e.stream_raw_size,
                frame_size,
            )?;
            check_file_checksum(e, &preprocessed)?;
            let reconstructed = reconstruct_bytes(e.group_id, &preprocessed, header.format_version)
                .with_context(|| {
                    format!("failed to reconstruct '{}'", escape_control_chars(&e.path))
                })?;
            sink.add(e, reconstructed.len() as u64, &mut reconstructed.as_slice())?;
        }

        // Evict frames no later entry needs: with entries sorted by
        // (group_id, stream_offset), every frame of an earlier group and
        // every frame before the next entry's start frame is done.
        if let Some(next) = sorted_entries.get(idx + 1) {
            let next_start = (next.stream_offset / frame_size) as u32;
            cache.retain(|&(g, fi), _| {
                g > next.group_id || (g == next.group_id && fi >= next_start)
            });
        } else {
            cache.clear();
        }
    }

    // The cause is part of the message itself, so it is shown even where only
    // the outermost error is printed.
    sink.finish().map_err(|e| {
        anyhow::anyhow!(
            "failed to finish writing output '{}': {e:#}",
            output.display()
        )
    })?;
    if let Some((part_file, destination)) = part_file {
        part_file.persist(&destination)?;
    }

    Ok(sorted_entries.len() as u64)
}

/// Open the file the converted archive is written to.
///
/// A new output, or an existing regular file, is written to a `.part` file.
/// It is returned with the path it must be renamed to once the archive is
/// complete. When `output` is a symlink, that path is the link's final target,
/// so the link stays in place and the file it points to is replaced, as a
/// direct write through the link would. An existing output that is not a
/// regular file is opened directly: a device or FIFO cannot be replaced by a
/// rename, and an existing directory fails here, before any work is done.
fn open_output(output: &Path) -> anyhow::Result<(Option<(PartFile, PathBuf)>, File)> {
    match std::fs::metadata(output) {
        Ok(meta) if !meta.is_file() => {
            let file = File::create(output)
                .with_context(|| format!("failed to create output '{}'", output.display()))?;
            Ok((None, file))
        }
        _ => {
            let destination = resolve_symlinks(output)?;
            let (part_file, file) = PartFile::create(&destination)?;
            Ok((Some((part_file, destination)), file))
        }
    }
}

/// Read (sequentially), checksum-verify, and decompress (in parallel) one
/// batch of frames into `cache`.
pub(crate) fn load_frame_batch(
    f: &mut File,
    frame_dir: &crate::format::frame_dir::FrameDir,
    codec: &dyn crate::codec::Codec,
    batch: &[(u8, u32)],
    cache: &mut HashMap<(u8, u32), Vec<u8>>,
) -> anyhow::Result<()> {
    use rayon::prelude::*;

    // Phase A: sequential read + checksum verification
    let mut compressed: Vec<((u8, u32), u32, Vec<u8>)> = Vec::with_capacity(batch.len());
    for &(group_id, frame_idx) in batch {
        let group_frames = &frame_dir.groups[group_id as usize];
        if frame_idx as usize >= group_frames.len() {
            return Err(anyhow::anyhow!(
                "frame index {} out of bounds for group {}",
                frame_idx,
                group_id
            ));
        }
        let entry = &group_frames[frame_idx as usize];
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
        compressed.push(((group_id, frame_idx), entry.frame_raw_sz, buf));
    }

    // Phase B: decompress the batch in parallel
    let decompressed: Vec<((u8, u32), Vec<u8>)> = compressed
        .par_iter()
        .map(|(key, raw_sz, buf)| {
            let raw = codec.decompress(buf, *raw_sz).map_err(|e| {
                anyhow::anyhow!("frame ({},{}) decompression failed: {}", key.0, key.1, e)
            })?;
            Ok((*key, raw))
        })
        .collect::<anyhow::Result<_>>()?;

    for (key, raw) in decompressed {
        cache.insert(key, raw);
    }
    Ok(())
}

/// Streaming sink over the supported target archive writers.
trait EntrySink {
    /// Adds `entry` to the archive with its `len` content bytes read from `data`.
    fn add(&mut self, entry: &IndexEntry, len: u64, data: &mut dyn Read) -> anyhow::Result<()>;
    fn finish(self: Box<Self>) -> anyhow::Result<()>;
}

/// The output file of a zip archive, which goes quiet once the archive is
/// abandoned.
///
/// `zip::ZipWriter` finalizes an unfinished archive again when it is dropped,
/// and prints its own diagnostic to stderr if that fails. That drop-time retry
/// runs after a failed `finish` and on every error path that discards a
/// half-written archive, where the output is already unusable and the
/// conversion reports its own error. The archive is abandoned after the first
/// failed write or seek and when `ZipSink` is dropped. From then on writes are
/// discarded and failed seeks are ignored, so the retry has nothing to report.
struct ZipOutput<W = File> {
    file: W,
    abandoned: Rc<Cell<bool>>,
}

impl<W> ZipOutput<W> {
    /// Record a failed operation: the archive is unusable from here on.
    /// An interrupted call is not a failure: `Write::write_all` retries it.
    fn note<T>(&self, result: std::io::Result<T>) -> std::io::Result<T> {
        if let Err(e) = &result
            && e.kind() != std::io::ErrorKind::Interrupted
        {
            self.abandoned.set(true);
        }
        result
    }
}

impl<W: Write> Write for ZipOutput<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.abandoned.get() {
            return Ok(buf.len());
        }
        let result = self.file.write(buf);
        self.note(result)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if self.abandoned.get() {
            return Ok(());
        }
        let result = self.file.flush();
        self.note(result)
    }
}

impl<W: Seek> Seek for ZipOutput<W> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        let result = self.file.seek(pos);
        if self.abandoned.get() {
            return Ok(result.unwrap_or(0));
        }
        self.note(result)
    }
}

struct ZipSink {
    /// `None` once `finish` has taken the writer.
    writer: Option<zip::ZipWriter<ZipOutput>>,
    abandoned: Rc<Cell<bool>>,
    level: u32,
}

impl ZipSink {
    /// Start a zip archive on `out`, which was opened for the path `output`.
    ///
    /// Each local file header is patched with its final sizes after the data
    /// is written, so the output must be seekable. A pipe, FIFO or terminal is
    /// rejected here, before any entry is written, with a message that names
    /// it and the formats that can stream.
    fn new(mut out: File, output: &Path, level: u32) -> anyhow::Result<Self> {
        if let Err(e) = out.stream_position() {
            if e.kind() == std::io::ErrorKind::NotSeekable {
                anyhow::bail!(
                    "zip output requires a seekable file, but '{}' is not (a pipe or terminal, \
                     for example); write to a regular file, or use --to tar.gz or --to tar.xz \
                     to stream to a pipe",
                    output.display()
                );
            }
            return Err(e).with_context(|| format!("failed to use output '{}'", output.display()));
        }
        let abandoned = Rc::new(Cell::new(false));
        let writer = zip::ZipWriter::new(ZipOutput {
            file: out,
            abandoned: Rc::clone(&abandoned),
        });
        Ok(Self {
            writer: Some(writer),
            abandoned,
            level,
        })
    }
}

impl Drop for ZipSink {
    fn drop(&mut self) {
        // A finished archive has already taken its writer; any writer still
        // here belongs to a conversion that is being abandoned.
        self.abandoned.set(true);
    }
}

/// Whether a zip entry of `len` uncompressed bytes must be written as ZIP64.
///
/// Without the `large_file` option the zip writer rejects an entry whose
/// uncompressed or compressed size exceeds the 32-bit limit of the classic
/// local header (PKWARE APPNOTE 4.5.3). Deflate can grow incompressible data
/// slightly, so entries close to the limit are written as ZIP64 as well.
/// Smaller entries keep the classic header, which every reader understands.
fn zip_entry_needs_large_file(len: u64) -> bool {
    const LIMIT: u64 = u32::MAX as u64;
    len.saturating_add(len / 256) >= LIMIT
}

impl EntrySink for ZipSink {
    fn add(&mut self, entry: &IndexEntry, len: u64, data: &mut dyn Read) -> anyhow::Result<()> {
        use zip::CompressionMethod;
        use zip::write::SimpleFileOptions;

        let mut opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .compression_level(Some(self.level as i64))
            .last_modified_time(mtime_to_zip_datetime(entry.mtime_ms))
            .large_file(zip_entry_needs_large_file(len))
            .into_full_options();
        if let Some(secs) = extended_timestamp_seconds(entry.mtime_ms) {
            let mut field = [0u8; 5];
            field[0] = EXTENDED_TIMESTAMP_MODIFIED;
            field[1..].copy_from_slice(&secs.to_le_bytes());
            opts.add_extra_data(EXTENDED_TIMESTAMP_HEADER_ID, field, false)?;
        }
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("zip archive was already finished"))?;
        writer.start_file(&entry.path, opts)?;
        std::io::copy(data, writer)?;
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> anyhow::Result<()> {
        let writer = self
            .writer
            .take()
            .ok_or_else(|| anyhow::anyhow!("zip archive was already finished"))?;
        let output = writer.finish()?;
        // Output discarded after a failed write must never count as a finished
        // archive, even if the zip library did not report that failure.
        if self.abandoned.get() {
            anyhow::bail!("zip output was not written completely");
        }
        sync_output(output.file)
    }
}

/// A compression stream over the output file whose final block and trailer
/// are written only when the stream is finished. Dropping such an encoder
/// also finishes it but discards any write error, so it must be finished
/// explicitly.
trait FinishStream: Write {
    fn finish_stream(self) -> std::io::Result<File>;
}

impl FinishStream for flate2::write::GzEncoder<File> {
    fn finish_stream(self) -> std::io::Result<File> {
        self.finish()
    }
}

impl FinishStream for xz2::write::XzEncoder<File> {
    fn finish_stream(self) -> std::io::Result<File> {
        self.finish()
    }
}

struct TarSink<W: FinishStream> {
    builder: tar::Builder<W>,
}

impl<W: FinishStream> EntrySink for TarSink<W> {
    fn add(&mut self, entry: &IndexEntry, len: u64, data: &mut dyn Read) -> anyhow::Result<()> {
        let mut header = tar::Header::new_gnu();
        header.set_size(len);
        // mtime in seconds; clamp negatives to 0
        let mtime_secs = if entry.mtime_ms >= 0 {
            (entry.mtime_ms / 1000) as u64
        } else {
            0
        };
        header.set_mtime(mtime_secs);
        header.set_mode(0o644);
        header.set_cksum();
        self.builder.append_data(&mut header, &entry.path, data)?;
        Ok(())
    }

    fn finish(self: Box<Self>) -> anyhow::Result<()> {
        // `into_inner` writes the tar end-of-archive blocks; finishing the
        // encoder then writes its last compressed block and trailer.
        let encoder = self.builder.into_inner()?;
        let file = encoder.finish_stream()?;
        sync_output(file)
    }
}

/// Flush the finished output archive to disk so that write errors the
/// filesystem reports only on sync (such as running out of space with
/// delayed allocation) fail the conversion. Outputs that are not regular
/// files, such as `/dev/null` or a pipe, cannot be synced and are skipped.
fn sync_output(mut file: File) -> anyhow::Result<()> {
    file.flush()?;
    if file.metadata()?.is_file() {
        file.sync_all()?;
    }
    Ok(())
}

/// Header ID of the Info-ZIP extended timestamp extra field, which stores
/// times as seconds since the Unix epoch
/// (<https://libzip.org/specifications/extrafld.txt>).
const EXTENDED_TIMESTAMP_HEADER_ID: u16 = 0x5455;

/// Flags byte of an extended timestamp field that carries only a modification
/// time.
const EXTENDED_TIMESTAMP_MODIFIED: u8 = 0x01;

/// The modification time as the signed 32-bit seconds an extended timestamp
/// field holds, rounded down. `None` when it does not fit; the entry then has
/// only its DOS time.
fn extended_timestamp_seconds(mtime_ms: i64) -> Option<i32> {
    i32::try_from(mtime_ms.div_euclid(1000)).ok()
}

/// The modification time of a zip entry in Unix seconds.
///
/// The extended timestamp field is an absolute instant and wins when present.
/// Otherwise the DOS date and time is used. DOS time carries no time zone and
/// ordinary zip tools write local time, but it is read as UTC here so that the
/// result does not depend on the machine's time zone setting.
fn zip_entry_unix_seconds<R: Read>(entry: &zip::read::ZipFile<'_, R>) -> Option<i64> {
    let extended = entry.extra_data_fields().find_map(|field| match field {
        zip::extra_fields::ExtraField::ExtendedTimestamp(ts) => ts.mod_time(),
        _ => None,
    });
    if let Some(secs) = extended {
        // The field holds a signed 32-bit count, so times before 1970 are
        // stored as the two's-complement bit pattern.
        return Some(i64::from(secs as i32));
    }
    let pdt = time::PrimitiveDateTime::try_from(entry.last_modified()?).ok()?;
    Some(pdt.assume_utc().unix_timestamp())
}

/// The DOS date and time written next to the extended timestamp for readers
/// that ignore it. It is the UTC wall-clock time, which keeps the output
/// byte-identical regardless of the machine's time zone setting.
fn mtime_to_zip_datetime(mtime_ms: i64) -> zip::DateTime {
    if mtime_ms < 0 {
        return zip::DateTime::default();
    }
    let secs = mtime_ms / 1000;
    let nanos = ((mtime_ms % 1000) * 1_000_000) as i32;
    let odt = time::OffsetDateTime::from_unix_timestamp(secs)
        .ok()
        .and_then(|t| t.checked_add(time::Duration::nanoseconds(nanos as i64)));
    match odt {
        Some(t) => {
            let pdt = time::PrimitiveDateTime::new(t.date(), t.time());
            zip::DateTime::try_from(pdt).unwrap_or_default()
        }
        None => zip::DateTime::default(),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::{Cursor, Read, Seek, SeekFrom, Write};
    use std::rc::Rc;

    use super::{EntrySink, ZipOutput, ZipSink, zip_entry_needs_large_file};

    /// A seekable in-memory output whose first write is interrupted, as a
    /// system call can be by a signal. `Write::write_all` retries it.
    struct InterruptedOnce {
        inner: Cursor<Vec<u8>>,
        interrupted: bool,
    }

    impl Write for InterruptedOnce {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if !self.interrupted {
                self.interrupted = true;
                return Err(std::io::ErrorKind::Interrupted.into());
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    impl Seek for InterruptedOnce {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    #[test]
    fn interrupted_zip_write_is_retried_without_discarding_the_archive() {
        let abandoned = Rc::new(Cell::new(false));
        let mut writer = zip::ZipWriter::new(ZipOutput {
            file: InterruptedOnce {
                inner: Cursor::new(Vec::new()),
                interrupted: false,
            },
            abandoned: Rc::clone(&abandoned),
        });
        writer
            .start_file("a.txt", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"payload that must survive").unwrap();
        let output = writer.finish().unwrap();

        assert!(!abandoned.get(), "an interrupted write is not a failure");
        let mut archive =
            zip::ZipArchive::new(Cursor::new(output.file.inner.into_inner())).unwrap();
        let mut content = String::new();
        archive
            .by_name("a.txt")
            .unwrap()
            .read_to_string(&mut content)
            .unwrap();
        assert_eq!(content, "payload that must survive");
    }

    #[test]
    fn abandoned_zip_sink_never_reports_a_successful_finish() {
        let file = tempfile::tempfile().unwrap();
        let sink = ZipSink::new(file, std::path::Path::new("out.zip"), 6).unwrap();
        sink.abandoned.set(true);

        let result = EntrySink::finish(Box::new(sink));

        assert!(
            result.is_err(),
            "discarded output must not count as success"
        );
    }

    const ZIP_32BIT_LIMIT: u64 = u32::MAX as u64;

    #[test]
    fn zip_entries_under_the_32_bit_limit_use_plain_headers() {
        assert!(!zip_entry_needs_large_file(0));
        assert!(!zip_entry_needs_large_file(16 * 1024 * 1024));
        assert!(!zip_entry_needs_large_file(1024 * 1024 * 1024));
    }

    #[test]
    fn zip_entries_at_or_over_the_32_bit_limit_use_zip64() {
        assert!(zip_entry_needs_large_file(ZIP_32BIT_LIMIT));
        assert!(zip_entry_needs_large_file(ZIP_32BIT_LIMIT + 1));
        assert!(zip_entry_needs_large_file(5 * 1024 * 1024 * 1024));
        assert!(zip_entry_needs_large_file(u64::MAX));
    }

    #[test]
    fn zip_entries_whose_deflated_size_could_pass_the_limit_use_zip64() {
        // Incompressible data grows slightly when deflated, and the zip
        // writer rejects a compressed size over the limit without ZIP64.
        assert!(zip_entry_needs_large_file(ZIP_32BIT_LIMIT - 1));
        assert!(zip_entry_needs_large_file(ZIP_32BIT_LIMIT - 1024 * 1024));
    }
}
