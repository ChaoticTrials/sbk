use crate::checksum::hash;
use crate::classify::Group;
use crate::codec::Codec;
use crate::display::escape_control_chars;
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
    match expected_checksum(entry) {
        Some(_) => check_streamed_checksum(entry, hash(stream)),
        None => Ok(()),
    }
}

/// Like [`check_file_checksum`], for a stream whose xxHash32 (`actual`) was
/// computed while it was written out, so the bytes are no longer in memory.
pub fn check_streamed_checksum(entry: &IndexEntry, actual: u32) -> Result<(), SbkError> {
    match expected_checksum(entry) {
        Some(sum) if actual != sum => Err(SbkError::FileChecksumMismatch(entry.path.clone())),
        _ => Ok(()),
    }
}

fn expected_checksum(entry: &IndexEntry) -> Option<u32> {
    if entry.group_id == Group::Raw as u8 {
        Some(entry.file_checksum)
    } else {
        entry.stream_checksum
    }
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
/// decompressed index must have exactly that length (the codec enforces it).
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

    // The codec bounds decompression by the declared size and rejects any other length.
    let raw = codec.decompress(&compressed, raw_limit)?;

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
/// by the group's frames. Also rejects an index in which two entries name the
/// same path, or one entry's path is a directory prefix of another's, because
/// such an index cannot be restored to a single consistent tree. Callers should
/// invoke this right after `read_index` so later arithmetic (frame ranges,
/// `Vec::with_capacity`) is safe and before any file is written.
pub fn validate_entries(
    entries: &[IndexEntry],
    frame_dir: &FrameDir,
    frame_size: u64,
) -> anyhow::Result<()> {
    for e in entries {
        if e.group_id > 3 {
            return Err(anyhow::anyhow!(
                "index entry '{}' has invalid group_id {}",
                escape_control_chars(&e.path),
                e.group_id
            ));
        }
        let end = e
            .stream_offset
            .checked_add(e.stream_raw_size)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "index entry '{}' stream range overflows (offset {} + size {})",
                    escape_control_chars(&e.path),
                    e.stream_offset,
                    e.stream_raw_size
                )
            })?;
        let frames_in_group = frame_dir.groups[e.group_id as usize].len() as u64;
        if end > frames_in_group * frame_size {
            return Err(anyhow::anyhow!(
                "index entry '{}' stream range {}..{} exceeds group {} data ({} frame(s) × {} bytes)",
                escape_control_chars(&e.path),
                e.stream_offset,
                end,
                e.group_id,
                frames_in_group,
                frame_size
            ));
        }
    }
    match find_path_conflict(entries, false) {
        None => Ok(()),
        Some(PathConflict::Root { path }) => Err(anyhow::anyhow!(
            "archive entry path '{}' names the output directory itself",
            escape_control_chars(path)
        )),
        Some(PathConflict::Duplicate { first, second }) if first == second => Err(anyhow::anyhow!(
            "archive lists the path '{}' more than once",
            escape_control_chars(first)
        )),
        Some(PathConflict::Duplicate { first, second }) => Err(anyhow::anyhow!(
            "archive paths '{}' and '{}' refer to the same file",
            escape_control_chars(first),
            escape_control_chars(second)
        )),
        Some(PathConflict::FileAndDirectory { file, nested }) => Err(anyhow::anyhow!(
            "archive path '{}' is both a file and a directory (it contains '{}')",
            escape_control_chars(file),
            escape_control_chars(nested)
        )),
    }
}

