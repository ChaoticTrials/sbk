use thiserror::Error;

#[derive(Debug, Error)]
pub enum SbkError {
    #[error("Not an SBK archive (bad magic bytes)")]
    BadMagic,
    #[error(
        "File is too short to be an SBK archive: it is truncated or not an SBK archive (an SBK header needs at least {needed} bytes)"
    )]
    TruncatedHeader { needed: usize },
    #[error("Unsupported SBK format version: {0}")]
    UnsupportedVersion(u8),
    #[error("Header checksum mismatch")]
    HeaderChecksumMismatch,
    #[error("Index checksum mismatch")]
    IndexChecksumMismatch,
    #[error("Frame {0} checksum mismatch")]
    FrameChecksumMismatch(u32),
    #[error("File '{}' checksum mismatch", crate::display::escape_control_chars(.0))]
    FileChecksumMismatch(String),
    #[error("Unknown MCA chunk compression type: {0}")]
    UnknownChunkCompression(u8),
    #[error("Invalid MCAP stream: {0}")]
    InvalidMcap(&'static str),
    #[error("No files matched {}", describe_unmatched(.0))]
    NoMatch(Vec<String>),
    #[error("Invalid glob pattern '{pattern}'")]
    InvalidPattern {
        pattern: String,
        source: glob::PatternError,
    },
    #[error("--exclude and --include are mutually exclusive; use one or the other")]
    ConflictingFilters,
    #[error("--max-age must be at least 1 millisecond")]
    InvalidMaxAge,
    #[error("--since must be a non-negative millisecond Unix timestamp")]
    InvalidSinceTimestamp,
    #[error("Unsupported compression algorithm: {0}")]
    UnsupportedAlgorithm(u8),
    #[error("Invalid --algorithm value '{0}': expected 'lzma2' or 'zstd'")]
    InvalidAlgorithm(String),
    #[error(
        "{count} file(s) could not be archived, so no archive was written and any existing output was left untouched:\n{details}\nMake them readable, or exclude them with --exclude (use 'dir/**' for a directory; not available together with --include), and run again."
    )]
    FilesNotArchived { count: usize, details: String },
    #[error(
        "Output path '{}' is an existing directory; give -o a file name for the archive, for example '{}'",
        .0.display(),
        .0.join("world.sbk").display()
    )]
    OutputIsDirectory(std::path::PathBuf),
    #[error("I/O error")]
    Io(#[from] std::io::Error),
}

/// "pattern 'a'" for one pattern, "patterns 'a', 'b'" for several.
fn describe_unmatched(patterns: &[String]) -> String {
    let quoted: Vec<String> = patterns.iter().map(|p| format!("'{p}'")).collect();
    let noun = if patterns.len() == 1 {
        "pattern"
    } else {
        "patterns"
    };
    format!("{noun} {}", quoted.join(", "))
}
