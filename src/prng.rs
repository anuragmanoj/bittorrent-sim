//! Deterministic xorshift64* PRNG with unbiased bounded integer sampling.

/// Non-zero fallback state used when callers pass seed `0`.
pub const FALLBACK_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Standard xorshift64* output scrambling multiplier.
pub const MULTIPLIER: u64 = 0x2545_F491_4F6C_DD1D;

/// Deterministic pseudo-random number generator based on xorshift64*.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Xorshift64Star {
    state: u64,
}

impl Xorshift64Star {
    /// Creates a new generator from `seed`. A zero seed maps to [`FALLBACK_SEED`].
    #[must_use]
    pub fn new(seed: u64) -> Self {
        let state = if seed == 0 { FALLBACK_SEED } else { seed };
        Self { state }
    }

    /// Returns the internal non-zero state word.
    #[must_use]
    pub fn state(&self) -> u64 {
        self.state
    }

    /// Advances the state and returns the next 64-bit pseudo-random integer.
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(MULTIPLIER)
    }

    /// Returns a uniformly distributed integer in `0..bound`, or `None` if `bound == 0`.
    pub fn next_bounded(&mut self, bound: u64) -> Option<u64> {
        if bound == 0 {
            return None;
        }
        // xorshift64* outputs span 1..=u64::MAX (2^64 - 1 values, never 0).
        // Rejecting value <= (u64::MAX % bound) leaves an exact multiple of `bound`.
        let threshold = u64::MAX % bound;
        loop {
            let value = self.next_u64();
            if value > threshold {
                return Some(value % bound);
            }
        }
    }

    /// Returns a uniformly distributed index in `0..len`, or `None` if `len == 0`.
    pub fn choose_index(&mut self, len: usize) -> Option<usize> {
        let bound = u64::try_from(len).ok()?;
        let idx = self.next_bounded(bound)?;
        usize::try_from(idx).ok()
    }

    /// Fills `buf` deterministically with little-endian bytes from successive `next_u64` words.
    pub fn fill_bytes(&mut self, buf: &mut [u8]) {
        let mut offset = 0;
        while offset < buf.len() {
            let word = self.next_u64().to_le_bytes();
            let take = (buf.len() - offset).min(word.len());
            buf[offset..offset + take].copy_from_slice(&word[..take]);
            offset += take;
        }
    }

    /// Performs a deterministic Fisher-Yates shuffle in place.
    pub fn shuffle<T>(&mut self, slice: &mut [T]) {
        if slice.len() <= 1 {
            return;
        }
        for i in (1..slice.len()).rev() {
            if let Some(j) = self.choose_index(i + 1) {
                slice.swap(i, j);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_seeds_produce_identical_streams() {
        let mut a = Xorshift64Star::new(42);
        let mut b = Xorshift64Star::new(42);
        for _ in 0..128 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn zero_seed_uses_non_zero_fallback() {
        let mut a = Xorshift64Star::new(0);
        let mut b = Xorshift64Star::new(FALLBACK_SEED);
        assert_eq!(a.state(), FALLBACK_SEED);
        assert_eq!(a.next_u64(), b.next_u64());
    }

    #[test]
    fn bounded_and_choose_handle_edge_cases() {
        let mut rng = Xorshift64Star::new(7);
        assert_eq!(rng.next_bounded(0), None);
        assert_eq!(rng.choose_index(0), None);
        for _ in 0..32 {
            assert_eq!(rng.next_bounded(1), Some(0));
            assert_eq!(rng.choose_index(1), Some(0));
        }
    }
}
