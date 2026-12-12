use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressStyle};
use rayon::prelude::*;
use walkdir::WalkDir;

use crate::checksum::hash;
use crate::classify::{Group, classify};
use crate::codec::{self, Codec};
use crate::display::{escape_control_chars, escape_path};
use crate::error::SbkError;
use crate::filter::{CompressOptions, FilterMode, accept, capture_now_ms};
use crate::format::frame_dir::{FrameDir, FrameEntry, write_frame_dir};
use crate::format::header::{
    FORMAT_VERSION, HEADER_DISK_SIZE, Header, write_header, write_placeholder,
};
use crate::format::index::{IndexEntry, MAX_PATH_BYTES, write_index};
use crate::part_file::{PartFile, resolve_symlinks};
use crate::preprocess::json::preprocess_json_from_bytes;
use crate::preprocess::mca::preprocess_mca_from_bytes;
use crate::preprocess::nbt::preprocess_nbt_from_bytes;
use crate::solid::FRAME_SIZE;

#[derive(Clone)]
struct FileInfo {
    abs_path: std::path::PathBuf,
    rel_path: String,
    mtime_ms: i64,
}

/// Outcome of reading + preprocessing a single file in the parallel stage.
enum PreprocessOutcome {
    /// File was read and preprocessed; ready to be appended to the group stream.
    Ready {
        original_size: u64,
        file_checksum: u32,
        /// xxHash32 of `preprocessed`.
        stream_checksum: u32,
        preprocessed: Vec<u8>,
    },
    /// Preprocessing failed; the file must be stored verbatim in the RAW group.
    Deferred,
    /// File no longer exists: it was deleted or renamed after enumeration.
    /// It is omitted from the archive with a warning; the run continues.
    Vanished,
    /// File could not be read; the run fails instead of publishing an
    /// archive that silently lacks it.
    Unreadable { reason: String },
}

/// True when `err` means the entry no longer exists because it was deleted or
/// renamed after it was enumerated, as a running server does with temporary
/// save files. Such an entry was not part of the world at the time it would
/// have been read, so it is omitted instead of failing the run. Only
/// `NotFound` qualifies; permission and every other I/O error still fail.
fn is_vanished(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound
}

/// Why a relative path cannot be stored in the index, or `None` when it can.
fn unsupported_name_reason(rel: &str) -> Option<&'static str> {
    if rel.contains('\\') {
        Some("file names containing a backslash cannot be archived")
    } else if rel.len() > MAX_PATH_BYTES {
        Some("paths longer than 65535 bytes cannot be archived")
    } else {
        None
    }
}

/// Warning for a file whose preprocessing failed and that is stored RAW instead.
/// Uses the alternate format so wrapped causes are shown, not only the outermost context.
fn preprocess_fallback_warning(group: Group, rel_path: &str, err: &anyhow::Error) -> String {
    let rel_path = escape_control_chars(rel_path);
    format!("Warning: {group:?} preprocess failed for {rel_path}: {err:#}; storing file raw")
}

fn warn_vanished(quiet: bool, path: &str) {
    if !quiet {
        let path = escape_control_chars(path);
        eprintln!("Warning: skipping {path} (it was deleted or renamed before it could be read)");
    }
}

/// The post-compression summary line (see SPEC 9.2).
fn summary_line(
    total_scanned: u64,
    included: u64,
    filtered_out: u64,
    unsupported: u64,
    vanished: u64,
) -> String {
    let mut extra = String::new();
    if unsupported > 0 {
        extra.push_str(&format!(
            ", {unsupported} unsupported (symlinks, names with backslashes, invalid UTF-8 or more than 65535 bytes)"
        ));
    }
    if vanished > 0 {
        extra.push_str(&format!(
            ", {vanished} vanished (deleted or renamed before they could be read)"
        ));
    }
    format!(
        "Scanned {total_scanned} files → included {included}  ({filtered_out} skipped by filters{extra})"
    )
}

