# SBK File Format & Compression Specification

## 1. Project Overview

`sbk` is a command-line tool written in Rust that compresses Minecraft Java Edition save directories into a single `.sbk` archive. The archive is significantly smaller than the original save, is not readable by Minecraft, and can be fully restored by the companion decompressor: every archived file comes back at its original relative path. The archive stores files only, so a directory that contains no archived file (an empty directory, or one whose files were all filtered out or skipped) is not recreated. Individual files or subtrees can be extracted without decompressing the entire archive.

### Goals

- Achieve better compression than `tar.xz` on a Minecraft world by exploiting Minecraft-specific data structure
- Preserve every file's **exact relative path** and **last-modified timestamp** (millisecond precision)
- Support **relative age filtering** during compression (`--max-age <ms>`): skip files whose mtime is more than N milliseconds before now
- Support **absolute timestamp filtering** during compression (`--since <timestamp>`): skip files whose mtime is below a given millisecond Unix timestamp
- Support **file pattern filtering** during compression: restrict which files are included via glob patterns
- Support **selective extraction** of individual files or subtrees by path or glob pattern
- Saturate available CPU cores during both compression and decompression
- Produce a single self-contained `.sbk` file
- Provide `sbk compress`, `sbk decompress`, `sbk extract`, `sbk info`, and `sbk verify` subcommands in one binary

### Non-goals

- Encryption
- Incremental / differential updates
- Streaming partial reads

---

## 2. Minecraft World Structure (Reference)

A Minecraft Java Edition save directory looks like this:

```
<world_name>/
  level.dat                        # gzip-compressed NBT, global world data
  level.dat_old                    # backup of level.dat
  session.lock                     # lock file (tiny)
  icon.png                         # optional world icon
  region/
    r.X.Z.mca                      # region files — the bulk of world data
  entities/
    r.X.Z.mca
  poi/
    r.X.Z.mca
  DIM-1/region/r.X.Z.mca           # Nether
  DIM1/region/r.X.Z.mca            # End
  playerdata/<uuid>.dat            # per-player gzip-compressed NBT
  advancements/<uuid>.json
  stats/<uuid>.json
  data/*.dat                       # maps, raids, villages, etc.
  datapacks/                       # optional zip files
```

### Key insight: MCA files are internally compressed with a tiny window

Each `.mca` file stores up to 1024 chunks. Each chunk is individually compressed with **zlib deflate** (or LZ4 in vanilla 24w04a+/1.20.5 when enabled). This per-chunk compression resets the LZ dictionary every few kilobytes, which is disastrous for a global compressor. The SBK pipeline strips all inner compression, sorts the raw chunk data by spatial locality, then recompresses the result as a large solid stream — giving LZMA a much larger and more repetitive window to work with.

---

## 3. File Classification

Every file that passes the compression filters is assigned to exactly one of four groups before any processing begins.

| Group ID | Name   | Matched patterns                  | Preprocessing applied                               |
|----------|--------|-----------------------------------|-----------------------------------------------------|
| 0        | `MCA`  | `**/*.mca`                        | MCA chunk decompression + Hilbert sort (see §5)     |
| 1        | `NBT`  | `**/*.dat`, `**/*.dat_old`        | Strip outer gzip layer, store raw NBT               |
| 2        | `JSON` | `**/*.json`                       | Minify (remove all insignificant whitespace)        |
| 3        | `RAW`  | everything else                   | No preprocessing, store verbatim                    |

Classification is based purely on file extension. `session.lock` falls into `RAW` and is excluded by default; pass `--include-session-lock` to override.

**Preprocessing fallback:** if MCA, NBT, or JSON preprocessing fails for a file — corrupt data, an unknown chunk compression type, a truncated zlib chunk, a chunk whose length exceeds its sectors, a non-gzip `.dat`, invalid JSON, or any `.mca` smaller than 8192 bytes (too small to hold the location and timestamp tables) — the file is reassigned to the `RAW` group (group 3) and stored verbatim. Extraction restores it byte-identically. The archive format is unchanged by this fallback; the index simply records `group_id = 3` for the affected file.

---

## 4. Compression Filters

Compression filters are evaluated during file enumeration, before classification and before any preprocessing. A file that does not pass all active filters is silently skipped — it will not appear in the archive at all and cannot be extracted later.

Filters are applied in this order:

1. **Hardcoded skip**: `session.lock` is excluded by default. Pass `--include-session-lock` to override.
2. **Relative age filter** (optional, `--max-age <ms>`): skip files whose mtime is more than N milliseconds before now.
3. **Absolute timestamp filter** (optional, `--since <timestamp>`): skip files whose mtime is below the given millisecond Unix timestamp.
4. **Pattern filter** (optional, `--exclude` or `--include`, mutually exclusive): skip files that do not match the user's pattern rules.

Filters 2 and 3 are independent and can be combined. A file must pass every active filter to be included.

### 4.1 Relative Age Filter (`--max-age <ms>`)

When `--max-age N` is provided, the compressor records the current wall-clock time once at the very start of the run (before `walkdir` traversal begins). Any file whose mtime is more than N milliseconds before that reference point is excluded.

```
cutoff_ms = now_unix_ms - N
include file if: file_mtime_ms >= cutoff_ms
```

`N` is a positive integer in **milliseconds**. It must be ≥ 1. A value of `0` is rejected at startup before any files are read. The subtraction saturates: an `N` larger than `i64::MAX` places the cutoff before every possible mtime, so it excludes nothing.

Examples:
- `--max-age 3600000` — only files modified in the last hour (3 600 000 ms)
- `--max-age 86400000` — only files modified in the last 24 hours
- `--max-age 604800000` — only files modified in the last 7 days

**Why milliseconds?** The mtime values stored in the archive index are milliseconds since the Unix epoch. Using the same unit means `--max-age` and `--since` operate on the same number line with no unit conversion, no rounding surprises, and no ambiguity about what "1 day" means across DST boundaries.

**Implementation note:** capture `now_unix_ms` once before traversal. Pass it as a plain `i64` through the pipeline so `accept()` never calls the clock itself.

### 4.2 Absolute Timestamp Filter (`--since <timestamp>`)

When `--since T` is provided, any file whose mtime is strictly less than T is excluded.

```
include file if: file_mtime_ms >= T
```

`T` is a **millisecond Unix timestamp**. There is no arithmetic against the current clock; the comparison is a direct integer comparison between the file's stored mtime and the provided value.

Examples:
- `--since 1700000000000` — include only files modified on or after 2023-11-14 22:13:20 UTC
- `--since $(date -d "2024-01-01" +%s%3N)` — shell expansion to a concrete timestamp

