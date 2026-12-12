# SimpleBackups Kompressor - SBK

A format-aware archiver for Minecraft worlds. `sbk` understands Minecraft's internal file formats and preprocesses them before compression, achieving significantly better ratios than generic archivers like `zip` or `7z`.

## Why sbk?

Generic archivers treat world files as opaque blobs. `sbk` doesn't:

- **MCA region files** — strips per-chunk gzip, zlib, or LZ4 compression, reorders chunks along a Hilbert curve for better spatial locality, then feeds the raw NBT stream into the compressor
- **NBT files** (`.dat`, `.dat_old`) — strips the outer gzip wrapper, stores raw NBT
- **JSON files** — minifies before compression
- All files are grouped by type and compressed together as solid archives (LZMA2 or Zstd), maximizing cross-file redundancy

The result: roughly **40–46% of original size** at `-l 9` vs. **68–74%** for zip/7z on the benchmark worlds below.

## Benchmarks

Tested on Minecraft 26.1 worlds, AMD Ryzen 7 7800X3D, 8 threads. Sizes are the compressed size as a percentage of the original:

| World size | sbk -l 3 (default) | sbk -l 9 |    7z |   zip |
|-----------:|-------------------:|---------:|------:|------:|
|   115.3 MB |              46.6% |    40.4% | 67.8% | 68.7% |
|   955.0 MB |              52.3% |    45.6% | 73.7% | 74.1% |

`sbk` uses LZMA2 here; `7z` and `zip` ran at their default levels.

See [BENCHMARK.md](BENCHMARK.md) for full results, including compression and decompression times.

## Installation

```bash
curl -fsSL https://repo.chaotictrials.de/apt-keyring.gpg \
  | sudo tee /usr/share/keyrings/chaotictrials.gpg > /dev/null
echo "deb [signed-by=/usr/share/keyrings/chaotictrials.gpg] https://repo.chaotictrials.de/deb stable main" \
  | sudo tee /etc/apt/sources.list.d/chaotictrials.list
sudo apt update
sudo apt install sbk
```

