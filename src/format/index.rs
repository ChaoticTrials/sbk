use crate::checksum::hash;
use crate::classify::Group;
use crate::codec::Codec;
use crate::error::SbkError;
use crate::format::frame_dir::FrameDir;
use std::io::{Read, Write};

/// Longest path, in bytes, that an index entry can store: the path length is a `u16`.
pub const MAX_PATH_BYTES: usize = u16::MAX as usize;

/// One entry in the Index Block.
#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub path: String,
    pub mtime_ms: i64,
    pub group_id: u8,
    pub stream_offset: u64,
    pub stream_raw_size: u64,
    pub original_size: u64,
    /// xxHash32 of the original file bytes (before preprocessing).
    pub file_checksum: u32,
    /// xxHash32 of this entry's preprocessed stream bytes (`stream_raw_size` bytes at
    /// `stream_offset` in its group's stream). `None` for entries read from a
    /// format-version-1 index, which does not store it.
    pub stream_checksum: Option<u32>,
}

/// Check the stream bytes of an entry, as sliced out of the decompressed frames,
/// before reconstructing the file from them.
///
/// `RAW` entries are restored byte-identically, so `file_checksum` (of the original)
/// applies to them directly. MCA, NBT and JSON entries are restored in a different
/// (equivalent) form than the original, so `file_checksum` cannot be compared; they
/// are checked against `stream_checksum` instead. Entries without one (version-1
/// archives) have nothing to compare and pass.
pub fn check_file_checksum(entry: &IndexEntry, stream: &[u8]) -> Result<(), SbkError> {
    let expected = if entry.group_id == Group::Raw as u8 {
        Some(entry.file_checksum)
    } else {
        entry.stream_checksum
    };
    match expected {
        Some(sum) if hash(stream) != sum => Err(SbkError::FileChecksumMismatch(entry.path.clone())),
        _ => Ok(()),
    }
}

/// Whether `check_file_checksum` has anything to compare for this entry.
pub fn has_checkable_checksum(entry: &IndexEntry) -> bool {
    entry.group_id == Group::Raw as u8 || entry.stream_checksum.is_some()
}

/// Serialize all index entries and write as a compressed stream.
/// Entries are written in the order provided (caller must sort by path first).
/// `format_version` selects the entry layout: version 2 appends `stream_checksum`,
/// version 1 does not (and drops it from `entries`).
pub fn write_index(
    entries: &[IndexEntry],
    format_version: u8,
    codec: &dyn Codec,
    level: u32,
    w: &mut impl Write,
) -> anyhow::Result<(u64, u64, u32)> {
    // Serialize raw index
    let raw = serialize_raw(entries, format_version)?;
    let raw_size = raw.len() as u64;

    // Compress using the provided codec
    let compressed = codec.compress(&raw, level)?;
    let compressed_size = compressed.len() as u64;
    let checksum = hash(&compressed);

    w.write_all(&compressed)?;

    Ok((compressed_size, raw_size, checksum))
}

fn serialize_raw(entries: &[IndexEntry], format_version: u8) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    // entry_count: u64
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for e in entries {
        let path_bytes = e.path.as_bytes();
        // path_len: u16. A longer path would wrap and make the index unreadable.
        let path_len = u16::try_from(path_bytes.len()).map_err(|_| {
            anyhow::anyhow!(
                "path is {} bytes long, but archive paths are limited to {} bytes: {}",
                path_bytes.len(),
                MAX_PATH_BYTES,
                e.path
            )
        })?;
        out.extend_from_slice(&path_len.to_le_bytes());
        out.extend_from_slice(path_bytes);
        out.extend_from_slice(&e.mtime_ms.to_le_bytes());
        out.push(e.group_id);
        out.extend_from_slice(&e.stream_offset.to_le_bytes());
        out.extend_from_slice(&e.stream_raw_size.to_le_bytes());
        out.extend_from_slice(&e.original_size.to_le_bytes());
        out.extend_from_slice(&e.file_checksum.to_le_bytes());
        if format_version >= 2 {
            let sum = e.stream_checksum.ok_or_else(|| {
                anyhow::anyhow!("index entry '{}' has no stream checksum", e.path)
            })?;
            out.extend_from_slice(&sum.to_le_bytes());
        }
    }
    Ok(out)
}

/// Maximum allowed compressed index size (256 MiB). Prevents OOM on corrupt headers.
const MAX_INDEX_COMPRESSED_SIZE: u64 = 256 * 1024 * 1024;

/// Maximum allowed raw (decompressed) index size (1 GiB). Prevents OOM decompression bombs.
const MAX_INDEX_RAW_SIZE: u32 = 1024 * 1024 * 1024;