/// Describe two entries that collide only because letter case is ignored, or
/// `None` if there are none.
///
/// Such paths are distinct on a case-sensitive file system (the usual case on
/// Linux) but collide on a case-insensitive one (default on Windows and macOS),
/// where one file would silently replace the other or extraction would fail.
/// This is not an error, since the archive itself is consistent; callers report
/// it. Call it after `validate_entries`, so any conflict found here is caused by
/// letter case alone.
pub fn case_collision_warning(entries: &[IndexEntry]) -> Option<String> {
    let detail = match find_path_conflict(entries, true)? {
        PathConflict::Duplicate { first, second } => format!(
            "archive paths '{}' and '{}' differ only by letter case",
            escape_control_chars(first),
            escape_control_chars(second)
        ),
        PathConflict::FileAndDirectory { file, nested } => format!(
            "archive path '{}' is a file, but '{}' needs a directory of the same name apart from letter case",
            escape_control_chars(file),
            escape_control_chars(nested)
        ),
        PathConflict::Root { path } => format!(
            "archive entry path '{}' names the output directory itself",
            escape_control_chars(path)
        ),
    };
    Some(format!(
        "{detail}; on a case-insensitive file system they collide, so extraction may overwrite a file or fail"
    ))
}

enum PathConflict<'a> {
    /// An entry resolves to the output directory itself (`.`, `./`).
    Root { path: &'a str },
    /// Two entries resolve to the same path.
    Duplicate { first: &'a str, second: &'a str },
    /// `file` is an entry and also a parent directory of `nested`.
    FileAndDirectory { file: &'a str, nested: &'a str },
}

/// How two entry paths relate once empty and `.` components are dropped.
enum PathRelation {
    /// The same sequence of components.
    Same,
    /// The first path is a proper parent directory of the second.
    ParentOf,
    /// The second path is a proper parent directory of the first.
    ChildOf,
    /// Neither contains the other; carries their sort order.
    Apart(std::cmp::Ordering),
}

fn components(path: &str) -> impl Iterator<Item = &str> {
    path.split('/').filter(|c| !c.is_empty() && *c != ".")
}

fn compare_components(a: &str, b: &str, fold: bool) -> std::cmp::Ordering {
    if fold {
        a.chars()
            .flat_map(char::to_lowercase)
            .cmp(b.chars().flat_map(char::to_lowercase))
    } else {
        a.cmp(b)
    }
}

/// Compare two paths component by component. Does not allocate.
fn relate_paths(a: &str, b: &str, fold: bool) -> PathRelation {
    let (mut a, mut b) = (components(a), components(b));
    loop {
        match (a.next(), b.next()) {
            (None, None) => return PathRelation::Same,
            (None, Some(_)) => return PathRelation::ParentOf,
            (Some(_), None) => return PathRelation::ChildOf,
            (Some(x), Some(y)) => match compare_components(x, y, fold) {
                std::cmp::Ordering::Equal => {}
                other => return PathRelation::Apart(other),
            },
        }
    }
}

/// First conflict between entry paths, or `None`.
///
/// Paths are compared as the file system resolves them when joined onto the output
/// directory: empty and `.` components change nothing. With `fold`, letter case is
/// ignored. The index is untrusted, so sorting is not assumed. The work is linear in
/// the total path length and the memory proportional to the entry count, however
/// long or deeply nested the paths are, because an index may be up to 1 GiB.
fn find_path_conflict(entries: &[IndexEntry], fold: bool) -> Option<PathConflict<'_>> {
    if let Some(e) = entries
        .iter()
        .find(|e| components(&e.path).next().is_none())
    {
        return Some(PathConflict::Root { path: &e.path });
    }
    match find_path_conflict_hashed(entries, fold) {
        Ok(found) => found,
        Err(HashCollision) => find_path_conflict_sorted(entries, fold),
    }
}

/// Two different paths produced the same 64-bit hash.
struct HashCollision;

/// Keyed multiply-xor hash over a path's normalized components. The key is random
/// per process, so an archive cannot be crafted to collide. Every hash hit is
/// verified against the real paths, so a collision can only cost time, never
/// produce a wrong answer.
struct PathHash {
    seed: u64,
    multiplier: u64,
    fold: bool,
}

impl PathHash {
    fn new(fold: bool) -> Self {
        use std::hash::BuildHasher;
        let state = std::hash::RandomState::new();
        PathHash {
            seed: state.hash_one(0u8),
            multiplier: state.hash_one(1u8) | 1,
            fold,
        }
    }

    #[inline]
    fn feed(&self, h: u64, byte: u8) -> u64 {
        (h ^ u64::from(byte)).wrapping_mul(self.multiplier)
    }

