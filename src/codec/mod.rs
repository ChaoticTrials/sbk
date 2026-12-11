use crate::format::header::Algorithm;

pub mod lzma2;
pub mod zstd;

/// Largest buffer a codec reserves up front. The declared raw size comes from the
/// archive, so it only bounds decompression; the buffer grows as data arrives.
const MAX_INITIAL_CAPACITY: usize = 16 * 1024 * 1024;

fn initial_capacity(expected_raw_size: u32) -> usize {
    (expected_raw_size as usize).min(MAX_INITIAL_CAPACITY)
}

/// Checks the output of a decompression bounded to `expected_raw_size + 1` bytes
/// against the declared size. `decompress` implementations call it so that the
/// output has exactly the declared length, which every frame and the index block
/// record in the archive.
fn ensure_declared_len(name: &str, out: &[u8], expected_raw_size: u32) -> anyhow::Result<()> {
    use std::cmp::Ordering;
    match out.len().cmp(&(expected_raw_size as usize)) {
        Ordering::Equal => Ok(()),
        Ordering::Greater => {
            anyhow::bail!("{name} decompressed to more than declared {expected_raw_size} bytes")
        }
        Ordering::Less => anyhow::bail!(
            "{name} decompressed to fewer than declared {expected_raw_size} bytes (got {})",
            out.len()
        ),
    }
}

/// Compression and decompression for a single SBK frame or the index block.
/// Implementations must be `Send + Sync` for use in Rayon parallel iterators.
pub trait Codec: Send + Sync {
    /// Compress `data` at the given level (1–9). Returns compressed bytes.
    fn compress(&self, data: &[u8], level: u32) -> anyhow::Result<Vec<u8>>;

    /// Decompress `compressed`. Capped at `expected_raw_size + 1` bytes to guard
    /// against decompression bombs. The output must be exactly `expected_raw_size`
    /// bytes long; any other length is an error.
    fn decompress(&self, compressed: &[u8], expected_raw_size: u32) -> anyhow::Result<Vec<u8>>;
}

/// Returns a boxed `Codec` for the given algorithm.
pub fn from_algorithm(algorithm: Algorithm) -> Box<dyn Codec> {
    match algorithm {
        Algorithm::Lzma2 => Box::new(lzma2::Lzma2Codec),
        Algorithm::Zstd => Box::new(zstd::ZstdCodec),
    }
}