/// Longest list of failed paths quoted in the error message.
const MAX_REPORTED_FAILURES: usize = 20;

/// A file that passed the filters but could not be archived.
struct FailedFile {
    path: String,
    reason: String,
}

/// True when an `--exclude` pattern rejects `rel_path`. Used for entries that
/// cannot be inspected: when the exclusion alone already rejects them they
/// would not have been archived anyway, so being unable to read them is not a
/// failure.
fn excluded_by_pattern(patterns: &FilterMode, rel_path: &str) -> bool {
    match patterns {
        FilterMode::Exclude(list) => list.iter().any(|p| p.matches(rel_path)),
        FilterMode::None | FilterMode::Include(_) => false,
    }
}

fn files_not_archived_error(mut failures: Vec<FailedFile>) -> SbkError {
    // Walk order is filesystem dependent; sort so the message is deterministic.
    failures.sort_by(|a, b| a.path.cmp(&b.path));
    let count = failures.len();
    let mut details = failures
        .iter()
        .take(MAX_REPORTED_FAILURES)
        .map(|f| format!("  {}: {}", escape_control_chars(&f.path), f.reason))
        .collect::<Vec<_>>()
        .join("\n");
    if count > MAX_REPORTED_FAILURES {
        details.push_str(&format!(
            "\n  ... and {} more",
            count - MAX_REPORTED_FAILURES
        ));
    }
    SbkError::FilesNotArchived { count, details }
}

pub fn compress(world_dir: &Path, opts: &CompressOptions) -> anyhow::Result<()> {
    compress_impl(world_dir, opts, |_, _, _| {}, false)
}

/// Compression with a progress callback for GUI use.
/// `on_progress(completed, total, current_path)` is called after each file is processed,
/// including a file omitted because it vanished before it could be read.
pub fn compress_with_progress<F>(
    world_dir: &Path,
    opts: &CompressOptions,
    on_progress: F,
) -> anyhow::Result<()>
where
    F: Fn(usize, usize, &str),
{
    compress_impl(world_dir, opts, on_progress, true)
}

