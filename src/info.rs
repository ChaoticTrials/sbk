use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use crate::classify::Group;
use crate::codec;
use crate::format::frame_dir::{FrameDir, read_frame_dir};
use crate::format::header::{Header, open_archive, validate_counts};
use crate::format::index::{IndexEntry, read_index, validate_entries};

pub fn info(archive: &Path, list: bool) -> anyhow::Result<()> {
    let (mut f, header) = open_archive(archive)?;
    let codec = codec::from_algorithm(header.algorithm);

    f.seek(SeekFrom::Start(header.frame_dir_offset))?;
    let frame_dir = read_frame_dir(&mut f, header.frame_size_bytes)?;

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
    validate_entries(&entries, &frame_dir, header.frame_size_bytes)?;

    // A reader that stops early (`sbk info --list world.sbk | head`) closes the
    // pipe, which ends the report quietly. Any other write failure is an error.
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    match write_report(&mut out, archive, &header, &frame_dir, &entries, list) {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        other => other.map_err(Into::into),
    }
}

fn write_report(
    out: &mut impl Write,
    archive: &Path,
    header: &Header,
    frame_dir: &FrameDir,
    entries: &[IndexEntry],
    list: bool,
) -> io::Result<()> {
    writeln!(out, "SBK Archive: {}", archive.display())?;
    writeln!(out, "  Format version: {}", header.format_version)?;
    writeln!(out, "  Algorithm:      {}", header.algorithm)?;
    writeln!(out, "  Files stored:   {}", header.file_count)?;
    writeln!(
        out,
        "  Frame size:     {} MiB",
        header.frame_size_bytes / (1024 * 1024)
    )?;

    // Count by group
    let mut counts = [0u64; 4];
    for e in entries {
        if let Some(g) = Group::from_u8(e.group_id) {
            counts[g as u8 as usize] += 1;
        }
    }
    writeln!(out, "  MCA files:      {}", counts[0])?;
    writeln!(out, "  NBT files:      {}", counts[1])?;
    writeln!(out, "  JSON files:     {}", counts[2])?;
    writeln!(out, "  RAW files:      {}", counts[3])?;

    // Frame directory summary
    writeln!(out, "Frame directory:")?;
    let group_names = ["MCA", "NBT", "JSON", "RAW"];
    for (g, name) in group_names.iter().enumerate() {
        let frames = &frame_dir.groups[g];
        let total_compressed: u64 = frames.iter().map(|f| f.frame_compressed_sz as u64).sum();
        writeln!(
            out,
            "  Group {g} ({name}): {} frame(s), {} bytes compressed",
            frames.len(),
            total_compressed
        )?;
    }

    if list {
        let world_name = archive.file_stem().unwrap_or_default().to_string_lossy();

        let root = crate::tree::build(entries);
        crate::tree::print(out, &root, &world_name)?;

        let total_size: u64 = entries.iter().map(|e| e.original_size).sum();
        writeln!(out)?;
        writeln!(
            out,
            "{} files  ·  {} original",
            entries.len(),
            crate::tree::human_size(total_size)
        )?;
        writeln!(
            out,
            "\nNote: files excluded during compression are absent from this archive."
        )?;
    }

    out.flush()
}
