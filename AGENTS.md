# sbk contributor instructions

These instructions apply to the entire repository unless a more specific `AGENTS.md` in a subdirectory overrides them.

## Product

- `sbk` is a fast, format-aware archiver for Minecraft worlds. It preprocesses MCA, NBT, and JSON files before LZMA2/zstd solid compression.
- Restoring an archive must give back every file it stored. RAW files come back byte-identical; MCA, NBT, and JSON files come back in an equivalent form that Minecraft reads the same way. A file that cannot be preprocessed losslessly falls back to RAW instead of being changed or dropped.
- Archive output must be deterministic: the same world and options produce byte-identical archives regardless of thread count or filesystem enumeration order.
- Treat every `.sbk`, `.zip`, `.tar.gz`, and `.tar.xz` being read, and every name inside it, as untrusted input.

## Workflow

**Write tests first.** For every change: add the failing test, run it to confirm it fails, then implement until it passes. This applies to all work in this repository.

## Commands

```bash
# Build
cargo build
cargo build --release

# Run all tests
cargo test

# Run a single test by name
cargo test test_name
cargo test test_name -- --nocapture   # show stdout

# Run integration tests only
cargo test --test integration

# Run with the binary
cargo run -- compress <world_dir> [OPTIONS]
cargo run -- decompress <file.sbk> [-o <dir>]
cargo run -- extract <file.sbk> <pattern>... [-o <dir>]
cargo run -- info <file.sbk> [--list]
cargo run -- verify <file.sbk>
cargo run -- convert <input> [--format zip|tar.gz|tar.xz] [-o <file>]
```

## Architecture

`sbk` is a dual-crate project (`src/lib.rs` + `src/main.rs`). All modules are `pub` in `lib.rs` so integration tests in `tests/integration.rs` can import them directly.

### Compression pipeline (2 passes in `compress.rs`)

1. **Pass 1**: `walkdir` traversal (single-threaded) → metadata-only `accept()` filter → partition `FileInfo` into 4 per-group vecs, sorted by `rel_path` for determinism.
2. **Pass 2**: For each group, iterate files in chunks of `batch_size = opts.threads`: parallel `par_iter()` preprocesses each chunk (read + hash + preprocess), results are drained in sorted order into a frame buffer. Full 16 MiB frames are flushed as `flush_frame_batch()`: compress all frames in the batch in parallel using the selected codec, write in order. After all groups: write frame directory → write compressed index → seek back and overwrite the placeholder header with final checksums.

### Extraction pipeline (3 stages in `extract.rs`)

1. **Stage 1**: Read header + frame directory + index; glob-match entries against patterns; reject unsafe entry paths with `validate_entry_path()` (path traversal guard).
2. **Stage 2**: Read compressed frame bytes for each unique `(group_id, frame_index)` needed (checksum-verify each) in batches of N threads; decompress each batch in parallel using the codec from the header. Decompression is bounded by the declared `frame_raw_sz` plus one byte to detect bombs.
3. **Stage 3**: RAW entries larger than one frame are streamed before the in-memory frame loop: frames are decompressed a batch at a time, appended to a temporary file (`PartFile::create_unique`) with an incremental checksum, and the file is renamed into place only after the checksum matches. Every other file is written as soon as all its frames are available (`slice_from_frames()` → group-specific `reconstruct_*()` → write file → restore mtime with `filetime`); frames are evicted once no unwritten file needs them. MCA, NBT, and JSON entries are rebuilt from their whole preprocessed stream, so their memory scales with the entry. Zero-size entries are written before the frame loop.

`decompress.rs` is a thin wrapper that calls `extract` with `["**"]`.

### File groups and preprocessing

Extension classifies files into four groups (IDs 0–3):

