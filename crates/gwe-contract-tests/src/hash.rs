//! Canonical per-tick state hash (plan 93, D2).
//!
//! The hash is FNV-1a 128 over a canonical byte stream (little-endian,
//! length-prefixed). No new dependency is introduced: the same FNV family is
//! already used by `gwe-sim/src/sim_snapshot.rs` (`test_digest`).
//!
//! Canonical order is established by [`crate::state::TickSnapshot`]: world
//! fields and per-agent fields are sorted by name, agents by logical identity
//! `(id, generation)`. Addresses, padding, hash-map order and thread-local
//! indices never enter the stream.

use std::fmt;

/// Version of the canonical encoding fed into [`StateHash`]. Bump it whenever
/// the byte stream layout changes; hashes produced under different versions
/// are not comparable.
pub const HASH_SCHEMA_VERSION: u32 = 1;

/// Domain-separation tag written at the start of the hashed stream (before
/// [`HASH_SCHEMA_VERSION`]).
pub const HASH_SCHEMA_TAG: &str = "gwe-state-hash-v1";

/// FNV-1a 128 offset basis.
const FNV128_OFFSET: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
/// FNV-1a 128 prime.
const FNV128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// Deterministic 128-bit digest of a canonical state (16 bytes, D2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StateHash(pub u128);

impl StateHash {
    /// Raw little-endian bytes of the digest.
    #[inline]
    pub fn to_bytes(self) -> [u8; 16] {
        self.0.to_le_bytes()
    }

    /// Rebuilds a digest from [`StateHash::to_bytes`].
    #[inline]
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(u128::from_le_bytes(bytes))
    }

    /// Lower-case hex, 32 digits, zero-padded.
    pub fn to_hex(self) -> String {
        format!("{:032x}", self.0)
    }
}

impl fmt::Display for StateHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:032x}", self.0)
    }
}

/// Streaming FNV-1a 128 hasher with typed, length-prefixed inputs.
///
/// [`Hasher::new`] starts with the schema tag and version so that a digest
/// always carries its encoding version.
#[derive(Clone)]
pub struct Hasher {
    h: u128,
}

impl Hasher {
    /// Starts a digest stream: schema tag, then [`HASH_SCHEMA_VERSION`].
    pub fn new() -> Self {
        let mut h = Self { h: FNV128_OFFSET };
        h.text(HASH_SCHEMA_TAG);
        h.u32(HASH_SCHEMA_VERSION);
        h
    }

    /// Feeds raw bytes without a length prefix.
    #[inline]
    pub fn update(&mut self, bytes: &[u8]) {
        let mut h = self.h;
        for &b in bytes {
            h ^= u128::from(b);
            h = h.wrapping_mul(FNV128_PRIME);
        }
        self.h = h;
    }

    #[inline]
    pub fn u8(&mut self, value: u8) {
        self.update(&[value]);
    }

    #[inline]
    pub fn u32(&mut self, value: u32) {
        self.update(&value.to_le_bytes());
    }

    #[inline]
    pub fn u64(&mut self, value: u64) {
        self.update(&value.to_le_bytes());
    }

    #[inline]
    pub fn u128(&mut self, value: u128) {
        self.update(&value.to_le_bytes());
    }

    #[inline]
    pub fn i32(&mut self, value: i32) {
        self.u32(value as u32);
    }

    #[inline]
    pub fn i64(&mut self, value: i64) {
        self.u64(value as u64);
    }

    /// Feeds an `f32` by its raw bit pattern (`NaN` payloads are preserved).
    #[inline]
    pub fn f32_bits(&mut self, value: f32) {
        self.u32(value.to_bits());
    }

    /// Feeds an `f64` by its raw bit pattern.
    #[inline]
    pub fn f64_bits(&mut self, value: f64) {
        self.u64(value.to_bits());
    }

    /// Length-prefixed byte string (`u64` LE length, then the bytes).
    #[inline]
    pub fn bytes(&mut self, bytes: &[u8]) {
        self.u64(bytes.len() as u64);
        self.update(bytes);
    }

    /// Length-prefixed UTF-8 string.
    #[inline]
    pub fn text(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    /// Final digest.
    #[inline]
    pub fn finish(self) -> StateHash {
        StateHash(self.h)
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
    fn schema_version_is_pinned() {
        // Changing either constant changes every recorded digest and must be a
        // deliberate schema bump (plan 93 D2).
        assert_eq!(HASH_SCHEMA_VERSION, 1);
        assert_eq!(HASH_SCHEMA_TAG, "gwe-state-hash-v1");
    }

    #[test]
    fn length_prefix_separates_concatenations() {
        let mut a = Hasher::new();
        a.text("ab");
        a.text("c");
        let mut b = Hasher::new();
        b.text("a");
        b.text("bc");
        assert_ne!(a.finish(), b.finish());
    }

    #[test]
    fn float_bits_are_hashed_exactly() {
        let mut a = Hasher::new();
        a.f32_bits(1.0);
        let mut b = Hasher::new();
        b.f32_bits(1.0 + f32::EPSILON);
        assert_ne!(a.finish(), b.finish());

        // NaN payloads are preserved and still hash deterministically.
        let mut n1 = Hasher::new();
        n1.u32(0x7fc0_0001);
        let mut n2 = Hasher::new();
        n2.u32(0x7fc0_0002);
        assert_ne!(n1.finish(), n2.finish());
    }

    #[test]
    fn bytes_round_trip() {
        let h = StateHash(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
        assert_eq!(StateHash::from_bytes(h.to_bytes()), h);
        assert_eq!(h.to_hex(), "0123456789abcdeffedcba9876543210");
        assert_eq!(h.to_string(), "0123456789abcdeffedcba9876543210");
    }
}