**Distinction from `--max-age`:**

| Flag                  | Reference point           | Argument means                                |
|-----------------------|---------------------------|-----------------------------------------------|
| `--max-age <ms>`      | Current time at run start | Duration in milliseconds to look back         |
| `--since <timestamp>` | Fixed point in time       | Millisecond Unix timestamp to compare against |

Both can be active simultaneously. A file must satisfy both:
```
file_mtime_ms >= (now_unix_ms - max_age_ms)   [if --max-age is set]
file_mtime_ms >= since_ms                      [if --since is set]
```

When both are set, the effective cutoff is `max(now_unix_ms - max_age_ms, since_ms)`, though the implementation simply checks both conditions independently and short-circuits on the first failure.

### 4.3 Pattern Filter (`--exclude` / `--include`)

These two flags are mutually exclusive. The user may specify one or more glob patterns with each flag. Patterns are matched against the file's **relative path within the world directory** using forward slashes (e.g., `region/r.0.0.mca`, `playerdata/abc123.dat`). Matching uses `glob::Pattern::matches` with its default options, so `*` matches any run of characters including `/`: `*.zip` matches `backup.zip` and `a/b/backup.zip`, and `region/*.mca` also matches `region/sub/x.mca`. There is no way to restrict `*` to a single path segment. `**` is written as a whole path component to mean "everything below" (`DIM-1/**`) or "at any depth" (`**/*.json`). Extract patterns (8.3) use the same matching.

**`--exclude <pattern> [<pattern>...]`**

Include all files by default; exclude any file whose relative path matches at least one of the provided patterns.

```
--exclude "region/*.mca"              skip every .mca file below region/, including subdirectories
--exclude "DIM-1/**" "DIM1/**"        skip Nether and End entirely
--exclude "*.dat_old"                 skip all backup dat files, at any depth
```

**`--include <pattern> [<pattern>...]`**

Exclude all files by default; include only files whose relative path matches at least one of the provided patterns.

```
--include "region/*.mca"              only .mca files below region/, including subdirectories
--include "playerdata/**" "stats/**"  only player data
--include "level.dat"                 only the root level file
```

**Mutual exclusivity:** if both `--exclude` and `--include` are specified, the CLI must reject the command immediately with a clear error message before opening any files:
```
error: --exclude and --include are mutually exclusive; use one or the other
```

**Safe multi-pattern invocation forms:** both flags use `num_args = 1..`, meaning they greedily consume subsequent arguments. This can cause the positional `world_dir` argument to be misinterpreted if placed after the flag. Three safe invocation patterns are supported:

```bash
# 1. Positional world_dir before the flag (safest — clap stops consuming at a known positional)
sbk compress world_dir --exclude "*.zip" "*.dat_old"

# 2. Repeat the flag once per pattern (always unambiguous)
sbk compress world_dir --exclude "*.zip" --exclude "*.dat_old"

# 3. Use -- to terminate option parsing, placing world_dir after it
sbk compress --exclude "*.zip" "*.dat_old" -- world_dir
```

### 4.4 `CompressOptions` Struct

```rust
pub struct CompressOptions {
    pub output:               PathBuf,
    pub threads:              usize,
    pub level:                u32,           // compression level 1–9 (mapped internally per algorithm)
    pub algorithm:            Algorithm,     // lzma2 (default) or zstd
    pub max_age:              Option<u64>,   // milliseconds; None = no relative age filter
    pub since:                Option<i64>,   // millisecond Unix timestamp; None = no absolute filter
    pub patterns:             FilterMode,
    pub include_session_lock: bool,          // if true, session.lock is not excluded
    pub quiet:                bool,          // suppress all output (progress bars + summary)
}

pub enum FilterMode {
    None,
    Exclude(Vec<glob::Pattern>),   // skip matching files
    Include(Vec<glob::Pattern>),   // skip non-matching files
}
```

### 4.5 File Acceptance Logic

```rust
pub fn accept(
    rel_path:             &str,
    mtime_ms:             i64,
    now_ms:               i64,
    max_age_ms:           Option<u64>,
    since_ms:             Option<i64>,
    filter:               &FilterMode,
    include_session_lock: bool,
) -> bool {
    // 1. Hardcoded skip (overridable)
    if !include_session_lock && rel_path == "session.lock" { return false; }

    // 2. Relative age filter
    if let Some(age) = max_age_ms {
        if mtime_ms < now_ms.saturating_sub(i64::try_from(age).unwrap_or(i64::MAX)) { return false; }
    }

    // 3. Absolute timestamp filter
    if let Some(since) = since_ms {
        if mtime_ms < since { return false; }
    }

    // 4. Pattern filter
    match filter {
        FilterMode::None               => true,
        FilterMode::Exclude(patterns)  => !patterns.iter().any(|p| p.matches(rel_path)),
        FilterMode::Include(patterns)  =>  patterns.iter().any(|p| p.matches(rel_path)),
    }
}
```

This function is pure and stateless — safe to call from multiple threads simultaneously.

### 4.6 Startup Time Capture

```rust
pub fn capture_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}
```

Call once before `walkdir` traversal. Pass `now_ms` into every `accept()` call. Never call inside the loop — all files must be compared against the same reference point.

---

## 5. Compression Algorithm

### 5.1 MCA Preprocessing — MCAP format

**Minecraft's MCA on-disk layout:**
```
Bytes 0x0000–0x0FFF   Location table:  1024 × 4-byte entries (big-endian)
                        Top 3 bytes = sector offset from file start
                        Low 1 byte  = sector count occupied by this chunk
Bytes 0x1000–0x1FFF   Timestamp table: 1024 × 4-byte Unix timestamps (big-endian, seconds)
Bytes 0x2000–EOF      Chunk data, sector-aligned (each sector = 4096 bytes):
                        [length: u32 BE]          = compressed_data_length + 1
                        [compression_type: u8]    1=gzip  2=zlib  3=none  4=lz4
                        [compressed_data: ...]
```

Slot index within the 1024-entry table: `slot = chunk_z_local * 32 + chunk_x_local`, both coordinates in [0, 31].

**Preprocessing steps for one MCA file:**

