/// Compute xxHash32 of `data` with seed 0.
pub fn hash(data: &[u8]) -> u32 {
    xxhash_rust::xxh32::xxh32(data, 0)
}

/// Incremental form of [`hash`]: after feeding a byte sequence in any number of
/// pieces, [`Hasher::finish`] equals `hash` of the concatenation.
pub struct Hasher(xxhash_rust::xxh32::Xxh32);

impl Hasher {
    pub fn new() -> Self {
        Self(xxhash_rust::xxh32::Xxh32::new(0))
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    pub fn finish(&self) -> u32 {
        self.0.digest()
    }
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_hash_equals_one_shot_hash_for_any_split() {
        let data: Vec<u8> = (0..10_000u32).map(|i| (i * 31 % 251) as u8).collect();
        for split_size in [1usize, 3, 15, 16, 17, 4096, 9_999, 10_000] {
            let mut h = Hasher::new();
            for piece in data.chunks(split_size) {
                h.update(piece);
            }
            assert_eq!(h.finish(), hash(&data), "split size {split_size}");
        }
    }

    #[test]
    fn incremental_hash_of_nothing_equals_hash_of_empty_input() {
        assert_eq!(Hasher::new().finish(), hash(&[]));
    }

    #[test]
    fn deterministic() {
        let data = b"hello world";
        assert_eq!(hash(data), hash(data));
    }

    #[test]
    fn different_inputs_differ() {
        assert_ne!(hash(b"foo"), hash(b"bar"));
        assert_ne!(hash(b"x"), hash(&[]));
    }

    #[test]
    fn known_empty_value() {
        // xxHash32 of empty slice with seed 0, per xxHash spec
        assert_eq!(hash(&[]), 0x02CC5D05);
    }

    #[test]
    fn byte_order_sensitive() {
        // Swapping bytes must produce a different hash
        assert_ne!(hash(&[0x01, 0x02]), hash(&[0x02, 0x01]));
    }
}