/// Read and decompress the index block.
/// `compressed_size` bytes will be read from `r` (which should be positioned at the index start).
/// `raw_size` is the header's `index_raw_size`: decompression is bounded by it and the
/// decompressed index must have exactly that length.
pub fn read_index(
    r: &mut impl Read,
    format_version: u8,
    codec: &dyn Codec,
    compressed_size: u64,
    raw_size: u64,
    expected_checksum: u32,
) -> anyhow::Result<Vec<IndexEntry>> {
    if compressed_size > MAX_INDEX_COMPRESSED_SIZE {
        return Err(anyhow::anyhow!(
            "index compressed size {} exceeds sanity limit {}",
            compressed_size,
            MAX_INDEX_COMPRESSED_SIZE
        ));
    }
    let raw_limit = u32::try_from(raw_size)
        .ok()
        .filter(|&n| n <= MAX_INDEX_RAW_SIZE)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "index raw size {} exceeds sanity limit {}",
                raw_size,
                MAX_INDEX_RAW_SIZE
            )
        })?;
    let mut compressed = vec![0u8; compressed_size as usize];
    r.read_exact(&mut compressed)?;

    // Verify index checksum
    let checksum = hash(&compressed);
    if checksum != expected_checksum {
        return Err(SbkError::IndexChecksumMismatch.into());
    }

    // Decompress using the provided codec, bounded by the declared size.
    let raw = codec.decompress(&compressed, raw_limit)?;
    if raw.len() as u64 != raw_size {
        return Err(anyhow::anyhow!(
            "index raw size mismatch: header declares {} bytes, index decompressed to {} bytes",
            raw_size,
            raw.len()
        ));
    }

    parse_raw(&raw, format_version)
}

/// Maximum number of index entries we'll accept from an archive.
/// A world with 100 million files would be pathological; this prevents OOM on corrupt data.
const MAX_INDEX_ENTRIES: usize = 10_000_000;

fn parse_raw(data: &[u8], format_version: u8) -> anyhow::Result<Vec<IndexEntry>> {
    if data.len() < 8 {
        return Err(anyhow::anyhow!("index data too short"));
    }
    let entry_count = u64::from_le_bytes(data[0..8].try_into().unwrap()) as usize;
    if entry_count > MAX_INDEX_ENTRIES {
        return Err(anyhow::anyhow!(
            "index entry count {} exceeds sanity limit {}",
            entry_count,
            MAX_INDEX_ENTRIES
        ));
    }
    let mut entries = Vec::with_capacity(entry_count);
    let mut pos = 8;

    for _ in 0..entry_count {
        if pos + 2 > data.len() {
            return Err(anyhow::anyhow!("truncated index entry"));
        }
        let path_len = u16::from_le_bytes(data[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;

        if pos + path_len > data.len() {
            return Err(anyhow::anyhow!("truncated path in index"));
        }
        let path = String::from_utf8(data[pos..pos + path_len].to_vec())
            .map_err(|e| anyhow::anyhow!("invalid UTF-8 in path: {}", e))?;
        pos += path_len;

        let fixed_len = if format_version >= 2 { 41 } else { 37 };
        if pos + fixed_len > data.len() {
            return Err(anyhow::anyhow!("truncated index entry fields"));
        }
        let mtime_ms = i64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let group_id = data[pos];
        pos += 1;
        let stream_offset = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let stream_raw_size = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let original_size = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let file_checksum = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
        pos += 4;
        let stream_checksum = if format_version >= 2 {
            let sum = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
            pos += 4;
            Some(sum)
        } else {
            None
        };

        entries.push(IndexEntry {
            path,
            mtime_ms,
            group_id,
            stream_offset,
            stream_raw_size,
            original_size,
            file_checksum,
            stream_checksum,
        });
    }

    Ok(entries)
}

/// Validate index entries against the frame directory.
///
/// Rejects entries whose `group_id` is out of range, whose stream range
/// overflows u64, or whose stream extends past the raw data actually covered
/// by the group's frames. Callers should invoke this right after `read_index`
/// so later arithmetic (frame ranges, `Vec::with_capacity`) is safe.
pub fn validate_entries(
    entries: &[IndexEntry],
    frame_dir: &FrameDir,
    frame_size: u64,
) -> anyhow::Result<()> {
    for e in entries {
        if e.group_id > 3 {
            return Err(anyhow::anyhow!(
                "index entry '{}' has invalid group_id {}",
                e.path,
                e.group_id
            ));
        }
        let end = e
            .stream_offset
            .checked_add(e.stream_raw_size)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "index entry '{}' stream range overflows (offset {} + size {})",
                    e.path,
                    e.stream_offset,
                    e.stream_raw_size
                )
            })?;
        let frames_in_group = frame_dir.groups[e.group_id as usize].len() as u64;
        if end > frames_in_group * frame_size {
            return Err(anyhow::anyhow!(
                "index entry '{}' stream range {}..{} exceeds group {} data ({} frame(s) × {} bytes)",
                e.path,
                e.stream_offset,
                end,
                e.group_id,
                frames_in_group,
                frame_size
            ));
        }
    }
    Ok(())
}