1. Parse all 1024 location table entries. Identify occupied slots (entry ≠ 0).
2. For each occupied slot: seek to `sector_offset * 4096`, read `length` (u32 BE) and `compression_type` (u8). The chunk (`4 + length` bytes) must fit in the `sector_count` sectors the location table gives it (`4 + length <= sector_count * 4096`, so a `sector_count` of 0 is also invalid); otherwise the file is damaged and preprocessing fails (the whole MCA file then falls back to `RAW`, §3). Then decompress `length - 1` bytes:
   - Type 1 (gzip): `flate2::read::MultiGzDecoder`
   - Type 2 (zlib): `flate2::Decompress` (RFC 1950). The stream must reach its end, including the Adler-32 trailer; a chunk that stops early or fails the checksum is corrupt, so preprocessing fails and the whole MCA file falls back to `RAW` storage (§3). Bytes after the stream end (sector padding) are ignored.
   - Type 3 (none): use bytes directly
   - Type 4 (LZ4, vanilla 24w04a+/1.20.5): Java LZ4Block stream framing (lz4-java `LZ4BlockOutputStream`), decoded with a pure-Rust LZ4 decoder. Each block header is `"LZ4Block"`, a token byte (high nibble `0x10` = stored, `0x20` = LZ4 block), `compressed_len` u32 LE, `decompressed_len` u32 LE and `checksum` u32 LE. As in lz4-java's `LZ4BlockInputStream`, the low token nibble is the block's compression level and `decompressed_len` may not exceed `1 << (10 + level)`, `compressed_len` and `decompressed_len` must both be zero (the end marker) or both nonzero, every block (the end marker included) must use token method `0x10` or `0x20`, an end marker's `checksum` must be zero, every block must decode to exactly `decompressed_len` bytes, and `checksum` must equal XXH32 of those bytes with seed `0x9747b28c`, masked to its low 28 bits (`& 0x0FFFFFFF`). A block that fails any of these checks is corrupt (Minecraft rejects it), so preprocessing fails and the whole MCA file falls back to `RAW` storage (§3). The original compression type is discarded; all chunks are always re-compressed as zlib on reconstruction.
   - Type with high bit set (external `.mcc` oversized chunk): not decoded inline. The whole MCA file falls back to `RAW` storage (lossless, see §3); the sibling `.mcc` file is archived verbatim anyway.
   - Unknown type: return `Err(SbkError::UnknownChunkCompression(n))` — the file then falls back to `RAW` storage (§3)
3. Read the chunk's last-saved timestamp from the timestamp table (`slot * 4` bytes into the second sector, big-endian `u32`). It is stored in the MCAP stream (§5.3) and written back on reconstruction. Timestamps of slots without a chunk are not preserved (they restore as 0).
4. Check that the chunk will be restorable: if recompressing its NBT with zlib level 6 would need more than 255 sectors (see §5.7), preprocessing fails and the whole MCA file falls back to `RAW` storage (§3). Otherwise, the archive would pass `verify` but could never be extracted.
5. Compute local coordinates: `local_x = slot % 32`, `local_z = slot / 32`.
6. Compute a **Hilbert curve index** for each chunk (see §5.2). Sort ascending. This groups spatially adjacent chunks together in the output byte stream.
7. Write the **MCAP stream** (§5.3) to an in-memory `Vec<u8>`.

Step 2 is parallelised within a single MCA file using Rayon.

Any `.mca` file smaller than 8192 bytes cannot contain the two header tables and is stored in the `RAW` group verbatim (§3) instead of being preprocessed.

### 5.2 Hilbert Curve (order 5, 32 × 32 grid)

Maps `(local_x, local_z)` ∈ [0,31]² to a 1D index in [0, 1023].

```rust
pub fn xy_to_hilbert(mut x: u32, mut z: u32) -> u32 {
    let mut d = 0u32;
    let mut s = 16u32;
    while s > 0 {
        let rx = if (x & s) > 0 { 1 } else { 0 };
        let rz = if (z & s) > 0 { 1 } else { 0 };
        d += s * s * ((3 * rx) ^ rz);
        if rz == 0 {
            if rx == 1 {
                x = s.wrapping_sub(1).wrapping_sub(x);
                z = s.wrapping_sub(1).wrapping_sub(z);
            }
            std::mem::swap(&mut x, &mut z);
        }
        s >>= 1;
    }
    d
}
```

### 5.3 MCAP Stream Format

The layout depends on the SBK header `format_version` (§6.3), not on the stream: the magic is the same for both. Preprocessing writes the `format_version` 2 layout:

```
[magic:       4 bytes]       0x4D434150  ("MCAP")
[chunk_count: u16 LE]        number of occupied chunks (0–1024)
For each chunk in ascending Hilbert order:
  [local_x:   u8]            0–31
  [local_z:   u8]            0–31
  [timestamp: u32 LE]        the chunk's last-saved time from the region's timestamp table (seconds, copied verbatim)
  [raw_len:   u32 LE]        byte length of decompressed NBT
  [nbt_data:  raw_len bytes] raw (uncompressed) NBT bytes
```

In archives with `format_version` 1 the `timestamp` field is absent from every chunk record (those archives were written before timestamps were stored). Readers MUST accept both layouts, choosing by the archive's `format_version`; chunks read from a version-1 stream restore with timestamp 0. Writers MUST write the version-2 layout and `format_version` 2, so an older reader rejects the archive up front (`UnsupportedVersion`) instead of misreading the streams.

### 5.4 NBT Preprocessing

Strip the outer gzip layer using `flate2::read::MultiGzDecoder`. Store raw NBT bytes. On reconstruction: re-wrap with `flate2::write::GzEncoder` at level 6. A `.dat`/`.dat_old` file that is not gzip-compressed falls back to `RAW` storage (§3).

### 5.5 JSON Preprocessing

Parse with `serde_json` into `serde_json::Value`, serialize compactly with `serde_json::to_vec`. Minification removes only insignificant whitespace: key order is preserved and numeric literals are reproduced with their exact original text (`serde_json` with the `preserve_order` and `arbitrary_precision` features). `serde_json` still rewrites a few number spellings (`-0` becomes `0`, `1E5` becomes `1e+5`), so the preprocessor compares the numeric literals of the input and of the minified output, outside string values, and a file in which any of them differ falls back to `RAW` storage (§3). On reconstruction: write compact bytes directly (Minecraft accepts compact JSON). Files that fail to parse as JSON, and files in which any object contains the same key more than once (compared after unescaping), also fall back to `RAW` storage: parsing into `serde_json::Value` would otherwise silently keep only the last value.

### 5.6 Frame-Based Solid Blocks

Files within the same group are concatenated into one **solid stream** and compressed together, exploiting repetition across all files in that group. The solid stream is split into fixed-size **frames** before compression. Each frame is compressed **independently**, enabling selective extraction without decompressing the full archive.

