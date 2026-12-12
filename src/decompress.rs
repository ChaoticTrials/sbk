use std::path::Path;

use crate::extract::{extract, extract_with_quiet};

pub fn decompress(archive: &Path, output_dir: &Path, threads: usize) -> anyhow::Result<()> {
    extract(archive, &["**".to_string()], output_dir, threads).map(|_| ())
}

/// Like [`decompress`], and with `quiet` set suppresses the progress bars and the
/// non-fatal warnings. Errors are still returned.
pub fn decompress_with_quiet(
    archive: &Path,
    output_dir: &Path,
    threads: usize,
    quiet: bool,
) -> anyhow::Result<()> {
    extract_with_quiet(archive, &["**".to_string()], output_dir, threads, quiet).map(|_| ())
}