fn compress_impl<F>(
    world_dir: &Path,
    opts: &CompressOptions,
    on_file_preprocessed: F,
    hide_bars: bool,
) -> anyhow::Result<()>
where
    F: Fn(usize, usize, &str),
{
    // Reject an unusable output before the walk: the archive could only be
    // published by renaming a finished `.part` file over the path, which
    // fails for a directory after the whole world has been compressed.
    if opts.output.is_dir() {
        return Err(SbkError::OutputIsDirectory(opts.output.clone()).into());
    }

    // The archive replaces the file a symlinked output points to and the link
    // stays in place. Everything below works on that final path: the `.part`
    // file is created next to it and the walk skips it when it lies inside the
    // world directory.
    let output = resolve_symlinks(&opts.output)?;

    let now_ms = capture_now_ms();
    let codec: Box<dyn Codec> = codec::from_algorithm(opts.algorithm);

    rayon::ThreadPoolBuilder::new()
        .num_threads(opts.threads)
        .build_global()
        .ok();

    let mp = if opts.quiet || hide_bars {
        MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
    } else {
        MultiProgress::new()
    };
    let bar_style = ProgressStyle::with_template("{prefix} [{bar:40}] {pos}/{len} {wide_msg}")
        .unwrap()
        .progress_chars("=> ");

    // === Pass 1: enumerate + filter (metadata only, no file reads) ===
    let mut files_by_group: [Vec<FileInfo>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let mut total_scanned = 0u64;
    // Files rejected by --exclude/--include/--max-age/--since (and the output
    // archive itself): an intentional selection, not a problem.
    let mut filtered_out = 0u64;
    // Entries sbk cannot represent (symlinks, names containing a backslash or
    // bytes that are not valid UTF-8).
    let mut unsupported = 0u64;
    // Files that were deleted or renamed between enumeration and read.
    let mut vanished = 0u64;
    // Files that passed the filters but could not be read or walked. Any entry
    // here fails the run, because the archive would silently lack them.
    let mut failures: Vec<FailedFile> = Vec::new();

    // Resolve the output's final absolute path so a pre-existing archive inside
    // world_dir is never included in itself. The file may not exist yet, so
    // canonicalize its parent and re-join the file name.
    let output_abs: Option<PathBuf> = output.file_name().and_then(|name| {
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        parent.canonicalize().ok().map(|p| p.join(name))
    });

    for entry in WalkDir::new(world_dir) {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                // Exclude patterns apply to world-relative paths only, built like
                // `rel` below. The world directory itself and entries without a
                // usable relative path are never covered by a pattern.
                let rel = e
                    .path()
                    .and_then(|p| p.strip_prefix(world_dir).ok())
                    .filter(|r| !r.as_os_str().is_empty())
                    .map(|r| {
                        r.components()
                            .map(|c| c.as_os_str().to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("/")
                    });
                // A directory that cannot be listed is harmless when an
                // exclude pattern such as `dir/**` rejects everything in it.
                // It is not a file, so it is not counted in the file totals.
                if let Some(rel) = &rel
                    && excluded_by_pattern(&opts.patterns, &format!("{rel}/"))
                {
                    continue;
                }
                // An entry below the world directory that disappeared while
                // its parent was being listed (usually a directory removed by
                // a running server). It is not a file, so it adds nothing to
                // the file totals. The world directory itself (depth 0) is
                // never treated this way: a missing world fails the run.
                if e.depth() > 0
                    && let Some(rel) = &rel
                    && e.io_error().is_some_and(is_vanished)
                {
                    warn_vanished(opts.quiet, rel);
                    continue;
                }
                let path = rel.unwrap_or_else(|| {
                    e.path()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| "<unknown>".to_string())
                });
                let reason = e
                    .io_error()
                    .map(|io| io.to_string())
                    .unwrap_or_else(|| e.to_string());
                failures.push(FailedFile { path, reason });
                continue;
            }
        };
        // The world directory itself may be given as a symlink. It is walked
        // like a directory, so it is neither a skipped entry nor a scanned file.
        if entry.depth() == 0 && entry.file_type().is_symlink() && entry.path().is_dir() {
            continue;
        }
        if entry.file_type().is_symlink() {
            if !opts.quiet {
                eprintln!(
                    "Warning: skipping symlink {} (symlinks are not archived)",
                    escape_path(entry.path())
                );
            }
            total_scanned += 1;
            unsupported += 1;
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }

        total_scanned += 1;
        let abs_path = entry.path().to_path_buf();
        let rel_os = abs_path.strip_prefix(world_dir).unwrap_or(&abs_path);
        // Join the path components with `/` instead of rewriting backslashes: on
        // Windows the separator is already split into components, while on Unix a
        // backslash is an ordinary character of a file name and must not become a
        // directory separator.
        let Some(rel) = rel_os
            .components()
            .map(|c| c.as_os_str().to_str())
            .collect::<Option<Vec<_>>>()
            .map(|parts| parts.join("/"))
        else {
            // Index paths are UTF-8. A lossy conversion would restore the file
            // under a different name, and two names that differ only in their
            // invalid bytes would share one index path.
            if !opts.quiet {
                eprintln!(
                    "Warning: skipping {} (file names that are not valid UTF-8 cannot be archived)",
                    escape_path(rel_os)
                );
            }
            unsupported += 1;
            continue;
        };

        // Archive paths use `/` only and readers reject backslashes, so a name that
        // still contains one (possible on Unix) cannot be stored faithfully. The
        // index also stores each path length as a `u16`.
        if let Some(reason) = unsupported_name_reason(&rel) {
            if !opts.quiet {
                eprintln!(
                    "Warning: skipping {} ({reason})",
                    escape_control_chars(&rel)
                );
            }
            unsupported += 1;
            continue;
        }

        // Never include the output archive in itself (e.g. re-running a backup
        // whose output path lies inside the world directory).
        if let Some(out_abs) = &output_abs
            && abs_path.file_name() == out_abs.file_name()
            && abs_path.canonicalize().is_ok_and(|p| &p == out_abs)
        {
            if !opts.quiet {
                eprintln!(
                    "Warning: skipping {} (it is the output archive)",
                    escape_control_chars(&rel)
                );
            }
            filtered_out += 1;
            continue;
        }

        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(e) => {
                if excluded_by_pattern(&opts.patterns, &rel) {
                    filtered_out += 1;
                    continue;
                }
                if e.io_error().is_some_and(is_vanished) {
                    warn_vanished(opts.quiet, &rel);
                    vanished += 1;
                    continue;
                }
                let reason = e
                    .io_error()
                    .map(|io| io.to_string())
                    .unwrap_or_else(|| e.to_string());
                failures.push(FailedFile { path: rel, reason });
                continue;
            }
        };
        let ft = filetime::FileTime::from_last_modification_time(&meta);
        let mtime_ms = ft.unix_seconds() * 1000 + ft.nanoseconds() as i64 / 1_000_000;

        if !accept(
            &rel,
            mtime_ms,
            now_ms,
            opts.max_age,
            opts.since,
            &opts.patterns,
            opts.include_session_lock,
        ) {
            filtered_out += 1;
            continue;
        }

        let group = classify(&abs_path);
        files_by_group[group as usize].push(FileInfo {
            abs_path,
            rel_path: rel,
            mtime_ms,
        });
    }

    // Sort each group by rel_path for deterministic output regardless of thread count.
    for group in &mut files_by_group {
        group.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
    }

    let total_included: u64 = files_by_group.iter().map(|v| v.len() as u64).sum();

    let bar_pre = mp.add(ProgressBar::new(total_included));
    bar_pre.set_style(bar_style);
    bar_pre.set_prefix("Preprocessing");

    let bar_comp = mp.add(ProgressBar::new(0));
    bar_comp.set_style(ProgressStyle::with_template("{prefix} {pos} frames").unwrap());
    bar_comp.set_prefix("Compressing  ");

    // === Pass 2: open output, write placeholder header, then stream frames ===
    // Frame directory is written AFTER all frame data so we don't need to know
    // frame counts upfront. The reader seeks to frame_dir_offset from the header.
    //
    // The archive is written to a `.part` file next to the output and only
    // renamed into place once the final header is written, so a mid-run failure
    // never destroys a pre-existing archive at the output path. Dropping
    // `part_file` on an error path deletes the partial file.
    let (part_file, mut out) = PartFile::create(&output)?;

    write_placeholder(&mut out)?;
    let mut current_offset: u64 = HEADER_DISK_SIZE as u64;

    let mut fd = FrameDir::new();
    let mut all_index_entries: Vec<IndexEntry> = Vec::new();

    let batch_size = opts.threads.max(1);
    let mut files_done: usize = 0;

    // Files whose group-specific preprocessing fails are collected here and
    // stored verbatim in the RAW group instead, so extraction never has to
    // run a group-specific reconstruction on bytes that were not preprocessed.
    let mut deferred_raw: Vec<FileInfo> = Vec::new();

    for g in 0..4usize {
        let files = if g == Group::Raw as usize {
            let mut v = std::mem::take(&mut files_by_group[g]);
            v.append(&mut deferred_raw);
            // Re-sort so deferred files keep output byte-identical and the
            // index deterministic regardless of thread count.
            v.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));
            v
        } else {
            std::mem::take(&mut files_by_group[g])
        };
        if files.is_empty() {
            continue;
        }

        let group_enum = Group::from_u8(g as u8).unwrap();
        let mut frame_buf: Vec<u8> = Vec::with_capacity(FRAME_SIZE as usize);
        let mut frame_batch: Vec<(Vec<u8>, u32)> = Vec::new(); // (raw_bytes, raw_size)
        let mut stream_offset: u64 = 0;

        // Process files in chunks of batch_size: preprocess each chunk in parallel,
        // then drain results in sorted order into the frame buffer.
        let quiet = opts.quiet;
        for chunk in files.chunks(batch_size) {
            // Parallel preprocessing: read + hash + preprocess each file concurrently.
            let results: Vec<PreprocessOutcome> = chunk
                .par_iter()
                .map(|fi| {
                    // A file deferred to RAW is read again here, so it can
                    // also vanish between its two reads.
                    let file_bytes = match std::fs::read(&fi.abs_path) {
                        Ok(b) => b,
                        Err(e) if is_vanished(&e) => return PreprocessOutcome::Vanished,
                        Err(e) => {
                            return PreprocessOutcome::Unreadable {
                                reason: e.to_string(),
                            };
                        }
                    };
                    let original_size = file_bytes.len() as u64;
                    let file_checksum = hash(&file_bytes);
                    let preprocessed = if group_enum == Group::Raw {
                        file_bytes
                    } else {
                        // Empty files cannot survive group-specific reconstruction
                        // (e.g. NBT re-gzips unconditionally); store them raw.
                        if file_bytes.is_empty() {
                            return PreprocessOutcome::Deferred;
                        }
                        let result = match group_enum {
                            Group::Mca => preprocess_mca_from_bytes(&file_bytes),
                            Group::Nbt => preprocess_nbt_from_bytes(&file_bytes),
                            Group::Json => preprocess_json_from_bytes(&file_bytes),
                            Group::Raw => unreachable!(),
                        };
                        match result {
                            Ok(p) => p,
                            Err(e) => {
                                if !quiet {
                                    eprintln!(
                                        "{}",
                                        preprocess_fallback_warning(group_enum, &fi.rel_path, &e)
                                    );
                                }
                                return PreprocessOutcome::Deferred;
                            }
                        }
                    };
                    // RAW streams are the file itself: reuse the hash.
                    let stream_checksum = if group_enum == Group::Raw {
                        file_checksum
                    } else {
                        hash(&preprocessed)
                    };
                    PreprocessOutcome::Ready {
                        original_size,
                        file_checksum,
                        stream_checksum,
                        preprocessed,
                    }
                })
                .collect();

            // Drain results in order into the frame buffer.
            for (fi, outcome) in chunk.iter().zip(results) {
                let (original_size, file_checksum, stream_checksum, preprocessed) = match outcome {
                    PreprocessOutcome::Ready {
                        original_size,
                        file_checksum,
                        stream_checksum,
                        preprocessed,
                    } => (original_size, file_checksum, stream_checksum, preprocessed),
                    PreprocessOutcome::Deferred => {
                        // Re-queued into the RAW group; progress is counted
                        // when the file is actually drained there.
                        deferred_raw.push(fi.clone());
                        continue;
                    }
                    PreprocessOutcome::Vanished => {
                        // Drained in sorted order, so warnings are deterministic.
                        // The file counts as processed so progress reaches the total.
                        warn_vanished(quiet, &fi.rel_path);
                        vanished += 1;
                        bar_pre.inc(1);
                        files_done += 1;
                        on_file_preprocessed(files_done, total_included as usize, &fi.rel_path);
                        continue;
                    }
                    PreprocessOutcome::Unreadable { reason } => {
                        failures.push(FailedFile {
                            path: fi.rel_path.clone(),
                            reason,
                        });
                        bar_pre.inc(1);
                        continue;
                    }
                };

                let file_stream_offset = stream_offset;
                let file_stream_raw_size = preprocessed.len() as u64;
                stream_offset += file_stream_raw_size;

                let mut rem = preprocessed.as_slice();
                while !rem.is_empty() {
                    let space = FRAME_SIZE as usize - frame_buf.len();
                    let n = space.min(rem.len());
                    frame_buf.extend_from_slice(&rem[..n]);
                    rem = &rem[n..];

                    if frame_buf.len() == FRAME_SIZE as usize {
                        let raw = std::mem::take(&mut frame_buf);
                        frame_buf = Vec::with_capacity(FRAME_SIZE as usize);
                        frame_batch.push((raw, FRAME_SIZE as u32));

                        if frame_batch.len() >= batch_size {
                            current_offset = flush_frame_batch(
                                &mut out,
                                &mut fd.groups[g],
                                &mut frame_batch,
                                &*codec,
                                opts.level,
                                current_offset,
                                &bar_comp,
                            )?;
                        }
                    }
                }
                drop(preprocessed);

                all_index_entries.push(IndexEntry {
                    path: fi.rel_path.clone(),
                    mtime_ms: fi.mtime_ms,
                    group_id: g as u8,
                    stream_offset: file_stream_offset,
                    stream_raw_size: file_stream_raw_size,
                    original_size,
                    file_checksum,
                    stream_checksum: Some(stream_checksum),
                });
                bar_pre.inc(1);
                files_done += 1;
                on_file_preprocessed(files_done, total_included as usize, &fi.rel_path);
            }
        }

        // Flush the remaining partial frame and any pending batch.
        if !frame_buf.is_empty() {
            let raw_size = frame_buf.len() as u32;
            frame_batch.push((std::mem::take(&mut frame_buf), raw_size));
        }
        if !frame_batch.is_empty() {
            current_offset = flush_frame_batch(
                &mut out,
                &mut fd.groups[g],
                &mut frame_batch,
                &*codec,
                opts.level,
                current_offset,
                &bar_comp,
            )?;
        }
    }

    // Fail before the frame directory and index are written: the `.part` file
    // is removed by its guard and an existing archive at the output path stays
    // untouched, so a backup job never replaces a complete archive with one that
    // lacks files.
    if !failures.is_empty() {
        bar_pre.abandon();
        bar_comp.abandon();
        drop(out);
        return Err(files_not_archived_error(failures).into());
    }

    bar_pre.finish();
    bar_comp.finish();

    // === Write frame directory (after all frame data) ===
    let frame_dir_offset = current_offset;
    let frame_dir_size = fd.disk_size();
    write_frame_dir(&mut out, &fd)?;

    // === Write index ===
    all_index_entries.sort_by(|a, b| a.path.cmp(&b.path));
    let index_offset = frame_dir_offset + frame_dir_size;
    let (index_compressed_size, index_raw_size, index_checksum) = write_index(
        &all_index_entries,
        FORMAT_VERSION,
        &*codec,
        opts.level,
        &mut out,
    )?;

    // === Seek back and write the final header ===
    out.seek(SeekFrom::Start(0))?;
    // Use the number of index entries actually written.
    let actual_file_count = all_index_entries.len() as u64;

    let header = Header {
        format_version: FORMAT_VERSION,
        flags: 0,
        algorithm: opts.algorithm,
        file_count: actual_file_count,
        frame_size_bytes: FRAME_SIZE,
        frame_dir_offset,
        frame_dir_size,
        index_offset,
        index_compressed_size,
        index_raw_size,
        index_checksum,
    };
    write_header(&mut out, &header)?;

    // Sync the finished archive and atomically move it into place. Until this
    // point a pre-existing file at the output path is untouched.
    out.flush()?;
    drop(out);
    part_file.persist(&output)?;

    // === Print summary ===
    if !opts.quiet && !hide_bars {
        println!(
            "{}",
            summary_line(
                total_scanned,
                actual_file_count,
                filtered_out,
                unsupported,
                vanished
            )
        );
        if let Some(age) = opts.max_age {
            let cutoff = crate::filter::max_age_cutoff_ms(now_ms, age);
            println!("--max-age {} ms  →  cutoff timestamp: {}", age, cutoff);
        }
        if let Some(since) = opts.since {
            println!("--since {}", since);
        }
    }

    Ok(())
}