/// Reject archive entry paths that could write outside the output directory.
///
/// Sbk only ever writes `/`-separated, relative paths, so this is deliberately
/// stricter than "does this path escape on the current OS": the same archive must
/// be refused on Linux, macOS and Windows alike.
pub fn validate_entry_path(path: &str) -> anyhow::Result<()> {
    validate_entry_path_for(path, cfg!(windows))
}

/// `windows` enables the checks that only matter when the path is joined on Windows
/// (`:` introduces a drive or an alternate data stream there, but is an ordinary
/// character in Linux file names). Separate from `validate_entry_path` so both
/// variants can be tested on any platform.
fn validate_entry_path_for(path: &str, windows: bool) -> anyhow::Result<()> {
    if path.is_empty() {
        return Err(anyhow::anyhow!("archive entry has an empty path"));
    }
    if path.contains('\0') {
        return Err(anyhow::anyhow!(
            "archive entry path contains a NUL byte: {:?}",
            path
        ));
    }
    // Sbk writes `/` only. A backslash separates path components on Windows, which
    // would allow rooted paths (`\x`, `\\server\share`) and traversal (`..\x`) there.
    if path.contains('\\') {
        return Err(anyhow::anyhow!(
            "archive entry path contains a backslash: {}",
            path
        ));
    }
    if path.starts_with('/') || std::path::Path::new(path).is_absolute() {
        return Err(anyhow::anyhow!("archive entry has absolute path: {}", path));
    }
    if path.split('/').any(|c| c == "..") {
        return Err(anyhow::anyhow!(
            "archive entry path contains '..': {}",
            path
        ));
    }
    if windows && path.contains(':') {
        return Err(anyhow::anyhow!(
            "archive entry path contains ':' (drive or stream): {}",
            path
        ));
    }
    Ok(())
}

/// Find an entry by exact path match.
pub fn find_exact<'a>(entries: &'a [IndexEntry], path: &str) -> Option<&'a IndexEntry> {
    entries.iter().find(|e| e.path == path)
}

/// Find all entries whose path matches the given glob pattern.
pub fn find_glob<'a>(
    entries: &'a [IndexEntry],
    pattern: &str,
) -> anyhow::Result<Vec<&'a IndexEntry>> {
    let pat = glob::Pattern::new(pattern).map_err(|e| SbkError::InvalidPattern {
        pattern: pattern.to_string(),
        source: e,
    })?;
    Ok(entries.iter().filter(|e| pat.matches(&e.path)).collect())
}