Alternatively, download the `.deb` directly from the [Releases](https://github.com/ChaoticTrials/sbk/releases) page.

Or install via `cargo`:

```bash
cargo install sbk
```

Or build from source:

```bash
cargo build --release
# binary at: target/release/sbk
```

## Usage

### Compress a world

```bash
sbk compress <world_dir> [OPTIONS]
```

| Option                   | Default                       | Description                                                                        |
|--------------------------|-------------------------------|------------------------------------------------------------------------------------|
| `-o, --output <FILE>`    | `<world_dir>.sbk`             | Output archive file (not a directory)                                              |
| `-t, --threads <N>`      | half the logical CPUs (min 1) | Worker threads                                                                     |
| `-l, --level <1–9>`      | `3`                           | Compression level                                                                  |
| `-a, --algorithm <ALG>`  | `lzma2`                       | Compression algorithm: `lzma2` or `zstd`                                           |
| `--max-age <MS>`         | —                             | Skip files not modified in the last N ms                                           |
| `--since <TIMESTAMP>`    | —                             | Skip files with mtime below Unix timestamp (ms)                                    |
| `--exclude <PATTERN>…`   | —                             | Exclude files matching glob patterns (repeatable)                                  |
| `--include <PATTERN>…`   | —                             | Include ONLY files matching glob patterns (repeatable)                             |
| `--include-session-lock` | off                           | Include `session.lock` (excluded by default)                                       |
| `-q, --quiet`            | off                           | Suppress progress bars, summary, and non-fatal warnings (errors are still printed) |

`--exclude` and `--include` are mutually exclusive.

If a file that passes the filters cannot be read, or a directory cannot be walked, `compress` exits with status 1 and does not write an archive (an existing archive at the output path is left untouched). Make the paths readable, or exclude them with `--exclude` (for a directory, a pattern such as `"dir/**"`; `--exclude` cannot be combined with `--include`), and run again. If the output is a symlink, the file it points to is replaced and the link is kept. A world directory given as a symlink is archived like the directory it names. Symlinks inside the world, file names containing a backslash, file names that are not valid UTF-8, and relative paths longer than 65,535 bytes are not supported: they are skipped with a warning and counted separately from filter skips. Only files are archived: a directory with no archived file below it, such as an empty directory, is not recreated when the archive is restored, and directory modification times are not stored. Minecraft creates the directories it needs on its own. A file that is deleted or renamed after `compress` listed it but before it was read (for example a temporary save file of a running server) is left out of the archive with a warning and counted as vanished; it does not fail the run.

#### Multi-pattern usage

Both flags accept one or more patterns in a single invocation. Three safe forms:

```bash
# 1. world_dir before the flag (most common)
sbk compress world_dir --exclude "*.zip" "*.dat_old"

# 2. Repeat the flag once per pattern
sbk compress world_dir --exclude "*.zip" --exclude "*.dat_old"

# 3. Use -- to separate world_dir from patterns when world_dir comes last
sbk compress --exclude "*.zip" "*.dat_old" -- world_dir
```

### Decompress

```bash
sbk decompress <file.sbk> [-o <dir>] [-t <threads>]
```

### Extract specific files

```bash
sbk extract <file.sbk> <pattern>... [-o <dir>]
```

Patterns are glob expressions (e.g. `region/*.mca`, `level.dat`). `*` also matches `/`, so `region/*.mca` includes `region/sub/x.mca`. If any pattern other than `**` matches no file in the archive, `extract` fails and names the unmatched patterns without writing anything.

### Show archive info

```bash
sbk info <file.sbk> [--list]
```

`--list` prints the full file manifest as a tree, with file type and size for each entry.

### Convert between SBK and standard archive formats

`sbk convert` works in both directions:

**SBK → zip / tar.gz / tar.xz**

```bash
sbk convert <file.sbk> --to <format> [-o <output>] [-t <threads>] [-l <level>]
```

```bash
sbk convert world.sbk --to zip
sbk convert world.sbk --to tar.gz -o backup.tar.gz
sbk convert world.sbk --to tar.xz -l 9
```

**zip / tar.gz / tar.xz → SBK**

```bash
sbk convert <archive> [-o <output.sbk>] [-t <threads>] [-l <level>] [-a <algo>]
```

```bash
sbk convert world.zip
sbk convert world.tar.gz -o world.sbk
sbk convert world.tar.xz --algorithm zstd
```

| Option                    | Default                           | Description                                      |
|---------------------------|-----------------------------------|--------------------------------------------------|
| `--to <format>`           | auto (sbk when input is not .sbk) | Target format: `zip`, `tar.gz`, `tar.xz`, `sbk`  |
| `-o, --output <FILE>`     | `<archive_stem>.<ext>`            | Output file path                                 |
| `-t, --threads <N>`       | half the logical CPUs (min 1)     | Worker threads                                   |
| `-l, --level <1–9>`       | `6`                               | Compression level for the output format          |
| `-a, --algorithm <ALGO>`  | `lzma2`                           | Algorithm for output SBK: `lzma2` or `zstd`      |

When converting SBK → other formats, files are reconstructed and streamed into the output archive with no temporary directory. A RAW file larger than one frame (16 MiB) is copied a batch of frames at a time, so it needs no memory proportional to its size; an MCA, NBT or JSON file is rebuilt in memory, so memory use grows with the largest of those. A checksum mismatch in such a file is found while it is written, which fails the conversion and discards the `.part` file; for an output that is written directly (see below), the file is read and checked once before it is written, which costs a second decompression of it. The archive is written to `<output>.part` and renamed into place once complete, so a failed conversion never replaces an existing file at the output path. A replaced file keeps its permissions on Unix; a new output follows the umask. If the output is a symlink, the file it points to is replaced and the link is kept. An output that is not a regular file, such as `/dev/null` or a pipe, is written to directly. Zip output must be seekable, so `--to zip` fails with an explanatory error for a pipe, FIFO, or terminal; use `--to tar.gz` or `--to tar.xz` to stream to one. In a zip, each entry's modification time is stored in the extended timestamp field, so standard tools restore it correctly in any time zone; when reading a zip, that field is preferred over the DOS time, which has no time zone and is read as UTC. Entries of about 4 GiB or more are written as ZIP64. When converting other formats → SBK, the input archive is extracted to a temporary directory next to the output (not in the system temporary directory) and then compressed with the same pipeline as `sbk compress`, so the conversion needs free space only on the drive that receives the archive: roughly the size of the unpacked input plus the archive. The temporary directory is removed when the conversion ends, whether it succeeds or fails.

### Verify integrity

```bash
sbk verify <file.sbk>
```

Checks the xxHash32 checksums of the header, the index and all frames. It then decompresses the RAW group (files stored verbatim) and checks each of those files against its stored checksum. A RAW file larger than one frame is hashed a batch of frames at a time, so verifying it needs no memory proportional to its size. MCA, NBT and JSON files are restored in an equivalent but not byte-identical form, so each is checked against the checksum of its preprocessed stream instead. Archives written before this checksum existed (format version 1) cover those files by the frame checksums only.

## SBK format

An `.sbk` file consists of:

1. **Header** (79 bytes) — magic `SBK!V1\r\n`, file counts, offsets, xxHash32 header checksum
2. **Data blocks** — four solid streams (one per file group: MCA, NBT, JSON, RAW), compressed with LZMA2 or Zstd as selected at compress time
3. **Frame directory** — per-frame offsets, sizes, and xxHash32 checksums
4. **Index block** — sorted file manifest, compressed with the same algorithm as the data blocks

All integers are little-endian. Frame size is 16 MiB uncompressed. See [SPEC.md](SPEC.md) for the full format specification.