/// Compress all frames in `batch` in parallel, write them in order to `out`,
/// append a `FrameEntry` for each, clear the batch, and return the updated offset.
fn flush_frame_batch(
    out: &mut impl Write,
    entries: &mut Vec<FrameEntry>,
    batch: &mut Vec<(Vec<u8>, u32)>,
    codec: &dyn Codec,
    level: u32,
    mut current_offset: u64,
    bar: &ProgressBar,
) -> anyhow::Result<u64> {
    // Compress all frames in the batch concurrently.
    let compressed: Vec<Vec<u8>> = batch
        .par_iter()
        .map(|(raw, _)| codec.compress(raw, level))
        .collect::<anyhow::Result<_>>()?;

    // Write in order so frame offsets are correct.
    for ((_, raw_size), compressed_data) in batch.iter().zip(&compressed) {
        let checksum = hash(compressed_data);
        entries.push(FrameEntry {
            frame_offset: current_offset,
            frame_compressed_sz: compressed_data.len() as u32,
            frame_raw_sz: *raw_size,
            frame_checksum: checksum,
        });
        out.write_all(compressed_data)?;
        current_offset += compressed_data.len() as u64;
        bar.inc(1);
    }

    batch.clear();
    Ok(current_offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_line_omits_classes_with_no_entries() {
        assert_eq!(
            summary_line(10, 8, 2, 0, 0),
            "Scanned 10 files → included 8  (2 skipped by filters)"
        );
    }

    #[test]
    fn summary_line_reports_vanished_files_separately() {
        assert_eq!(
            summary_line(10, 6, 1, 2, 1),
            "Scanned 10 files → included 6  (1 skipped by filters, 2 unsupported \
             (symlinks, names with backslashes, invalid UTF-8 or more than 65535 bytes), 1 vanished (deleted or renamed before \
             they could be read))"
        );
    }

    #[test]
    fn unsupported_name_reason_rejects_paths_the_index_cannot_store() {
        assert_eq!(unsupported_name_reason("region/r.0.0.mca"), None);
        assert_eq!(
            unsupported_name_reason("a\\b"),
            Some("file names containing a backslash cannot be archived")
        );
        let longest = "a".repeat(crate::format::index::MAX_PATH_BYTES);
        assert_eq!(unsupported_name_reason(&longest), None);
        let too_long = "a".repeat(crate::format::index::MAX_PATH_BYTES + 1);
        assert_eq!(
            unsupported_name_reason(&too_long),
            Some("paths longer than 65535 bytes cannot be archived")
        );
    }

    #[test]
    fn preprocess_fallback_warning_includes_the_full_cause_chain() {
        let err = anyhow::anyhow!("invalid gzip header").context("cannot read level.dat");
        let warning = preprocess_fallback_warning(Group::Nbt, "world/level.dat", &err);
        assert!(
            warning.contains("cannot read level.dat: invalid gzip header"),
            "warning should show every cause: {warning}"
        );
        assert!(warning.contains("world/level.dat"), "{warning}");
    }

    #[test]
    fn preprocess_fallback_warning_uses_plain_punctuation() {
        let err = anyhow::anyhow!("invalid gzip header");
        let warning = preprocess_fallback_warning(Group::Nbt, "level.dat", &err);
        assert!(warning.is_ascii(), "warning should be ASCII: {warning}");
        assert!(warning.contains("storing file raw"), "{warning}");
    }

    #[test]
    fn only_not_found_counts_as_vanished() {
        use std::io::{Error, ErrorKind};
        assert!(is_vanished(&Error::from(ErrorKind::NotFound)));
        assert!(!is_vanished(&Error::from(ErrorKind::PermissionDenied)));
        assert!(!is_vanished(&Error::from(ErrorKind::NotADirectory)));
        assert!(!is_vanished(&Error::from(ErrorKind::InvalidData)));
    }
}
