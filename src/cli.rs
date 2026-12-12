use std::path::PathBuf;

use clap::{Parser, Subcommand};

fn threads_for_parallelism(n: usize) -> usize {
    (n / 2).max(1)
}

/// Upper bound for `--threads`. Each worker holds a file and up to a frame in
/// memory per batch, so an unbounded count could exhaust memory.
pub const MAX_THREADS: usize = 256;

fn default_threads() -> usize {
    std::thread::available_parallelism()
        .map(|n| threads_for_parallelism(n.get()))
        .unwrap_or(4)
        .min(MAX_THREADS)
}

fn parse_threads(value: &str) -> Result<usize, String> {
    let threads: usize = value
        .parse()
        .map_err(|_| format!("'{value}' is not a whole number"))?;
    if (1..=MAX_THREADS).contains(&threads) {
        Ok(threads)
    } else {
        Err(format!("{threads} is not in 1..={MAX_THREADS}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_threads_is_at_least_one() {
        assert!(default_threads() >= 1);
    }

    #[test]
    fn threads_for_parallelism_never_zero() {
        // Single-core machine must not produce 0 threads (rayon would
        // silently pick its own count).
        assert_eq!(threads_for_parallelism(1), 1);
        assert!(threads_for_parallelism(2) >= 1);
        assert_eq!(threads_for_parallelism(8), 4);
    }

    #[test]
    fn default_threads_is_within_the_accepted_range() {
        assert!((1..=MAX_THREADS).contains(&default_threads()));
    }

    #[test]
    fn parse_threads_accepts_exactly_the_documented_range() {
        assert_eq!(parse_threads("1"), Ok(1));
        assert_eq!(parse_threads(&MAX_THREADS.to_string()), Ok(MAX_THREADS));
        assert!(parse_threads("0").is_err());
        assert!(parse_threads(&(MAX_THREADS + 1).to_string()).is_err());
        assert!(parse_threads("-1").is_err());
        assert!(parse_threads("many").is_err());
    }
}

#[derive(Parser)]
#[command(name = "sbk", version, about = "Minecraft world compressor")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Compress a Minecraft world directory into an SBK archive
    Compress {
        /// Path to the world directory
        world_dir: PathBuf,
        /// Output archive file, not a directory (default: <world name>.sbk in the current directory)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Number of threads, 1 to 256 (default: half of logical cores, min 1)
        #[arg(short, long, value_name = "N", default_value_t = default_threads(),
              value_parser = parse_threads)]
        threads: usize,
        /// LZMA preset level 1–9 (default: 3)
        #[arg(short, long, default_value_t = 3,
              value_parser = clap::value_parser!(u32).range(1..=9))]
        level: u32,
        /// Skip files not modified within the last N milliseconds (N >= 1)
        #[arg(long, value_name = "MS")]
        max_age: Option<u64>,
        /// Skip files with mtime below this millisecond Unix timestamp
        #[arg(long, value_name = "TIMESTAMP")]
        since: Option<i64>,
        /// Exclude files matching a glob pattern.
        /// May be repeated for multiple patterns: --exclude "*.zip" --exclude "*.dat_old"
        /// When using list form, place world_dir first or terminate with --:
        ///   sbk compress world_dir --exclude "*.zip" "*.dat_old"
        ///   sbk compress --exclude "*.zip" "*.dat_old" -- world_dir
        #[arg(long, value_name = "PATTERN", num_args = 1..)]
        exclude: Vec<String>,
        /// Include ONLY files matching a glob pattern (mutually exclusive with --exclude).
        /// May be repeated for multiple patterns: --include "region/**" --include "*.json"
        /// When using list form, place world_dir first or terminate with --:
        ///   sbk compress world_dir --include "region/**" "*.json"
        ///   sbk compress --include "region/**" "*.json" -- world_dir
        #[arg(long, value_name = "PATTERN", num_args = 1..)]
        include: Vec<String>,
        /// Include session.lock in the archive (excluded by default)
        #[arg(long)]
        include_session_lock: bool,
        /// Suppress progress bars, summary, and non-fatal warnings.
        /// Errors, including files that could not be read, are still printed and set a non-zero exit status.
        #[arg(short, long)]
        quiet: bool,
        /// Compression algorithm: lzma2 (default) or zstd.
        /// For zstd, --level 1–9 maps to zstd levels 3–19 internally.
        #[arg(short, long, default_value = "lzma2", value_name = "ALGO")]
        algorithm: String,
    },
    /// Decompress an SBK archive into a directory
    Decompress {
        /// Path to the SBK archive
        archive: PathBuf,
        /// Output directory (default: <archive_stem>/ in current dir)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Number of threads, 1 to 256 (default: half of logical cores, min 1)
        #[arg(short, long, value_name = "N", default_value_t = default_threads(),
              value_parser = parse_threads)]
        threads: usize,
        /// Suppress progress bars, summary, and non-fatal warnings.
        /// Errors are still printed and set a non-zero exit status.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Extract specific files from an SBK archive
    Extract {
        /// Path to the SBK archive
        archive: PathBuf,
        /// One or more exact paths or glob patterns; extraction fails if any pattern matches no file
        #[arg(required = true)]
        patterns: Vec<String>,
        /// Output directory (default: current dir)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Number of threads, 1 to 256 (default: half of logical cores, min 1)
        #[arg(short, long, value_name = "N", default_value_t = default_threads(),
              value_parser = parse_threads)]
        threads: usize,
        /// Suppress progress bars, summary, and non-fatal warnings.
        /// Errors are still printed and set a non-zero exit status.
        #[arg(short, long)]
        quiet: bool,
    },
    /// Display information about an SBK archive
    Info {
        /// Path to the SBK archive
        archive: PathBuf,
        /// Print full file manifest
        #[arg(long)]
        list: bool,
    },
    /// Verify checksums of all frames in an SBK archive
    Verify {
        /// Path to the SBK archive
        archive: PathBuf,
        /// Number of threads, 1 to 256 (default: half of logical cores, min 1)
        #[arg(short, long, value_name = "N", default_value_t = default_threads(),
              value_parser = parse_threads)]
        threads: usize,
    },
    /// Convert between SBK and standard archive formats (zip, tar.gz, tar.xz)
    Convert {
        /// Path to the input archive (.sbk, .zip, .tar.gz, or .tar.xz)
        archive: PathBuf,
        /// Target format: zip, tar.gz, tar.xz (required when input is SBK; omit to auto-detect → SBK)
        #[arg(long, value_name = "FORMAT")]
        to: Option<String>,
        /// Output file path (default: <archive_stem>.<ext> in current dir)
        #[arg(short, long)]
        output: Option<PathBuf>,
        /// Number of threads, 1 to 256 (default: half of logical cores, min 1)
        #[arg(short, long, value_name = "N", default_value_t = default_threads(),
              value_parser = parse_threads)]
        threads: usize,
        /// Compression level 1–9 for the output format (default: 6)
        #[arg(short, long, default_value_t = 6,
              value_parser = clap::value_parser!(u32).range(1..=9))]
        level: u32,
        /// Compression algorithm for output SBK: lzma2 (default) or zstd
        #[arg(short, long, default_value = "lzma2", value_name = "ALGO")]
        algorithm: String,
    },
}
