//! Per-frame active-view bitmask of the GPU timestamp read-back ring.
//!
//! Replaces the `Vec<bool>` that `Renderer::frame` pushed into the GPU mask
//! queue every frame: a fixed-size `Copy` bitset allocates nothing, and the
//! queue can pop/push it by value.

/// Number of slots (views + the present-blit slot) a mask can track.
pub const MAX_MASK_SLOTS: usize = 256;

/// Fixed 256-slot bit set: bit `i` is `true` when slot `i` (a view index, or
/// `views.len()` for the present blit) was rendered in the frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActiveMask {
    words: [u64; MAX_MASK_SLOTS / 64],
}

impl ActiveMask {
    /// Empty mask (no slot set).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets slot `index`; indices `>= MAX_MASK_SLOTS` are ignored (the GPU
    /// pass table of such views simply gets no sample, as before).
    pub fn set(&mut self, index: usize) {
        if index < MAX_MASK_SLOTS {
            self.words[index / 64] |= 1u64 << (index % 64);
        }
    }

    /// Whether slot `index` is set.
    pub fn get(&self, index: usize) -> bool {
        index < MAX_MASK_SLOTS && (self.words[index / 64] >> (index % 64)) & 1 == 1
    }

    /// Clears every slot.
    pub fn clear(&mut self) {
        self.words = [0; MAX_MASK_SLOTS / 64];
    }

    /// Number of set slots.
    pub fn count(&self) -> u32 {
        self.words.iter().map(|w| w.count_ones()).sum()
    }

    /// `true` when no slot is set.
    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|w| *w == 0)
    }

    /// `true` when `slots` fits into a mask (`<= MAX_MASK_SLOTS`).
    pub fn supports(slots: usize) -> bool {
        slots <= MAX_MASK_SLOTS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_clear_and_count() {
        let mut m = ActiveMask::new();
        assert!(m.is_empty());
        assert_eq!(m.count(), 0);
        assert!(!m.get(0));
        m.set(0);
        m.set(2);
        m.set(63);
        m.set(64);
        m.set(255);
        assert!(m.get(0));
        assert!(!m.get(1));
        assert!(m.get(2));
        assert!(m.get(63));
        assert!(m.get(64));
        assert!(!m.get(65));
        assert!(m.get(255));
        assert_eq!(m.count(), 5);
        assert!(!m.is_empty());
        // Out-of-range slots are ignored, never a panic.
        m.set(256);
        m.set(usize::MAX);
        assert_eq!(m.count(), 5);
        assert!(!m.get(256));
        assert!(!m.get(usize::MAX));
        assert!(ActiveMask::supports(256));
        assert!(!ActiveMask::supports(257));
        // Copy semantics: mutating the copy leaves the original untouched.
        let copy = m;
        let mut other = m;
        other.clear();
        assert!(other.is_empty());
        assert_eq!(m.count(), 5);
        assert_eq!(copy, m);
    }

    #[test]
    fn mask_matches_a_bool_vec_for_every_slot() {
        // Reference semantics: a `Vec<bool>` of `views + 1` slots, active
        // views marked plus the last (present) slot.
        let views = [true, false, true, true, false, false, true, false];
        let mut mask = ActiveMask::new();
        let mut reference = vec![false; views.len() + 1];
        for (i, active) in views.iter().enumerate() {
            if *active {
                mask.set(i);
                reference[i] = true;
            }
        }
        mask.set(views.len());
        reference[views.len()] = true;
        for (i, expected) in reference.iter().enumerate() {
            assert_eq!(mask.get(i), *expected, "slot {i}");
        }
        assert_eq!(
            mask.count() as usize,
            reference.iter().filter(|b| **b).count()
        );
    }
}