    /// Extend `h` by one component. `/` cannot occur inside a component, so
    /// `ab` and `a/b` hash differently. With folding, the lowercase form of the
    /// component is hashed as UTF-8, which keeps ASCII and non-ASCII spellings
    /// of the same letters (such as the Kelvin sign and `k`) equal.
    fn component(&self, mut h: u64, component: &str) -> u64 {
        h = self.feed(h, b'/');
        if !self.fold {
            for &b in component.as_bytes() {
                h = self.feed(h, b);
            }
        } else if component.is_ascii() {
            for &b in component.as_bytes() {
                h = self.feed(h, b.to_ascii_lowercase());
            }
        } else {
            for c in component.chars().flat_map(char::to_lowercase) {
                let mut buf = [0u8; 4];
                for &b in c.encode_utf8(&mut buf).as_bytes() {
                    h = self.feed(h, b);
                }
            }
        }
        h
    }

    /// Spread the bits of a running hash before it is used as a table key.
    fn finish(h: u64) -> u64 {
        let mut z = h ^ (h >> 30);
        z = z.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z ^= z >> 27;
        z = z.wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Each normalized component of `path` with the byte offset where it ends.
fn components_with_end(path: &str) -> impl Iterator<Item = (&str, usize)> {
    let mut pos = 0;
    path.split('/').filter_map(move |c| {
        let end = pos + c.len();
        pos = end + 1;
        (!c.is_empty() && c != ".").then_some((c, end))
    })
}

/// Pass 1 hashes every entry path into a table and reports the first duplicate.
/// Pass 2 looks up every proper parent directory of every entry. A bit filter in
/// front of the table keeps the common miss cheap, since most prefixes are not
/// entries. Callers must have rejected entries without components.
fn find_path_conflict_hashed(
    entries: &[IndexEntry],
    fold: bool,
) -> Result<Option<PathConflict<'_>>, HashCollision> {
    use std::collections::HashMap;
    use std::collections::hash_map::Entry;

    let hasher = PathHash::new(fold);
    let filter_bits = (entries.len().max(1) * 8).next_power_of_two().max(64);
    let filter_mask = filter_bits as u64 - 1;
    let mut filter = vec![0u64; filter_bits / 64];
    let mut files: HashMap<u64, usize> = HashMap::with_capacity(entries.len());

    for (i, e) in entries.iter().enumerate() {
        let mut h = hasher.seed;
        for (c, _) in components_with_end(&e.path) {
            h = hasher.component(h, c);
        }
        let key = PathHash::finish(h);
        match files.entry(key) {
            Entry::Occupied(o) => {
                let first = entries[*o.get()].path.as_str();
                return match relate_paths(first, &e.path, fold) {
                    PathRelation::Same => Ok(Some(PathConflict::Duplicate {
                        first,
                        second: &e.path,
                    })),
                    _ => Err(HashCollision),
                };
            }
            Entry::Vacant(v) => {
                v.insert(i);
                let bit = (key & filter_mask) as usize;
                filter[bit / 64] |= 1 << (bit % 64);
            }
        }
    }

    for e in entries {
        let path = e.path.as_str();
        let mut components = components_with_end(path).peekable();
        let mut h = hasher.seed;
        while let Some((c, end)) = components.next() {
            h = hasher.component(h, c);
            if components.peek().is_none() {
                break; // the full path is not its own parent
            }
            let key = PathHash::finish(h);
            let bit = (key & filter_mask) as usize;
            if filter[bit / 64] & (1 << (bit % 64)) == 0 {
                continue;
            }
            if let Some(&idx) = files.get(&key) {
                let file = entries[idx].path.as_str();
                return match relate_paths(file, &path[..end], fold) {
                    PathRelation::Same => {
                        Ok(Some(PathConflict::FileAndDirectory { file, nested: path }))
                    }
                    _ => Err(HashCollision),
                };
            }
        }
    }
    Ok(None)
}

/// Reference implementation of `find_path_conflict`, by sorting.
///
/// Paths are compared as the file system resolves them when joined onto the output
/// directory: empty and `.` components change nothing. With `fold`, letter case is
/// ignored. Needs memory proportional to the entry count only, but the sort costs
/// O(total path bytes * log entries) with a high constant, which is too slow for the
/// largest accepted indexes; it is used only if the hashed check meets a hash
/// collision, and as the specification the hashed check is tested against.
///
/// Entries are sorted by their component sequence, where a parent directory sorts
/// immediately before everything below it. A parent and a path below it are then
/// either adjacent or separated only by other paths below that parent, so comparing
/// neighbors finds every duplicate and every file/directory conflict. The sort is
/// stable, which keeps the result deterministic for a given index.
fn find_path_conflict_sorted(entries: &[IndexEntry], fold: bool) -> Option<PathConflict<'_>> {
    use std::cmp::Ordering;

