//! Little-endian byte writer / bounds-checked reader and the shared [`Limits`].
//!
//! The writer is an unbounded growable buffer: limits are enforced by the
//! callers that own them (the container caps section sizes, the Lua layer caps
//! a module block). The reader never trusts a length prefix: every read is
//! bounds checked against the remaining bytes and returns a typed
//! [`SaveError`] instead of panicking. `f32`/`f64` are written and read as raw
//! IEEE-754 bit patterns, so NaN payloads, infinities and `-0.0` round-trip
//! bit-exactly.

use crate::error::SaveError;

/// Default and configurable limits of the save codec, the pure-table format
/// and the Lua `gwe.save` writer/reader.
///
/// [`Limits::default`] is what the Lua layer uses unless the host lowers it;
/// the Rust value codec takes a `&Limits` explicitly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum size of one byte block (one Lua module block, one raw
    /// `gwe.save.write` block, or the encoded bytes of one `w:table`).
    /// Default: 16 MiB.
    pub max_block_bytes: usize,
    /// Maximum size of one container section payload and the total size of
    /// the blocks inside one `Lua` section. Default: 64 MiB.
    pub max_section_bytes: usize,
    /// Maximum length of one string (value, key or metadata string handled
    /// through the value codec). Default: 1 MiB.
    pub max_string_bytes: usize,
    /// Maximum table nesting depth; the root table has depth 0.
    /// Default: 64.
    pub max_table_depth: usize,
    /// Maximum total number of entries over all tables of one serialized
    /// value. Default: 1 000 000.
    pub max_table_entries: usize,
    /// Maximum number of distinct table instances (shared references count
    /// once). Default: 100 000.
    pub max_tables: usize,
    /// Whether `w:table` / [`crate::value::TableGraph::encode`] may write
    /// cycles through the reference table. When `false` a cycle is a clear
    /// `cycle detected` error (shared, acyclic references still work).
    /// Default: `true`.
    pub allow_cycles: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_block_bytes: 16 * 1024 * 1024,
            max_section_bytes: 64 * 1024 * 1024,
            max_string_bytes: 1024 * 1024,
            max_table_depth: 64,
            max_table_entries: 1_000_000,
            max_tables: 100_000,
            allow_cycles: true,
        }
    }
}