**Frame size: 16 MiB uncompressed** (`FRAME_SIZE: u64 = 16 * 1024 * 1024`). Stored in the fixed header for forward compatibility.

**Compression algorithm** is selected via `--algorithm` (default: `lzma2`):

| Algorithm | Flag value | Notes |
|-----------|-----------|-------|
| LZMA2     | `lzma2`   | `xz2::write::XzEncoder` at preset 1–9. Preset 9 uses a 64 MiB dictionary, vastly outperforming Minecraft's per-chunk 32 KB window. Best compression ratio. |
| Zstandard | `zstd`    | `zstd` crate. User level 1–9 is mapped to internal levels 3–19 (`(level * 2 + 1).min(22)`). Significantly faster compression and decompression at slightly lower ratios. |

All frames across all groups and the index block use the **same algorithm**. The algorithm is stored in the header at byte 10 and verified before any data is read.

### 5.7 MCAP Reconstruction (Decompression)

1. Validate the 4-byte magic (`MCAP`); reject any other. Read `chunk_count: u16 LE`. Reject streams with `chunk_count > 1024`.
2. Parse all `(local_x, local_z, timestamp, raw_nbt)` entries (the `timestamp` field exists only when the archive's `format_version` is ≥ 2; otherwise it is taken as 0). Reject any entry with `local_x > 31` or `local_z > 31`, and reject duplicate `(local_x, local_z)` slots.
3. **Parallel chunk re-compression** with Rayon: compress each chunk's NBT using `flate2::write::ZlibEncoder` at level 6. Set `compression_type = 2`.
4. Lay chunks out starting at sector 2. Compute `required_sectors = ceil((5 + compressed_len) / 4096)`. Zero-pad to sector boundary. A chunk requiring more than 255 sectors after recompression is a **hard error** — the MCA location table's 1-byte sector count cannot express it, so failing loudly is required instead of writing a silently corrupt region file. Compression rejects such files up front (§5.1 step 3), so this error only occurs for archives written by other implementations.
5. Build location table: for each occupied `slot = local_z * 32 + local_x`, write `[sector_offset: u24 BE | sector_count: u8]`.
6. Write the timestamp table (1024 × 4 bytes, big-endian): each chunk's `timestamp` at its slot, 0 for slots without a chunk.
7. Write all sector data. Caller restores mtime after file is closed.

---

## 6. SBK File Format Specification v1

### 6.1 Overall Layout

```
[File Magic]        8 bytes
[Fixed Header]      71 bytes
[Data Blocks]       variable   (frame data for all 4 groups, consecutive)
[Frame Directory]   variable   (written after data; offset stored in Fixed Header)
[Index Block]       variable   (written last; offset stored in Fixed Header)
```

Readers always locate the Frame Directory by seeking to `frame_dir_offset` from the Fixed Header, so its position after the data blocks is fully compatible.

All integers are **little-endian** unless explicitly noted otherwise.

### 6.2 File Magic

```
Bytes 0–7:  53 42 4B 21 56 31 0D 0A   →   "SBK!V1\r\n"
```

The `\r\n` suffix detects accidental line-ending conversion.

### 6.3 Fixed Header (bytes 8–78, 71 bytes)

```
Relative  Size  Type      Field
offset
--------  ----  --------  -----
0         1     u8        format_version          2 (written); 1 and 2 are read. 1 = index entries without stream_checksum, MCAP streams without timestamps
1         1     u8        flags                   reserved bitmask, must be 0
2         1     u8        compression_algorithm   0 = lzma2  1 = zstd  2–255 = reserved
3         4     [u8; 4]   reserved                must be 0x00000000
7         8     u64       file_count              total files stored in this archive
15        8     u64       frame_size_bytes        uncompressed frame size (= 16777216)
23        8     u64       frame_dir_offset        absolute byte offset of Frame Directory
31        8     u64       frame_dir_size          byte size of Frame Directory on disk
39        8     u64       index_offset            absolute byte offset of Index Block
47        8     u64       index_compressed_size   compressed byte size of Index Block
55        8     u64       index_raw_size          uncompressed byte size of Index Block
63        4     u32       index_checksum          xxHash32 of the compressed index bytes
67        4     u32       header_checksum         xxHash32 of bytes 0–74 (this field = 0 during compute)
```

Total on disk: 8 bytes magic + 71 bytes header = **79 bytes** before the Frame Directory.

**Computing `header_checksum`:** zero the 4 bytes at relative offset 67 (absolute bytes 75–78), compute xxHash32 over bytes 0–74 (75 bytes — covering all fields including `index_checksum` and `compression_algorithm`), write the result back at offset 67.

**Algorithm values:**

| Byte value | Algorithm | Codec used |
|-----------|-----------|------------|
| `0` | `lzma2` | `xz2::write::XzEncoder` / `xz2::read::XzDecoder` |
| `1` | `zstd`  | `zstd::stream::write::Encoder` / `zstd::stream::read::Decoder` |
| 2–255 | (reserved) | Reading must return `SbkError::UnsupportedAlgorithm(n)` |

The same algorithm applies uniformly to **all frames and the index block**. There is no per-frame algorithm field.

**Reader validation:** beyond the magic and `header_checksum`, readers reject:

- a nonzero `flags` byte
- `frame_size_bytes` of 0 or greater than 1 GiB
- any Frame Directory entry with `frame_raw_sz > frame_size_bytes`
- a `file_count` that differs from the number of index entries, or a `frame_dir_size` that differs from the byte size of the parsed Frame Directory
- a frame that decompresses to more or fewer bytes than its `frame_raw_sz`
- any `IndexEntry.path` that could escape the output directory when extracted or converted (checked for every entry that is written): empty paths, NUL bytes, backslashes (writers only ever emit `/`), absolute paths (leading `/`, including UNC `//server/share`), any `..` component, and on Windows also `:` (drive-relative paths such as `C:x` and alternate data streams). The checks are deliberately platform-independent except for `:`, which is an ordinary file-name character on Linux and macOS
- an `index_raw_size` above 1 GiB (rejected before the index is read), an `index_compressed_size` above 256 MiB, or an index that decompresses to more or fewer bytes than `index_raw_size`
- after decompressing the index, any `IndexEntry` with `group_id > 3`, with `stream_offset + stream_raw_size` overflowing `u64`, or whose byte range extends beyond the total uncompressed frame span of its group
- a stream slice that the decompressed frames cannot fill: the bytes joined from the frames of an entry's range must number exactly `stream_raw_size`

Entry paths are accepted with any control characters, which are legal in Linux file names, but they are untrusted text: wherever a path read from an archive is shown (the `info --list` tree, warnings, and error messages), control characters are displayed as escapes (`\n`, `\r`, `\t`, or `\u{hex}`; Unicode bidirectional formatting characters and line or paragraph separators are escaped the same way) and never reach the terminal raw. This also covers names read from a zip or tar archive by `convert`. This affects display only; stored names and extracted file names are unchanged.

### 6.4 Frame Directory (at `frame_dir_offset`)

Flat list of per-frame metadata for all four groups, in group order 0–3. Enables O(1) seeking to any frame.

```
For each group g in [0, 1, 2, 3]:
  [frame_count: u32]              number of frames in this group (0 if group is empty)
  For each frame f in [0 .. frame_count):
    [frame_offset:        u64]    absolute byte offset of this frame's compressed data
    [frame_compressed_sz: u32]    byte count of compressed frame data on disk
    [frame_raw_sz:        u32]    byte count after decompression (≤ frame_size_bytes)
    [frame_checksum:      u32]    xxHash32 of the compressed frame bytes
```

Per-frame entry size: 20 bytes. An empty group contributes only the 4-byte `frame_count = 0`.

### 6.5 Data Blocks

Compressed frame payloads for all groups in group order (0, 1, 2, 3), frames within each group in ascending frame-index order. `frame_offset` fields are absolute byte offsets into the file. Each frame is an independent compressed stream using the algorithm from the Fixed Header (`compression_algorithm` byte). Decompress exactly `frame_compressed_sz` bytes.

### 6.6 Index Block (at `index_offset`)

Written last so all frame offsets are known. Compressed as a single stream using the same algorithm as the data frames (from the Fixed Header). Raw (pre-compression) content:

```
[entry_count: u64]
For each IndexEntry (sorted by relative path, ascending):
  [path_len:         u16]    byte length of the UTF-8 relative path string (at most 65535; writers fail instead of truncating)
  [path:             ...]    relative path, UTF-8, forward slashes, no leading slash
  [mtime_ms:         i64]    last-modified time in milliseconds since Unix epoch
  [group_id:         u8]     0=MCA  1=NBT  2=JSON  3=RAW
  [stream_offset:    u64]    byte offset of this file's preprocessed data within its
                             group's uncompressed solid stream
  [stream_raw_size:  u64]    byte length of this file's preprocessed data
  [original_size:    u64]    original file size before any preprocessing
  [file_checksum:    u32]    xxHash32 of original file bytes (before preprocessing)
  [stream_checksum:  u32]    xxHash32 of the stream_raw_size preprocessed bytes (format_version >= 2 only)
```

Entries of `format_version` 1 archives end after `file_checksum`; readers MUST accept both layouts and treat `stream_checksum` as absent for version 1. Writers MUST write version 2. A reader that does not know a version rejects the archive (`UnsupportedVersion`) rather than misparsing the index. For `RAW` entries the stream is the file, so `stream_checksum == file_checksum`; readers compare RAW entries with `file_checksum` and ignore `stream_checksum`.

**Checking per-file checksums:** before reconstructing an entry, readers MUST hash the entry's stream bytes (as sliced from the decompressed frames) and refuse to write or emit the file on a mismatch (error `File '<path>' checksum mismatch`). `RAW` entries (group 3, including files that fell back to RAW) are restored byte-identically, so the hash is compared with `file_checksum`. MCA, NBT and JSON entries are restored in a different, equivalent form than the original (chunks are recompressed, JSON is minified, NBT is re-gzipped), so `file_checksum` cannot be compared for them; the hash is compared with `stream_checksum` instead. Version-1 entries of those groups have no `stream_checksum` and are not checked.

**Path uniqueness:** readers MUST reject an index, before writing or emitting any file, in which two entries resolve to the same path or one entry's path is a parent directory of another's (for example `a` and `a/b`). Empty and `.` components are ignored when comparing, so `x.txt` and `./x.txt` are the same path, and an entry that resolves to the output directory itself (`.`) is rejected. The comparison does not rely on the index being sorted. Paths that collide only when letter case is ignored (for example `Level.dat` and `level.dat`, or `A` and `a/b`) are distinct and accepted; `decompress` and `extract` print a warning naming two such paths (unless `--quiet`), because a case-insensitive file system would make them collide.

The index contains only files that passed all compression filters. Excluded files have no entry and cannot be extracted.

---

## 7. Threading Model

`sbk` is designed to saturate all available cores at every stage. The user controls thread count with `--threads N` (1 to 256, default: half of logical cores, min 1; values outside that range are rejected by the argument parser before any I/O). One global Rayon thread pool of size N is created once at startup via `build_global()` and reused everywhere, including nested parallel calls.

### 7.1 Compression Thread Pipeline

```
Stage 1 [single-threaded, metadata only]   — enumeration and filtering
  walkdir produces (absolute_path, relative_path, metadata) for every file.
  Entries are counted in separate classes, so the archive never has a
  silent gap: files rejected by a filter (and the output archive itself) are
  an intentional selection; symlinks, names containing a backslash,
  bytes that are not valid UTF-8, and relative paths longer than 65535 bytes
  (the limit of the index's `path_len` field) are unsupported and skipped with a warning;
  files deleted or renamed between enumeration and read are vanished and
  skipped with a warning; walkdir errors, metadata errors and read errors on
  files that passed the filters are failures (see 9.2). Relative paths are built by joining path
  components with `/` (never by rewriting backslashes, which are ordinary
  file-name characters on Unix); a file whose relative path still contains a
  backslash cannot be stored faithfully and is skipped with a warning, like a
  symlink. Index paths are UTF-8, so a path with any component that is not
  valid UTF-8 (possible on Unix) is skipped with a warning too, instead of
  being stored lossily; this keeps every index path unique and restorable
  under its original name. A relative path longer than 65535 bytes does not fit the
  index's `path_len` field and is skipped with a warning as well. If the output path lies inside world_dir,
  it is skipped during enumeration so the archive never tries to include
  itself. world_dir may itself be a symlink to a directory: it is walked like the
  directory it names and is not counted as a skipped symlink.
  Directories are traversed but never recorded: only files enter the index, and
  restoring creates a directory only as the parent of a restored file. Directory
  modification times are not stored either.
  The walk is a single thread and never reads file contents. For each file:
    a. Reads mtime_ms from metadata.
    b. Calls accept(rel_path, mtime_ms, now_ms, max_age_ms, since_ms, &filter).
       → false: counts the file as skipped by filters and moves on.
    c. Classifies the file into its group by extension and records
       (absolute path, relative path, mtime_ms).
  Each group's list is then sorted by relative path, which makes the archive
  independent of the thread count and of the order the filesystem lists files.

Stage 2 [streaming, per group]   — frame assembly + compression + writing
  For each group 0 → 3, files are processed in path-sorted order.
  Files within each group are preprocessed in parallel batches of N (= thread count),
  using Rayon par_iter(). For each file, each thread independently:
    a. Reads the file bytes from disk.
    b. Computes file_checksum = xxHash32(original_bytes).
    c. Runs the appropriate preprocessor, then computes
       stream_checksum = xxHash32(preprocessed_bytes).
    d. Returns the preprocessed bytes and the index entry fields.
  Stage 2a [parallel, per chunk within one MCA file]: inside preprocess_mca(),
  occupied chunk slots are decompressed in parallel. Results are collected,
  then sorted by Hilbert index (cheap; <= 1024 elements).
  Preprocessed bytes are drained in sorted order into a 16 MiB frame buffer.
  When the frame buffer reaches FRAME_SIZE, the frame is added to a compression batch.
  When the compression batch reaches N frames, all N are compressed in parallel
  using the selected codec and written to disk in order. This bounds peak memory to O(N × FRAME_SIZE).

Stage 3 [single-threaded, I/O bound]   — finalize
  1. Write 79 placeholder zero bytes for Fixed Header.
  2. Stream frame data for groups 0 → 3 (interleaved with Stage 2 above).
  3. Write Frame Directory (now fully known) immediately after the last frame.
  4. Compress the Index Block with the selected codec (the same algorithm as the frames); write it; record offset and sizes.
  5. Seek to byte 0. Write complete Fixed Header with all fields filled.
  6. Compute and write header_checksum.
```

**Atomic output:** compression writes to a temporary file in the output directory and atomically renames it to the final path only after the archive is complete. A failed or interrupted run never destroys an existing archive at the output path. The temporary file is synced to disk before the rename, and the output directory is synced after it on Unix (best effort), so a crash right after publication does not leave a truncated archive in place of the previous one. When the output replaces an existing regular file, the new archive takes over that file's permission bits (on Unix); a new output follows the umask. A leftover `.part` file from an interrupted run is removed and recreated, never reused or written through. If the output path is a symlink, the temporary file is created next to the link's final target (a dangling link creates it) and renamed onto it, so the link stays in place and the file it points to is replaced; the "output inside world_dir" check uses that final path.

### 7.2 Decompression / Extraction Thread Pipeline

```
Stage 1 [single-threaded]   — index and pattern matching
  • Read and validate Fixed Header (magic + header_checksum).
  • Read Frame Directory into memory.
  • Read and decompress Index Block; parse all IndexEntry records.
  • Match requested patterns against all entry paths using glob::Pattern::matches.
  • Write all zero-byte matched files up front, before any frame work.

Stage 2 [batched, parallel within each batch]   — frame decompression
  Collect all (group_id, frame_index) pairs from matched entries.
  Deduplicate. Frames are then processed in batches of N (= thread count):
  each batch's compressed bytes are read sequentially (checksum-verified),
  then decompressed in parallel. Each unique frame needed by an entry that is
  rebuilt in memory is decompressed exactly once. Streamed RAW entries (see
  Stage 3) read their own frames instead.

Stage 3 [streamed entries one at a time, others parallel per file]   — reconstruction and writing
  A RAW entry larger than one frame (stream_raw_size > frame_size_bytes) is
  streamed: after the zero-byte files and before the other entries, its frames are read,
  checksum-verified and decompressed in batches of N, and each batch is
  appended to a temporary file next to the destination while xxHash32 of the
  entry is computed. Only one batch of frames is in memory at a time, however
  large the entry is. The temporary file is renamed over the destination only
  after file_checksum matches; on a mismatch, a failure or a cancellation it is
  deleted and the destination is left as it was. A frame shared with a
  neighboring entry is decompressed once for each of them.

  All other entries are written as soon as every frame they need is
  available. Decompressed frames are evicted from memory once no unwritten
  file still needs them. An entry of at most one frame spans at most two
  frames. MCA, NBT and JSON entries are reconstructed from their whole
  preprocessed stream, so extracting one needs memory proportional to its
  stream size, plus the reconstructed output. For each such entry:
    • Slice preprocessed bytes from the available frames via slice_from_frames().
    • Compare xxHash32 of the bytes with the entry's checksum (file_checksum for
      RAW, stream_checksum for MCA/NBT/JSON; none for version-1 MCA/NBT/JSON
      entries); on mismatch fail without writing the file.
    • Call the appropriate reconstruct_*().
    • Create parent directories via a Mutex<HashSet<PathBuf>> cache.
    • Write output file.
    • Restore mtime with filetime::set_file_mtime.
  Streamed entries also create their parent directories and restore mtime.

  Streamed entries are processed one at a time, with the frames of each
  batch decompressed in parallel. Peak memory is therefore O(N x FRAME_SIZE)
  for RAW data, plus the stream and reconstructed copy of each of up to N
  MCA, NBT or JSON entries being rebuilt at once.

  `sbk verify` and `sbk convert` (SBK to zip or tar) treat the same entries
  the same way: a RAW entry larger than one frame is read in batches of N
  frames and hashed (`verify`) or copied into the output archive (`convert`)
  while xxHash32 is computed, never held whole in memory. A frame shared with a
  neighboring entry is decompressed once for each of them. `convert` compares
  the checksum as the bytes are written, so a mismatch fails the conversion and
  the `.part` file is discarded. An output that is written directly (not a
  regular file) cannot be discarded, so the entry is read and checked once
  before any of it is written. MCA, NBT and JSON
  entries are still rebuilt from their whole preprocessed stream.

Stage 3a [parallel, per chunk within one MCA reconstruction]
  Inside reconstruct_mca(), zlib re-compression of all chunks is parallel.
```

### 7.3 Thread Safety Considerations

- **File handles**: each thread writes to its own output file. No sharing.
- **Directory creation**: `Mutex<HashSet<PathBuf>>` guards `create_dir_all`. Without this, concurrent threads may race creating the same parent directory.
- **Frame cache**: decompressed frames of entries that are rebuilt in memory live in a batch-scoped cache. Frames are added as their batch is decompressed and evicted as soon as no unwritten file references them, bounding peak memory to roughly one batch of frames plus in-flight reconstructions. Streamed RAW entries (§7.2, Stage 3) bypass the cache: each of their batches is written out and dropped.
- **Skip counters**: files skipped by filters, unsupported names and vanished files are counted outside the parallel workers (during the single-threaded walk, and for files that vanish before they are read, while pass 2 drains results in order), so the counters need no synchronization.
- **Progress bars**: `indicatif::ProgressBar` is `Send + Sync`. Clone the handle and call `.inc(1)` from any thread.
- **Rayon nesting**: one global pool handles both outer (per-file) and inner (per-chunk) parallelism via work-stealing. No thread over-subscription occurs.

---

## 8. Selective Extraction Design

### 8.1 Frame Arithmetic

Given an `IndexEntry` with `stream_offset` and `stream_raw_size`:

```
start_frame = stream_offset / frame_size_bytes
start_intra = stream_offset % frame_size_bytes
end_frame   = (stream_offset + stream_raw_size - 1) / frame_size_bytes
end_intra   = (stream_offset + stream_raw_size - 1) % frame_size_bytes + 1
```

Byte ranges to slice from decompressed frames:
- Single frame (`start_frame == end_frame`): `frame[start_intra .. end_intra]`
- Start frame: `frame[start_intra .. frame_size_bytes]`
- Middle frames: `frame[0 .. frame_size_bytes]`
- End frame: `frame[0 .. end_intra]`

A file almost always fits within one 16 MiB frame. Two frames are needed only if the file straddles a frame boundary.

### 8.2 Multi-File Frame Deduplication

Stage 2 of extraction collects all `(group_id, frame_index)` pairs from all matched entries, deduplicates them into a `HashSet`, then decompresses each unique frame exactly once in parallel. (RAW entries larger than one frame are streamed instead and read their own frames; see §7.2.) Extracting 800 MCA files that happen to land in 60 frames requires the same 60 decompressions as a full decompress.

### 8.3 Glob Matching (Extraction)

Patterns for `sbk extract` follow the same glob syntax as the compression pattern filter.

```
"region/r.0.0.mca"    exact file
"region/*.mca"        all region files below region/, including subdirectories
"playerdata/**"       all player files including subdirectories
"**/*.dat"            all NBT files anywhere
"**"                  everything (equivalent to sbk decompress)
```

Every pattern other than `**` MUST match at least one index entry. If one or more do not, `sbk extract` exits with code 1 before writing any file, and the error names every unmatched pattern in the order given. This holds for any number of patterns, so a typo next to a pattern that matches is not silently ignored. `**` is exempt so that it succeeds on an empty archive, which `sbk decompress` relies on.

---

## 9. CLI Design

One binary: `sbk`

```
USAGE:
  sbk compress   <world_dir>  [OPTIONS]
  sbk decompress <file.sbk>   [OPTIONS]
  sbk extract    <file.sbk>   <pattern>...  [OPTIONS]
  sbk info       <file.sbk>   [--list]
  sbk verify     <file.sbk>
  sbk convert    <archive>    [OPTIONS]

COMPRESS OPTIONS:
  -o, --output  <file.sbk>           Default: <world_dir_name>.sbk in current dir, named after the
                                     canonical world directory (so `.` and `..` resolve to their real
                                     names). An existing directory is rejected before any file is read.
  -t, --threads <n>                  1 to 256; default: half of logical cores (min 1)
  -l, --level     <1-9>              Compression level; default 3. For zstd, mapped to 3–19 internally.
      --algorithm <lzma2|zstd>       Compression algorithm; default lzma2
      --max-age   <ms>               Skip files not modified within the last N milliseconds
      --since    <timestamp>         Skip files with mtime below this millisecond Unix timestamp
      --exclude  <pattern>...        Skip files matching any of these glob patterns
      --include  <pattern>...        Include ONLY files matching any of these glob patterns
                                     (--exclude and --include are mutually exclusive)
      --include-session-lock         Include session.lock (excluded by default)
  -q, --quiet                        Suppress progress bars, summary output, and non-fatal warnings
                                     (errors, including unreadable files, are still printed)

DECOMPRESS OPTIONS:
  -o, --output  <dir>                Default: <world_name>/ in current dir
  -t, --threads <n>                  1 to 256; default: half of logical cores (min 1)
  -q, --quiet                        Suppress progress bars, summary output, and non-fatal warnings
                                     (errors are still printed)

EXTRACT OPTIONS:
  <pattern>...                       One or more exact paths or glob patterns (required)
  -o, --output  <dir>                Default: current dir; preserves subdirectory structure
  -t, --threads <n>                  1 to 256; default: half of logical cores (min 1)
  -q, --quiet                        Suppress progress bars, summary output, and non-fatal warnings
                                     (errors are still printed)

INFO OPTIONS:
  --list                             Print full file manifest table

VERIFY OPTIONS:
  -t, --threads <n>                  1 to 256; default: half of logical cores (min 1); used for parallel frame hashing

CONVERT OPTIONS:
  <archive>                          Input: .sbk, .zip, .tar.gz, or .tar.xz — format auto-detected
  --to <format>                      Target: zip, tar.gz, tar.xz (required when input is SBK)
                                     Omit when input is zip/tar to convert to SBK automatically
  -o, --output  <file>               Default: <archive_stem>.<ext> in current dir
  -t, --threads <n>                  1 to 256; default: half of logical cores (min 1)
  -l, --level   <1-9>                Compression level for the output format; default 6
  -a, --algorithm <lzma2|zstd>       Algorithm for output SBK only; default lzma2

NOTES:
  sbk decompress is equivalent to: sbk extract <file.sbk> "**"
  sbk verify exits with code 0 on success, 1 on any checksum failure. It checks the header, index
    and all frame checksums, then decompresses all groups and checks every file's stream against
    its stored checksum (file_checksum for RAW, stream_checksum for MCA/NBT/JSON; version-1
    archives only for RAW). Every frame an entry refers to is decompressed even when no checksum
    can be compared, and a frame that fails to decompress to its declared size fails verification
    with exit code 1. Every mismatching frame (group and frame index) and every mismatching
    path is listed on stderr; a successful run prints a confirmation line on stdout.
  Files excluded during compression are absent from the archive and cannot be extracted.
  session.lock is excluded by default; use --include-session-lock to override.
  sbk convert detects the input format from the file extension (.sbk, .zip, .tar.gz, .tar.xz).
    SBK → other: streams entries in stream order (group, then stream offset) with a bounded
    frame cache, so output archive member order may differ from path order.
    A RAW entry larger than one frame is streamed in batches of frames, so memory does not
    grow with its size; MCA, NBT and JSON entries are rebuilt in memory.
    The output is finished completely (zip central directory, or tar end blocks plus the
    final gzip/xz block and trailer) and synced to disk before success is reported; a write
    error at any point, including the last byte, makes the command exit non-zero.
    The output is written to "<output>.part" in the output's directory and renamed into place
    only after it is complete and synced, so a failed conversion (corrupt frame, checksum
    mismatch, write error) leaves an existing file at the output path untouched and removes the
    partial file. If the output is a symlink, the .part file is created next to the link's final
    target and renamed onto it, so the link stays in place. An existing output that is not a
    regular file (/dev/null, a FIFO) cannot be replaced atomically and is written to directly.
    An existing regular output keeps its permission bits (on Unix); a new output follows the umask.
    Zip output needs a seekable file because each local header is patched with its final sizes;
    a pipe, FIFO or terminal is rejected before any entry is written with an error that names the
    output and points to tar.gz and tar.xz, which stream. /dev/null is seekable and accepted.
    A failed zip conversion prints only sbk's own error on stderr.
    other → SBK: extracts to a temporary directory in the output's directory (for a symlinked
    output, the directory of the link's final target), never the system temporary directory,
    so only the output drive needs free space. The directory is removed on success and on
    failure. The input is then compressed with the same pipeline as sbk compress,
    so entries it cannot store (symlinks, names containing a backslash, bytes that are not
    valid UTF-8, or paths longer than 65535 bytes) are skipped with a warning.
    SBK → zip stores each entry's mtime in an Info-ZIP extended timestamp field (header ID
    0x5455, flags 0x01, signed 32-bit Unix seconds, rounded down) so tools that read it restore
    the correct instant in any time zone. The DOS date and time next to it is the UTC wall-clock
    time, which keeps the output independent of the machine's time zone. An mtime outside the
    signed 32-bit range has only the DOS time (and one before 1970 has the 1980 default).
    zip → SBK preserves each zip entry's mtime, and rejects zip entries whose names would
    escape the extraction directory (zip-slip guard). The extended timestamp field is used when
    present. Otherwise the DOS date and time is read as UTC, so for a zip written by a tool that
    stores local time the result is offset by that tool's UTC offset.
    tar.gz/tar.xz → SBK fails, naming the entry, when an entry's path contains a ".." component
    instead of dropping it, and writes no output.
    tar.gz → SBK reads every gzip member of a multi-member gzip stream (RFC 1952), so
    entries stored after the first member are converted too.
```

### 9.1 Startup Validation (compress)

Before opening any files, validate:
1. `--max-age` value is ≥ 1 if provided. Error if 0.
2. `--since` value is a non-negative integer if provided.
3. `--exclude` and `--include` are not both present.
4. All glob patterns in `--exclude` / `--include` are syntactically valid. Error naming the first invalid pattern if any fail.
5. `--level` is in range 1–9.
6. `--algorithm` is `lzma2` or `zstd` (case-insensitive). Unknown values produce `SbkError::InvalidAlgorithm` and exit 1.
7. `world_dir` exists and is a directory.

These checks all run before the Rayon pool is created and before `walkdir` traversal begins. `capture_now_ms()` is called only after all validation passes.

### 9.2 Post-Compression Filter Summary

After the compression run completes, print:
```
Scanned 1402 files → included 1247  (155 skipped by filters)
```

When symlinks or names that cannot be stored (containing a backslash, bytes that are not valid UTF-8, or more than 65535 bytes) were skipped, the count is reported separately and is not folded into the filter count:
```
Scanned 1402 files → included 1245  (153 skipped by filters, 2 unsupported (symlinks, names with backslashes, invalid UTF-8 or more than 65535 bytes))
```

When files were deleted or renamed after enumeration and before they could be read (for example temporary save files of a running server), they are omitted from the archive, each with a warning on stderr (unless `--quiet`), and counted separately:
```
Scanned 1402 files → included 1246  (155 skipped by filters, 1 vanished (deleted or renamed before they could be read))
```

A file has vanished only when its metadata lookup or its read fails with "not found" (`ENOENT`, `io::ErrorKind::NotFound`); this includes the second read of a file that is stored RAW after its preprocessing failed. A vanished file does not fail the run. A directory below the world directory that disappears while it is being walked is skipped with the same warning; it is not a file, so it adds nothing to the counts. The world directory itself is never treated as vanished. Every other error, including permission errors and a path whose parent was replaced by a file (`ENOTDIR`), is a failure as described next.

Files that passed the filters but could not be archived (a directory that cannot be walked, metadata that cannot be read, a file that cannot be read) are not part of this summary: they fail the run. A walk or metadata error is not a failure when an `--exclude` pattern already rejects the entry (for a directory that cannot be listed, a pattern that matches `<dir>/`, such as `dir/**`). Every other such failure is collected, the `.part` file is discarded before the frame directory is written, an existing archive at the output path is left untouched, and `sbk` exits with status 1 after printing the error (also with `--quiet`) with the number of affected files and up to 20 of their paths and reasons.

If `--max-age` was used, also print the computed cutoff as an absolute timestamp:
```
--max-age 3600000 ms  →  cutoff timestamp: 1735000000000
```

If `--since` was used:
```
--since 1700000000000
```

---

## 10. Expected Compression Performance

Benchmarks on a typical survival world (~1 GB):

| Method                        | Output size     | Notes                                              |
|-------------------------------|-----------------|---------------------------------------------------|
| Raw `.tar`                    | ~1000 MB        | no compression                                    |
| `tar.gz` (gzip -9)            | ~750 MB         | per-file, small window                            |
| `tar.xz` (LZMA preset 9)      | ~640 MB         | solid, best generic baseline                      |
| **SBK lzma2 -l 9**            | **~570–610 MB** | MCA stripping + Hilbert sort + solid LZMA2        |
| **SBK zstd -l 9**             | **~590–630 MB** | same preprocessing; slightly larger, much faster  |
| **SBK zstd -l 1**             | **~640–680 MB** | fastest compress/decompress option                |

The sizes above use the stated level. The defaults are `lzma2` at level 3.

**Algorithm trade-offs:**

- `lzma2` achieves the best compression ratios at the cost of slower compression. Use for archival where space matters most.
- `zstd` compresses and decompresses significantly faster (often 3–10× on compression, 2–5× on decompression). Ratios are slightly worse, but still well ahead of `tar.xz` thanks to MCA preprocessing.
- Both algorithms benefit equally from the MCA chunk stripping and Hilbert sort preprocessing.

Using `--max-age` or `--exclude` on rarely-visited dimensions (e.g., `--exclude "DIM-1/**"`) reduces output size proportionally.