    if let Some(e) = entries
        .iter()
        .find(|e| components(&e.path).next().is_none())
    {
        return Some(PathConflict::Root { path: &e.path });
    }
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by(
        |&i, &j| match relate_paths(&entries[i].path, &entries[j].path, fold) {
            PathRelation::Same => Ordering::Equal,
            PathRelation::ParentOf => Ordering::Less,
            PathRelation::ChildOf => Ordering::Greater,
            PathRelation::Apart(o) => o,
        },
    );
    order.windows(2).find_map(|w| {
        let (x, y) = (entries[w[0]].path.as_str(), entries[w[1]].path.as_str());
        match relate_paths(x, y, fold) {
            PathRelation::Same => Some(PathConflict::Duplicate {
                first: x,
                second: y,
            }),
            PathRelation::ParentOf => Some(PathConflict::FileAndDirectory { file: x, nested: y }),
            _ => None,
        }
    })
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
            escape_control_chars(path)
        ));
    }
    if path.starts_with('/') || std::path::Path::new(path).is_absolute() {
        return Err(anyhow::anyhow!(
            "archive entry has absolute path: {}",
            escape_control_chars(path)
        ));
    }
    if path.split('/').any(|c| c == "..") {
        return Err(anyhow::anyhow!(
            "archive entry path contains '..': {}",
            escape_control_chars(path)
        ));
    }
    if windows && path.contains(':') {
        return Err(anyhow::anyhow!(
            "archive entry path contains ':' (drive or stream): {}",
            escape_control_chars(path)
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

/// Entries selected by a set of extract patterns, plus the patterns that
/// selected nothing.
pub struct PatternMatches<'a> {
    /// Entries matching at least one pattern, in index order.
    pub entries: Vec<&'a IndexEntry>,
    /// Patterns, in the order given, that matched no entry at all.
    pub unmatched: Vec<&'a str>,
}

/// Find all entries matching any of the given glob patterns (used for extract)
/// and report which patterns matched nothing.
pub fn find_patterns<'a>(
    entries: &'a [IndexEntry],
    patterns: &'a [String],
) -> anyhow::Result<PatternMatches<'a>> {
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

    let mut pattern_matched = vec![false; pats.len()];
    let mut selected = Vec::new();
    for entry in entries {
        let mut hit = false;
        for (pat, matched) in pats.iter().zip(pattern_matched.iter_mut()) {
            if pat.matches(&entry.path) {
                *matched = true;
                hit = true;
            }
        }
        if hit {
            selected.push(entry);
        }
    }
    let unmatched = patterns
        .iter()
        .zip(&pattern_matched)
        .filter(|(_, matched)| !**matched)
        .map(|(pattern, _)| pattern.as_str())
        .collect();
    Ok(PatternMatches {
        entries: selected,
        unmatched,
    })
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
    fn streamed_checksum_check_applies_the_same_rules_as_the_buffered_check() {
        let stream = b"bytes hashed while being written";
        let actual = crate::checksum::hash(stream);
        for g in 0u8..=3 {
            let mut e = sample(g, Some(actual));
            e.file_checksum = actual;
            assert!(check_streamed_checksum(&e, actual).is_ok());
            let mut wrong = e.clone();
            wrong.file_checksum ^= 1;
            wrong.stream_checksum = wrong.stream_checksum.map(|s| s ^ 1);
            assert!(matches!(
                check_streamed_checksum(&wrong, actual),
                Err(SbkError::FileChecksumMismatch(_))
            ));
            assert_eq!(
                check_streamed_checksum(&wrong, actual).is_err(),
                check_file_checksum(&wrong, stream).is_err()
            );
        }
        assert!(check_streamed_checksum(&sample(0, None), actual).is_ok());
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

    fn entries_at(paths: &[&str]) -> Vec<IndexEntry> {
        paths
            .iter()
            .map(|p| IndexEntry {
                path: p.to_string(),
                ..sample(3, None)
            })
            .collect()
    }

    fn conflict_free(paths: &[&str]) -> bool {
        use crate::format::frame_dir::{FrameDir, FrameEntry};
        let mut fd = FrameDir::new();
        fd.groups[3].push(FrameEntry {
            frame_offset: 79,
            frame_compressed_sz: 1,
            frame_raw_sz: 30,
            frame_checksum: 0,
        });
        validate_entries(&entries_at(paths), &fd, 1 << 24).is_ok()
    }

    #[test]
    fn file_and_directory_conflicts_are_found_when_other_entries_sort_between() {
        // In byte order `a-b` sorts between `a` and `a/b`, so the pair is not adjacent.
        assert!(!conflict_free(&["a", "a-b", "a/b"]));
        // An index is untrusted and may not be sorted at all.
        assert!(!conflict_free(&["a/b/c", "x", "a/b"]));
        assert!(!conflict_free(&["a/b", "a"]));
        assert!(!conflict_free(&["x", "x"]));
        assert!(conflict_free(&["a", "a-b", "a.d/x", "ab/c"]));
    }

    #[test]
    fn case_collision_is_reported_without_being_an_error() {
        let entries = entries_at(&["Region/r.0.0.mca", "region/r.0.0.mca", "other"]);
        let warning = case_collision_warning(&entries).unwrap();
        assert!(warning.contains("Region/r.0.0.mca") && warning.contains("region/r.0.0.mca"));
        assert!(conflict_free(&["Region/r.0.0.mca", "region/r.0.0.mca"]));
        assert!(case_collision_warning(&entries_at(&["a", "b", "c/d"])).is_none());
    }

    #[test]
    fn deeply_nested_maximum_length_paths_are_checked_quickly() {
        // A u16 path length allows ~32K components per path. Hashing every prefix of
        // each path separately would take minutes here.
        let deep = "a/".repeat(32_700);
        let paths: Vec<String> = (0..60).map(|i| format!("{deep}f{i}")).collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let started = std::time::Instant::now();
        assert!(conflict_free(&refs));
        assert!(case_collision_warning(&entries_at(&refs)).is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "path conflict check is too slow: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn many_deep_paths_without_a_shared_prefix_need_no_per_component_memory() {
        // Each path has its own first component, so a tree of components would need
        // one node per component (millions here). The check only keeps one index per entry.
        let deep = "a/".repeat(32_700);
        let paths: Vec<String> = (0..300).map(|i| format!("d{i}/{deep}f")).collect();
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let started = std::time::Instant::now();
        assert!(conflict_free(&refs));
        assert!(case_collision_warning(&entries_at(&refs)).is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "path conflict check is too slow: {:?}",
            started.elapsed()
        );
    }

    /// Deterministic pseudo-random order, so a sorted input cannot hide a slow check.
    fn shuffled(mut v: Vec<String>) -> Vec<String> {
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for i in (1..v.len()).rev() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.swap(i, (x % (i as u64 + 1)) as usize);
        }
        v
    }

    #[test]
    fn many_shuffled_paths_are_checked_quickly() {
        let paths = shuffled(
            (0..150_000)
                .map(|i| format!("r{}/s{}/t{}/u{}/f{i}", i % 7, i % 101, i % 13, i % 3))
                .collect(),
        );
        let refs: Vec<&str> = paths.iter().map(String::as_str).collect();
        let started = std::time::Instant::now();
        assert!(conflict_free(&refs));
        assert!(case_collision_warning(&entries_at(&refs)).is_none());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "path conflict check is too slow: {:?}",
            started.elapsed()
        );
    }

    fn describe(c: Option<PathConflict<'_>>) -> Option<(&'static str, String, String)> {
        c.map(|c| match c {
            PathConflict::Root { path } => ("root", path.to_string(), String::new()),
            PathConflict::Duplicate { first, second } => {
                ("dup", first.to_string(), second.to_string())
            }
            PathConflict::FileAndDirectory { file, nested } => {
                ("dir", file.to_string(), nested.to_string())
            }
        })
    }

    #[test]
    fn hashed_and_sorted_conflict_checks_agree() {
        let cases: &[&[&str]] = &[
            &["a", "a-b", "a.d/x", "ab/c", "a b"],
            &["a", "a-b", "a/b"],
            &["a/b", "a"],
            &["x", "x"],
            &["./x", "x"],
            &["d//f", "d/f"],
            &["a/b/c", "x", "a/b"],
            &["A", "a/b"],
            &["a/b", "A"],
            &["Level.dat", "level.dat"],
            &["\u{212a}", "k"],
            &["\u{1c5}x", "\u{1c6}x"],
            &["a/B/c", "a/b/c"],
            &["a/b/c/d", "a/b/c/d/e", "a/b/c"],
            &["only"],
            &[],
        ];
        for fold in [false, true] {
            for paths in cases {
                let entries = entries_at(paths);
                let hashed = find_path_conflict_hashed(&entries, fold).ok().unwrap();
                let sorted = find_path_conflict_sorted(&entries, fold);
                // Both report a conflict of the same kind, or neither does. Which pair
                // is named may differ when several conflicts exist.
                assert_eq!(
                    describe(hashed).map(|d| d.0),
                    describe(sorted).map(|d| d.0),
                    "{paths:?} fold={fold}"
                );
            }
        }
    }

    #[test]
    fn entries_naming_the_output_directory_are_conflicts() {
        for p in [".", "./", "./.", "//"] {
            assert!(!conflict_free(&["b", p]), "{p:?}");
            assert!(!conflict_free(&[p, "b"]), "{p:?}");
        }
    }

    #[test]
    fn titlecase_letters_are_folded_for_case_collisions() {
        // U+01C5 is a titlecase letter that lowercases to U+01C6.
        let w = case_collision_warning(&entries_at(&["\u{1c5}x", "\u{1c6}x"]));
        assert!(w.is_some());
    }

    #[test]
    fn case_collision_warning_describes_file_and_directory_pairs_accurately() {
        let w = case_collision_warning(&entries_at(&["A", "a/b"])).unwrap();
        assert!(w.contains("'A'") && w.contains("'a/b'"));
        assert!(!w.contains("differ only by letter case"), "{w}");
        let w = case_collision_warning(&entries_at(&["a/b", "A"])).unwrap();
        assert!(w.contains("'A'") && w.contains("'a/b'"));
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
        let patterns = ["playerdata/*".to_string()];
        let matched = find_patterns(&entries, &patterns).unwrap();
        let paths: Vec<&str> = matched.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["playerdata/a.dat", "playerdata/old/b.dat"]);

        let matched = find_glob(&entries, "*.json").unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].path, "stats/c.json");
    }

    #[test]
    fn find_patterns_reports_patterns_that_matched_no_entry() {
        let entry = |path: &str| IndexEntry {
            path: path.to_string(),
            ..sample(3, None)
        };
        let entries = vec![entry("a.txt"), entry("sub/b.txt")];
        let patterns = ["a.txt".to_string(), "nope".to_string(), "x/*".to_string()];

        let matches = find_patterns(&entries, &patterns).unwrap();

        let paths: Vec<&str> = matches.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, ["a.txt"]);
        assert_eq!(matches.unmatched, ["nope", "x/*"]);
    }
}