| ID | Group | Extensions           | Preprocessing                                                              |
|----|-------|----------------------|-----------------------------------------------------------------------------|
| 0  | MCA   | `*.mca`              | Strip per-chunk gzip/zlib/LZ4 (type 4 = LZ4, not zstd), Hilbert-sort chunks, write MCAP stream |
| 1  | NBT   | `*.dat`, `*.dat_old` | Strip outer gzip, store raw NBT                                            |
| 2  | JSON  | `*.json`             | Minify via `serde_json` (`preserve_order` + `arbitrary_precision`)         |
| 3  | RAW   | everything else      | Verbatim                                                                   |

If preprocessing fails for a file (corrupt data, unknown chunk compression, an LZ4 block whose checksum or decoded length does not match its header, a chunk length that exceeds its sectors, external `.mcc` oversized chunks, non-gzip `.dat`, invalid JSON, or any `.mca` under 8192 bytes), the file is reassigned to RAW (group 3) and stored verbatim, a lossless fallback; the index just records group_id 3.

### MCAP format (internal, in-memory only)

MCA files that preprocess successfully are converted to MCAP (those that fail fall back to RAW, see above): `[magic:4]["MCAP"][chunk_count:u16 LE][for each chunk: local_x:u8, local_z:u8, timestamp:u32 LE, raw_len:u32 LE, nbt_data:...]` (the layout follows the archive's header `format_version`: the `timestamp` field exists from version 2 on; version 1 archives lack it, are still read, and restore timestamps as 0), chunks sorted by Hilbert index. Reconstruction re-compresses chunks with zlib at level 6 and rebuilds the MCA sector layout.

### SBK file format

```
[Magic: 8 bytes]   "SBK!V1\r\n"
[Header: 71 bytes] LE integers; byte 10 = compression_algorithm (0=lzma2, 1=zstd);
                   ends with header_checksum = xxHash32(bytes 0–74 with checksum field zeroed)
[Data Blocks]      compressed frames (lzma2 or zstd per header), groups 0–3 in order
[Frame Directory]  4 groups; each: frame_count:u32 LE, then per-frame: offset:u64 + compressed_sz:u32 + raw_sz:u32 + xxHash32:u32 (20 bytes/frame)
[Index Block]      compressed (same algorithm) list of IndexEntry sorted by path
```

`HEADER_DISK_SIZE = 79` (8 magic + 71 header fields). All integers little-endian. Frame size is always 16 MiB uncompressed (`FRAME_SIZE` in `solid/mod.rs`). The frame directory is written **after** all frame data; readers locate it via `frame_dir_offset` in the header. Header `format_version` is 2: index entries carry `file_checksum` (original bytes; compared for RAW) and `stream_checksum` (preprocessed stream; compared for MCA/NBT/JSON). Version 1 archives are still read, without `stream_checksum`. The compression algorithm (`Algorithm` enum in `format/header.rs`) is stored at byte 10 and applies uniformly to all frames and the index block.

### Key invariants

- `session.lock` is excluded by default; overridable with `--include-session-lock`.
- `--exclude` and `--include` are mutually exclusive; validated in `main.rs` before any I/O.
- `now_ms` is captured once before `walkdir` traversal via `capture_now_ms()` and passed into every `accept()` call and is never called inside the parallel loop.
- Path sorting in Pass 1 ensures byte-identical output regardless of thread count or OS filesystem ordering.
- One global Rayon thread pool is created in both `compress` and `extract`; `build_global().ok()` ignores the error if already initialized.
- `Mutex<HashSet<PathBuf>>` guards `create_dir_all` in extraction to avoid races creating the same parent directory.
- Extraction sanity-checks compressed frame size (256 MiB limit) before allocating and bounds decompression to `frame_raw_sz + 1` bytes to detect decompression bombs.
- Compression writes to a temp file in the output directory and atomically renames on success: a failed run never destroys an existing archive. The output path is skipped during enumeration if it lies inside `world_dir`.
- Readers validate `frame_size_bytes` (nonzero, ≤ 1 GiB), reject frame directory entries with `frame_raw_sz > frame_size_bytes`, and validate index entries (group_id ≤ 3, no `stream_offset + stream_raw_size` overflow, range within the group's frame span).
- Extraction processes frames in batches with eviction once no unwritten file needs them. RAW entries larger than one frame never accumulate in memory: they are streamed and checksum-verified before publication. Entries of the other groups are bounded by their own preprocessed size. Zero-size entries are written before the frame loop.
- Compression algorithm is selected via `--algorithm lzma2|zstd` (default: lzma2). The same algorithm is used for all frames and the index block. The `codec/` module provides a `Codec` trait with `Lzma2Codec` and `ZstdCodec`; callers build one `Box<dyn Codec>` and pass `&*codec` everywhere.

## Durable naming and documentation

- Name files, modules, types, functions, tests, fixtures, and commands after the behavior, domain concept, invariant, or feature they represent.
- Do not encode implementation chronology, milestones, sequencing, temporary work ownership, or development-session provenance into tracked source code or documentation.
- Do not use numbered implementation-stage names in filenames, test names, symbols, comments, doc comments, fixture names, environment variables, or user-visible text. Numbered steps that describe a format or pipeline (such as the compression passes above) are fine.
- Do not mention coding agents, chat sessions, temporary checkpoints, handoffs, or similar development-process details in tracked project content.
- Comments and doc comments must explain durable intent, non-obvious behavior, invariants, compatibility constraints, or security reasoning. Delete comments that only narrate when or why a developer happened to add the code.
- When behavior follows an external format (Anvil region files, NBT, gzip/zlib/LZ4 chunk compression), reference the upstream specification or documented contract.
- Documentation should describe the current architecture, supported behavior, known limitations, and verification procedures rather than the order in which features were built.

## User-facing text

- Never expose internal engineering references, implementation chronology, source-code locations, or planning terminology in CLI help, errors, warnings, or progress output.
- Rust doc comments on `clap` commands and fields become public `--help` output. Write them as product documentation for users.
- User-facing errors should be actionable. Technical values such as paths, versions, sizes, and checksums should remain exact when displayed.

## Language and writing style

- Use US English consistently in source code, identifiers, filenames, tests, comments, documentation, commit messages, and user-facing text: `behavior`, `color`, `initialize`, `optimize`, `normalize`, `serialize`, `canceled`, `license`, `center`.
- Do not alter third-party API names, dependency methods, format field names, quoted upstream text, fixture payloads, URLs, hashes, or identifiers whose spelling is defined externally.
- Prefer plain technical-software punctuation and concise, natural wording.
- Use straight ASCII quotes (`"` and `'`), not typographic quotes, and three ASCII periods (`...`), not the Unicode ellipsis (`…`).
- Avoid em dashes (`—`) and similarly editorial punctuation when a comma, colon, parentheses, or separate sentence reads naturally.
- Avoid marketing-like, overly polished, or AI-characteristic prose. Write like a concise developer tool.

## Rust and API quality

- Before bumping the SBK header `format_version`, check whether the current version has been released (`git tag`). Bump only when the current value is in a release; otherwise extend the unreleased version. Every bump keeps older versions readable and gets a round-trip test plus a fixture for the older version.
- Prefer typed domain models over loosely related strings and booleans when invalid combinations can otherwise be represented.
- Use `Result` and typed errors for recoverable failures. Do not add production `unwrap`, `expect`, `panic!`, `todo!`, or `dbg!` calls without a compelling invariant and an explicit justification. Never index, slice, or allocate from an untrusted length before validating it.
- Keep public APIs minimal. Modules are `pub` in `lib.rs` so integration tests can reach them, but do not make an item public solely to make a test easier.
- Do not duplicate security or path-validation logic. Reuse `validate_entry_path()` and the existing reader validation instead of writing a second copy.
- Do not weaken a production safety rule to make a test pass.

## Archive and filesystem safety

- Extraction and conversion must reject path traversal, absolute paths, Windows path forms, and writes outside the output directory.
- Bound every allocation and decompression driven by archive data before untrusted input can exhaust disk or memory.
- A checksum mismatch is a hard failure; never write or emit the mismatching file.
- Write archives to a temporary file and publish them atomically. A failed run must never destroy an existing archive.

## Tests and fixtures

- Test names must state the behavior or invariant under test. A reader should understand the purpose without consulting project history.
- Integration-test filenames must describe the covered subsystem or workflow, not when the test was introduced.
- Fixtures should be minimal, deterministic, and reviewable. Do not derive general format behavior from one real-world sample; implement the documented format and use samples only as validation.
- When fixing a bug, add or strengthen a regression test.

## Validation

Before declaring repository changes complete, run the checks relevant to the touched code. For normal Rust changes, the expected baseline is:

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Inside the autonomous issue workflow, every compiling Cargo command runs through the coordination helper described in `.claude/rules/sbk-issue-workflow.md`.

If CLI definitions or help text changed, also inspect the affected help output, including the top-level command when relevant:

```bash
cargo run -- --help
```

If a required manual acceptance step cannot run because of an external environment limitation, report the exact blocker. Do not reinterpret an implementation failure as an environment limitation.

## Benchmarks

`BENCHMARK.md` is generated; never edit it directly. Run `./benchmark.sh` to regenerate it. The script builds a release binary, runs all tools against worlds in `test-worlds/benchmark-worlds.zip`, and writes results to `BENCHMARK.md`.

To add new benchmark variants (for example a new algorithm or flag), edit `benchmark.sh`.

## Before merging any change

1. **Spec relevance**: check whether the change affects `SPEC.md`. Update it if any of these are touched:
   - SBK file format (magic, header layout, frame directory, index structure)
   - Filter semantics (`accept()` signature, `CompressOptions` fields, session.lock behavior)
   - CLI flags or their default values
   - Threading model, frame size, or compression algorithm

2. **Test coverage**: check whether the change needs new or updated tests:
   - New CLI flags need at least one integration test exercising the flag
   - New error paths (security guards, validation) need a test that triggers the error
   - Format changes need a round-trip test
   - Bug fixes need a regression test if one doesn't already exist

## Git hygiene

- Keep the working tree understandable and intentional. Do not commit scratch files, temporary checkpoints, generated debugging notes, or agent handoff documents.
- Do not create, rename, or delete branches, rewrite existing commits, force-push, or otherwise alter published history unless the user explicitly asks for that operation.
- Preserve unrelated user changes.
- Commit messages must describe the delivered feature or fix in durable product terms, not implementation chronology or agent activity.
- Write one line and stop. A commit message is its subject: no body, no explanation of the reasoning, no summary of what changed. The diff says what changed and the code's own comments say why.
- A commit produced with the help of an AI model must carry a `Co-Authored-By:` trailer naming that model, after one blank line. This holds for every model and every tool that drives one, including those whose own defaults leave the trailer out: add it without being asked. Name the model and use its vendor's no-reply address, in the form this repository's history already uses, such as `Co-Authored-By: Claude Opus 5.5 <noreply@anthropic.com>` or `Co-Authored-By: Codex <codex@openai.com>`.
- That trailer is the only thing that may follow the subject. Never add a session, chat, transcript, or agent link of any kind, in any trailer or footer.
- Before finishing a change, check `git status` and report any intentionally uncommitted files.
- Use Conventional Commit-style subjects where they fit naturally, such as `feat:`, `fix:`, `refactor:`, `docs:`, `test:`, `chore:`, or `ci:`.
- Do not use implementation-stage numbers, planning references, WIP/checkpoint wording, session provenance, or temporary milestone names in commit subjects or bodies.
- Commit a change as soon as that change is finished, with its tests, its documentation, and the checks relevant to it. Finished work is not carried forward uncommitted to be sorted out later.
- Do not build several changes at once and divide the result into commits afterwards. A commit assembled that way was never verified on its own, and changes that grew together share lines and cannot be separated cleanly.
- Preserve meaningful feature boundaries in history. Do not squash unrelated changes together merely to make the history shorter.
