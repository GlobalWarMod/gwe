//! Deterministic pseudo-random generator used by the in-memory transport and tests.
//!
//! The crate has no `rand` dependency: [`SplitMix64`] is a fixed, self-contained algorithm so that
//! fault injection and tests are exactly reproducible from a `u64` seed on every platform.

/// SplitMix64: tiny, fast, deterministic generator with good statistical quality.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Creates a generator from `seed`.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Returns the next 64-bit output.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform `f32` in `[0, 1)`.
    pub fn next_f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / (1u32 << 24) as f32
    }

    /// Returns `true` with probability `p` (`p <= 0` never, `p >= 1` always).
    ///
    /// A draw is consumed only when `0 < p < 1`.
    pub fn chance(&mut self, p: f32) -> bool {
        if p <= 0.0 {
            false
        } else if p >= 1.0 {
            true
        } else {
            self.next_f32() < p
        }
    }

    /// Uniform integer in `min..=max` (returns `min` when `max <= min`).
    pub fn range_u32(&mut self, min: u32, max: u32) -> u32 {
        if max <= min {
            return min;
        }
        let span = (max - min) as u64 + 1;
        min + (self.next_u64() % span) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_seed_same_sequence() {
        let mut a = SplitMix64::new(12345);
        let mut b = SplitMix64::new(12345);
        for _ in 0..64 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
        let mut c = SplitMix64::new(12346);
        assert_ne!(SplitMix64::new(1).next_u64(), c.next_u64());
    }

    #[test]
    fn floats_stay_in_unit_range() {
        let mut rng = SplitMix64::new(0xDEAD_BEEF);
        let mut sum = 0.0f64;
        for _ in 0..10_000 {
            let value = rng.next_f32();
            assert!((0.0..1.0).contains(&value));
            sum += value as f64;
        }
        let mean = sum / 10_000.0;
        assert!((mean - 0.5).abs() < 0.02, "mean {mean}");
    }

    #[test]
    fn chance_extremes_and_range() {
        let mut rng = SplitMix64::new(7);
        for _ in 0..1000 {
            assert!(!rng.chance(0.0));
            assert!(!rng.chance(-1.0));
            assert!(rng.chance(1.0));
            assert!(rng.chance(2.0));
        }
        let hits = (0..10_000).filter(|_| rng.chance(0.3)).count();
        assert!(hits > 2600 && hits < 3400, "hits {hits}");
        for _ in 0..1000 {
            let value = rng.range_u32(10, 20);
            assert!((10..=20).contains(&value));
        }
        assert_eq!(rng.range_u32(5, 5), 5);
        assert_eq!(rng.range_u32(5, 1), 5);
        let wide = rng.range_u32(0, u32::MAX);
        assert!(rng.range_u32(wide, wide) == wide);
    }
}