/// Little-endian binary writer.
#[derive(Clone, Debug, Default)]
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// Empty writer.
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Empty writer with preallocated capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// Writer that continues appending to `buf` (used to keep an existing
    /// buffer across calls; see [`Writer::into_vec`]).
    pub fn from_vec(buf: Vec<u8>) -> Self {
        Self { buf }
    }

    /// Removes all bytes.
    pub fn clear(&mut self) {
        self.buf.clear();
    }

    /// Appends one byte.
    #[inline]
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    /// Appends a little-endian `i8`.
    #[inline]
    pub fn i8(&mut self, v: i8) {
        self.buf.push(v as u8);
    }

    /// Appends a little-endian `u16`.
    #[inline]
    pub fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Appends a little-endian `i16`.
    #[inline]
    pub fn i16(&mut self, v: i16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Appends a little-endian `u32`.
    #[inline]
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Appends a little-endian `i32`.
    #[inline]
    pub fn i32(&mut self, v: i32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Appends a little-endian `u64`.
    #[inline]
    pub fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Appends a little-endian `i64`.
    #[inline]
    pub fn i64(&mut self, v: i64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Appends an `f32` by its raw bit pattern (bit-exact roundtrip).
    #[inline]
    pub fn f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }

    /// Appends an `f64` by its raw bit pattern (bit-exact roundtrip).
    #[inline]
    pub fn f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_bits().to_le_bytes());
    }

    /// Appends a boolean (`0` or `1`).
    #[inline]
    pub fn bool(&mut self, v: bool) {
        self.buf.push(u8::from(v));
    }

    /// Appends a length-prefixed (`u32`) byte blob.
    ///
    /// Buffer sizes are limited far below `u32::MAX` by the container and the
    /// Lua layer, so the length always fits.
    #[inline]
    pub fn bytes(&mut self, data: &[u8]) {
        self.u32(data.len() as u32);
        self.buf.extend_from_slice(data);
    }

    /// Appends raw bytes without any length prefix (header fields and
    /// payloads that are framed by the caller).
    #[inline]
    pub fn raw(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }
    /// Appends a length-prefixed (`u32`) UTF-8 string.
    #[inline]
    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
    }

    /// Appends two `f64` components (`vec2`).
    #[inline]
    pub fn vec2(&mut self, x: f64, y: f64) {
        self.f64(x);
        self.f64(y);
    }

    /// Appends three `f64` components (`vec3`).
    #[inline]
    pub fn vec3(&mut self, x: f64, y: f64, z: f64) {
        self.f64(x);
        self.f64(y);
        self.f64(z);
    }

    /// Bytes written so far.
    #[inline]
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Returns whether nothing was written.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// Borrows the written bytes.
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        &self.buf
    }

    /// Consumes the writer and returns the buffer.
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Bounds-checked little-endian reader over a byte buffer.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Creates a reader positioned at the start of `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    /// Creates a reader positioned at byte `pos` (used by the Lua reader
    /// handle to keep the position across calls).
    pub fn at(data: &'a [u8], pos: usize) -> Result<Self, SaveError> {
        if pos > data.len() {
            return Err(SaveError::Truncated {
                what: "reader position",
                needed: pos,
                available: data.len(),
            });
        }
        Ok(Self { data, pos })
    }

    /// Current byte offset.
    #[inline]
    pub fn position(&self) -> usize {
        self.pos
    }

    /// Bytes left unread.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    /// Returns whether everything was read.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    /// The whole underlying buffer.
    #[inline]
    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    /// Reads exactly `n` bytes.
    pub fn read_exact(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], SaveError> {
        if n > self.remaining() {
            return Err(SaveError::Truncated {
                what,
                needed: n,
                available: self.remaining(),
            });
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn array<const N: usize>(&mut self, what: &'static str) -> Result<[u8; N], SaveError> {
        let slice = self.read_exact(N, what)?;
        let mut out = [0u8; N];
        out.copy_from_slice(slice);
        Ok(out)
    }

    /// Reads one `u8`.
    pub fn u8(&mut self) -> Result<u8, SaveError> {
        Ok(self.read_exact(1, "u8")?[0])
    }

    /// Reads one `i8`.
    pub fn i8(&mut self) -> Result<i8, SaveError> {
        Ok(self.u8()? as i8)
    }

    /// Reads a little-endian `u16`.
    pub fn u16(&mut self) -> Result<u16, SaveError> {
        Ok(u16::from_le_bytes(self.array::<2>("u16")?))
    }

    /// Reads a little-endian `i16`.
    pub fn i16(&mut self) -> Result<i16, SaveError> {
        Ok(i16::from_le_bytes(self.array::<2>("i16")?))
    }

    /// Reads a little-endian `u32`.
    pub fn u32(&mut self) -> Result<u32, SaveError> {
        Ok(u32::from_le_bytes(self.array::<4>("u32")?))
    }

    /// Reads a little-endian `i32`.
    pub fn i32(&mut self) -> Result<i32, SaveError> {
        Ok(i32::from_le_bytes(self.array::<4>("i32")?))
    }

    /// Reads a little-endian `u64`.
    pub fn u64(&mut self) -> Result<u64, SaveError> {
        Ok(u64::from_le_bytes(self.array::<8>("u64")?))
    }

    /// Reads a little-endian `i64`.
    pub fn i64(&mut self) -> Result<i64, SaveError> {
        Ok(i64::from_le_bytes(self.array::<8>("i64")?))
    }

    /// Reads an `f32` by its raw bit pattern.
    pub fn f32(&mut self) -> Result<f32, SaveError> {
        Ok(f32::from_bits(self.u32()?))
    }

    /// Reads an `f64` by its raw bit pattern.
    pub fn f64(&mut self) -> Result<f64, SaveError> {
        Ok(f64::from_bits(self.u64()?))
    }

    /// Reads a boolean (`0` or `1`; any other byte is rejected).
    pub fn bool(&mut self) -> Result<bool, SaveError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(SaveError::InvalidBool(other)),
        }
    }

    /// Reads a length-prefixed (`u32`) byte blob bounded by the remaining
    /// input only.
    pub fn bytes(&mut self) -> Result<&'a [u8], SaveError> {
        self.bytes_limited(usize::MAX, "bytes")
    }

    /// Reads a length-prefixed (`u32`) byte blob; the declared length must
    /// not exceed `max` and must fit in the remaining input.
    pub fn bytes_limited(&mut self, max: usize, what: &'static str) -> Result<&'a [u8], SaveError> {
        let len = self.u32()? as usize;
        if len > max {
            return Err(SaveError::LimitExceeded {
                what,
                value: len,
                limit: max,
            });
        }
        self.read_exact(len, what)
    }

    /// Reads a length-prefixed (`u32`) UTF-8 string bounded by the remaining
    /// input only.
    pub fn str(&mut self, what: &'static str) -> Result<&'a str, SaveError> {
        self.str_limited(usize::MAX, what)
    }

    /// Reads a length-prefixed (`u32`) UTF-8 string; the declared length must
    /// not exceed `max`, must fit in the remaining input and must be valid
    /// UTF-8.
    pub fn str_limited(&mut self, max: usize, what: &'static str) -> Result<&'a str, SaveError> {
        let raw = self.bytes_limited(max, what)?;
        std::str::from_utf8(raw).map_err(|_| SaveError::InvalidUtf8(what))
    }

    /// Reads a `vec2` (two raw `f64` bit patterns).
    pub fn vec2(&mut self) -> Result<(f64, f64), SaveError> {
        Ok((self.f64()?, self.f64()?))
    }

    /// Reads a `vec3` (three raw `f64` bit patterns).
    pub fn vec3(&mut self) -> Result<(f64, f64, f64), SaveError> {
        Ok((self.f64()?, self.f64()?, self.f64()?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primitives_roundtrip_bit_exact() {
        let mut w = Writer::new();
        w.u8(0xAB);
        w.i8(-5);
        w.u16(0xBEEF);
        w.i16(-1234);
        w.u32(0xDEAD_BEEF);
        w.i32(-2_000_000_000);
        w.u64(0x0123_4567_89AB_CDEF);
        w.i64(i64::MIN);
        w.f32(-0.0);
        w.f32(f32::from_bits(0x7FC0_1234)); // NaN payload
        w.f64(f64::INFINITY);
        w.f64(f64::from_bits(0x7FF8_0000_0000_1234)); // NaN payload
        w.bool(true);
        w.bool(false);
        w.str("флот");
        w.bytes(&[0, 1, 2, 0xFF]);
        w.vec2(1.5, -2.5);
        w.vec3(1.0, 2.0, 3.0);
        let buf = w.into_vec();
        assert_eq!(
            buf.len(),
            1 + 1 + 2 + 2 + 4 + 4 + 8 + 8 + 4 + 4 + 8 + 8 + 1 + 1 + 12 + 8 + 16 + 24
        );
        let mut r = Reader::new(&buf);
        assert_eq!(r.u8().unwrap(), 0xAB);
        assert_eq!(r.i8().unwrap(), -5);
        assert_eq!(r.u16().unwrap(), 0xBEEF);
        assert_eq!(r.i16().unwrap(), -1234);
        assert_eq!(r.u32().unwrap(), 0xDEAD_BEEF);
        assert_eq!(r.i32().unwrap(), -2_000_000_000);
        assert_eq!(r.u64().unwrap(), 0x0123_4567_89AB_CDEF);
        assert_eq!(r.i64().unwrap(), i64::MIN);
        assert_eq!(r.f32().unwrap().to_bits(), (-0.0f32).to_bits());
        assert_eq!(r.f32().unwrap().to_bits(), 0x7FC0_1234);
        assert_eq!(r.f64().unwrap(), f64::INFINITY);
        assert_eq!(r.f64().unwrap().to_bits(), 0x7FF8_0000_0000_1234);
        assert!(r.bool().unwrap());
        assert!(!r.bool().unwrap());
        assert_eq!(r.str("test").unwrap(), "флот");
        assert_eq!(r.bytes().unwrap(), &[0, 1, 2, 0xFF]);
        assert_eq!(r.vec2().unwrap(), (1.5, -2.5));
        assert_eq!(r.vec3().unwrap(), (1.0, 2.0, 3.0));
        assert!(r.is_empty());
        // Reads past the end are errors, not panics.
        assert!(matches!(r.u8(), Err(SaveError::Truncated { .. })));
        assert!(matches!(r.u64(), Err(SaveError::Truncated { .. })));
        assert!(matches!(r.bytes(), Err(SaveError::Truncated { .. })));
    }

    #[test]
    fn reader_is_bounds_checked_and_validates_bool_utf8() {
        assert!(matches!(
            Reader::new(&[2]).bool(),
            Err(SaveError::InvalidBool(2))
        ));
        let mut w = Writer::new();
        w.u32(2);
        w.u8(0xFF);
        w.u8(0xFE);
        let buf = w.into_vec();
        assert_eq!(
            Reader::new(&buf).str("name"),
            Err(SaveError::InvalidUtf8("name"))
        );
        // Forged length larger than the input: truncation, bounded string.
        let mut w = Writer::new();
        w.u32(1000);
        let buf = w.into_vec();
        assert!(matches!(
            Reader::new(&buf).str_limited(16, "x"),
            Err(SaveError::LimitExceeded { .. })
        ));
        let mut w = Writer::new();
        w.u32(8);
        w.u8(b'a');
        let buf = w.into_vec();
        assert!(matches!(
            Reader::new(&buf).str_limited(16, "x"),
            Err(SaveError::Truncated { .. })
        ));
        // Every prefix of a valid primitive stream fails cleanly.
        let mut w = Writer::new();
        w.u64(7);
        w.f64(1.5);
        let buf = w.into_vec();
        for cut in 0..buf.len() {
            let mut r = Reader::new(&buf[..cut]);
            let failed = r.u64().is_err() || r.f64().is_err();
            assert!(failed, "prefix {cut} must not read both values");
        }
        assert!(Reader::at(&buf, buf.len() + 1).is_err());
    }
}