/// Find all entries matching any of the given glob patterns (used for extract).
pub fn find_patterns<'a>(
    entries: &'a [IndexEntry],
    patterns: &[String],
) -> anyhow::Result<Vec<&'a IndexEntry>> {
    let pats: Vec<glob::Pattern> = patterns
        .iter()
        .map(|s| {
            glob::Pattern::new(s).map_err(|e| {
                anyhow::Error::from(SbkError::InvalidPattern {
                    pattern: s.clone(),
                    source: e,
                })
            })
        })
        .collect::<anyhow::Result<_>>()?;

    Ok(entries
        .iter()
        .filter(|e| pats.iter().any(|p| p.matches(&e.path)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(path: &str, windows: bool) -> bool {
        validate_entry_path_for(path, windows).is_ok()
    }

    #[test]
    fn ordinary_relative_paths_are_accepted() {
        for windows in [false, true] {
            for p in [
                "level.dat",
                "region/r.0.0.mca",
                "datapacks/my pack/data/x.json",
                "a/b/c/d.txt",
                "file.with.dots",
                "a..b/c", // ".." inside a name is not a traversal
                "..hidden",
            ] {
                assert!(ok(p, windows), "{p:?} (windows={windows}) must be accepted");
            }
        }
    }

    #[test]
    fn parent_dir_and_absolute_paths_are_rejected_everywhere() {
        for windows in [false, true] {
            for p in [
                "../x",
                "a/../../x",
                "a/..",
                "..",
                "/etc/passwd",
                "//server/share/x", // UNC spelled with forward slashes
            ] {
                assert!(
                    !ok(p, windows),
                    "{p:?} (windows={windows}) must be rejected"
                );
            }
        }
    }

    #[test]
    fn backslashes_are_rejected_everywhere() {
        // Sbk stores `/` only. A backslash is a separator on Windows, so it would
        // allow rooted paths and traversal there; refuse it on every platform.
        for windows in [false, true] {
            for p in [
                "\\evil.txt",
                "..\\evil.txt",
                "sub\\..\\..\\evil.txt",
                "\\\\server\\share\\x",
                "a\\b",
            ] {
                assert!(
                    !ok(p, windows),
                    "{p:?} (windows={windows}) must be rejected"
                );
            }
        }
    }

    #[test]
    fn empty_and_nul_paths_are_rejected() {
        for windows in [false, true] {
            assert!(!ok("", windows));
            assert!(!ok("a\0b", windows));
        }
    }

    #[test]
    fn colon_is_rejected_only_on_windows() {
        // On Windows `C:x` is drive-relative and `f:stream` an alternate data stream.
        // On Linux a colon is just a character in a file name.
        for p in ["C:evil.txt", "C:/evil.txt", "dir/file.txt:stream", "a:b"] {
            assert!(!ok(p, true), "{p:?} must be rejected on Windows");
            assert!(ok(p, false), "{p:?} is a valid file name elsewhere");
        }
    }

    fn sample(group_id: u8, stream_checksum: Option<u32>) -> IndexEntry {
        IndexEntry {
            path: "region/r.0.0.mca".to_string(),
            mtime_ms: 1234,
            group_id,
            stream_offset: 10,
            stream_raw_size: 20,
            original_size: 30,
            file_checksum: 0xAAAA_AAAA,
            stream_checksum,
        }
    }

    #[test]
    fn v2_index_round_trips_stream_checksum() {
        let codec = crate::codec::from_algorithm(crate::format::header::Algorithm::Zstd);
        let entries = vec![sample(0, Some(0xBBBB_BBBB))];
        let mut buf = Vec::new();
        let (csz, raw, sum) = write_index(&entries, 2, &*codec, 1, &mut buf).unwrap();
        let back = read_index(&mut std::io::Cursor::new(buf), 2, &*codec, csz, raw, sum).unwrap();
        assert_eq!(back[0].stream_checksum, Some(0xBBBB_BBBB));
        assert_eq!(back[0].file_checksum, 0xAAAA_AAAA);
    }

    #[test]
    fn v1_index_has_no_stream_checksum() {
        let codec = crate::codec::from_algorithm(crate::format::header::Algorithm::Zstd);
        let entries = vec![sample(0, Some(0xBBBB_BBBB))];
        let mut buf = Vec::new();
        let (csz, raw, sum) = write_index(&entries, 1, &*codec, 1, &mut buf).unwrap();
        // v1 layout is 4 bytes per entry shorter than v2.
        let mut buf2 = Vec::new();
        let (_, raw2, _) = write_index(&entries, 2, &*codec, 1, &mut buf2).unwrap();
        assert_eq!(raw2, raw + 4);
        let back = read_index(&mut std::io::Cursor::new(buf), 1, &*codec, csz, raw, sum).unwrap();
        assert_eq!(back[0].stream_checksum, None);
    }

    #[test]
    fn writing_v2_without_stream_checksum_is_an_error() {
        let codec = crate::codec::from_algorithm(crate::format::header::Algorithm::Zstd);
        let mut buf = Vec::new();
        assert!(write_index(&[sample(0, None)], 2, &*codec, 1, &mut buf).is_err());
    }

    #[test]
    fn file_checksum_check_uses_stream_checksum_for_preprocessed_groups() {
        let stream = b"preprocessed stream bytes";
        let good = crate::checksum::hash(stream);
        for g in [0u8, 1, 2] {
            // file_checksum is of the original file and must be ignored here.
            assert!(check_file_checksum(&sample(g, Some(good)), stream).is_ok());
            let err = check_file_checksum(&sample(g, Some(good ^ 1)), stream).unwrap_err();
            assert!(matches!(err, SbkError::FileChecksumMismatch(_)));
            // Legacy (v1) entries carry nothing to compare for these groups.
            assert!(check_file_checksum(&sample(g, None), stream).is_ok());
        }
    }

    #[test]
    fn file_checksum_check_for_raw_uses_file_checksum() {
        let bytes = b"verbatim";
        let mut e = sample(3, None);
        e.file_checksum = crate::checksum::hash(bytes);
        assert!(check_file_checksum(&e, bytes).is_ok());
        e.file_checksum ^= 1;
        assert!(check_file_checksum(&e, bytes).is_err());
    }

    #[test]
    fn star_in_an_extract_pattern_also_matches_across_path_separators() {
        let entry = |path: &str| IndexEntry {
            path: path.to_string(),
            ..sample(3, None)
        };
        let entries = vec![
            entry("playerdata/a.dat"),
            entry("playerdata/old/b.dat"),
            entry("stats/c.json"),
        ];
        let matched = find_patterns(&entries, &["playerdata/*".to_string()]).unwrap();
        let paths: Vec<&str> = matched.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["playerdata/a.dat", "playerdata/old/b.dat"]);

        let matched = find_glob(&entries, "*.json").unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].path, "stats/c.json");
    }
}
