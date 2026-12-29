//! Versioned binary snapshot container (`GWESNAP\0`) shared by the world-sim
//! save/load path (wave 9, task D).
//!
//! The format is self-contained and dependency-free: a small little-endian
//! writer/reader, a chunked section table and a CRC32 integrity trailer. It is
//! not compatible with X-Ray saves (decision D10: GWE owns its save format).
//!
//! # File layout (all integers little-endian, strings are UTF-8)
//!
//! | field | size | notes |
//! |---|---|---|
//! | magic | 8 | `GWESNAP\0` |
//! | version | u32 | [`FORMAT_VERSION`] |
//! | flags | u32 | [`FLAG_ALIFE`], [`FLAG_LUA`] |
//! | tick | u64 | simulation tick of the snapshot |
//! | hz | u32 | fixed tick rate |
//! | agents | u32 | number of simulated agents |
//! | seed | u64 | world seed (reserved; the sim keeps per-agent RNG states in the `Sim` section) |
//! | level | u32 len + bytes | level name for compatibility checks |
//! | root | u32 len + bytes | asset root (informational) |
//! | section count | u32 | at most [`MAX_SECTIONS`] |
//! | sections | repeated | `id: u32`, `len: u32`, `data: [u8; len]` |
//! | crc32 | u32 | CRC32 (IEEE) over every preceding byte |
//!
//! The fixed numeric prefix is 40 bytes; with the two string fields a header
//! is `44 + level.len() + root.len()` bytes (the section table and the 4-byte
//! checksum follow it).
//!
//! # Robustness
//!
//! Parsing never trusts a length from the file: every read is bounds checked
//! against the remaining bytes, string/section counts are capped and any
//! truncated or corrupted input yields a typed [`SnapshotError`] instead of a
//! panic.

/// Container magic (`GWESNAP\0`).
pub const MAGIC: [u8; 8] = *b"GWESNAP\0";
/// Current format version written by [`encode_container`].
///
/// * `1` — initial container (wave 9).
/// * `2` — the `Sim` section stores the full physics character state
///   (position, vertical velocity, grounded) and the `Alife` section stores
///   the full offline ALife world state; version 1 snapshots are rejected.
pub const FORMAT_VERSION: u32 = 2;
/// Header flag: the world sim ran with the offline ALife bridge.
pub const FLAG_ALIFE: u32 = 1;
/// Header flag: the world sim ran with the Lua mod bridge.
pub const FLAG_LUA: u32 = 2;
/// Bitmask of every flag defined by [`FORMAT_VERSION`].
pub const KNOWN_FLAGS: u32 = FLAG_ALIFE | FLAG_LUA;
/// Maximum number of sections in one container.
pub const MAX_SECTIONS: usize = 64;
/// Maximum byte length of a header string (`level`, `root`).
pub const MAX_STRING_BYTES: usize = 4096;
/// Size of the CRC32 trailer.
pub const CHECKSUM_BYTES: usize = 4;
/// Size of the fixed numeric header prefix before the strings.
pub const FIXED_PREFIX_BYTES: usize = 40;

/// Errors returned by the snapshot container codec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SnapshotError {
    /// A read ran past the end of the buffer.
    Truncated {
        /// What was being read.
        what: &'static str,
        /// Bytes required for the read.
        needed: usize,
        /// Bytes actually available.
        available: usize,
    },
    /// The magic does not match [`MAGIC`].
    BadMagic,
    /// The format version is not supported by this build.
    UnsupportedVersion {
        /// Version found in the file.
        found: u32,
        /// Version supported by this build ([`FORMAT_VERSION`]).
        supported: u32,
    },
    /// The CRC32 trailer does not match the payload.
    ChecksumMismatch {
        /// Checksum stored in the file.
        expected: u32,
        /// Checksum computed over the payload.
        actual: u32,
    },
    /// A header string is not valid UTF-8.
    InvalidUtf8(&'static str),
    /// A header string exceeds [`MAX_STRING_BYTES`].
    StringTooLong {
        /// Which string.
        what: &'static str,
        /// Declared byte length.
        len: usize,
        /// Allowed byte length.
        max: usize,
    },
    /// The container declares more than [`MAX_SECTIONS`] sections.
    TooManySections(usize),
    /// The same section id appears twice.
    DuplicateSection(u32),
    /// Undefined bits set in the header flags.
    UnknownFlags(u32),
    /// Bytes remain after the checksum / checksum missing.
    TrailingBytes(usize),
    /// Structurally valid container whose content is invalid for the caller.
    InvalidData(String),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapshotError::Truncated {
                what,
                needed,
                available,
            } => write!(
                f,
                "truncated snapshot while reading {what}: need {needed} bytes, {available} available"
            ),
            SnapshotError::BadMagic => write!(f, "not a GWE snapshot (bad magic)"),
            SnapshotError::UnsupportedVersion { found, supported } => write!(
                f,
                "unsupported snapshot format version {found} (this build supports {supported})"
            ),
            SnapshotError::ChecksumMismatch { expected, actual } => write!(
                f,
                "snapshot checksum mismatch: file has {expected:#010x}, computed {actual:#010x}"
            ),
            SnapshotError::InvalidUtf8(what) => write!(f, "snapshot {what} is not valid UTF-8"),
            SnapshotError::StringTooLong { what, len, max } => write!(
                f,
                "snapshot {what} is {len} bytes (maximum {max})"
            ),
            SnapshotError::TooManySections(n) => {
                write!(f, "snapshot declares {n} sections (maximum {MAX_SECTIONS})")
            }
            SnapshotError::DuplicateSection(id) => write!(f, "duplicate snapshot section id {id}"),
            SnapshotError::UnknownFlags(bits) => {
                write!(f, "unknown snapshot header flags {bits:#010x}")
            }
            SnapshotError::TrailingBytes(n) => {
                write!(f, "snapshot has {n} unexpected trailing bytes")
            }
            SnapshotError::InvalidData(msg) => write!(f, "invalid snapshot data: {msg}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

/// IEEE CRC32, using the accelerated implementation where available.
pub fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

/// Little-endian binary writer for snapshot payloads.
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

    /// Appends one byte.
    #[inline]
    pub fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    /// Appends a boolean (`0` or `1`).
    #[inline]
    pub fn bool(&mut self, v: bool) {
        self.buf.push(v as u8);
    }

    /// Appends a little-endian `u32`.
    #[inline]
    pub fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// Appends a little-endian `u64`.
    #[inline]
    pub fn u64(&mut self, v: u64) {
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

    /// Appends a length-prefixed (`u32`) byte string.
    #[inline]
    pub fn bytes(&mut self, data: &[u8]) {
        self.u32(data.len() as u32);
        self.buf.extend_from_slice(data);
    }

    /// Appends a length-prefixed (`u32`) UTF-8 string.
    #[inline]
    pub fn str(&mut self, s: &str) {
        self.bytes(s.as_bytes());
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

    /// Consumes the writer and returns the buffer.
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// Bounds-checked little-endian reader over a snapshot payload.
#[derive(Clone, Debug)]
pub struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Creates a reader over `data`.
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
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

    /// Reads exactly `n` bytes.
    pub fn read_exact(&mut self, n: usize, what: &'static str) -> Result<&'a [u8], SnapshotError> {
        if n > self.remaining() {
            return Err(SnapshotError::Truncated {
                what,
                needed: n,
                available: self.remaining(),
            });
        }
        let slice = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    /// Reads one byte.
    pub fn u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.read_exact(1, "u8")?[0])
    }

    /// Reads a boolean (`0`/`1`, other values are rejected).
    pub fn bool(&mut self) -> Result<bool, SnapshotError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(SnapshotError::InvalidData(format!(
                "invalid boolean byte {other}"
            ))),
        }
    }

    /// Reads a little-endian `u32`.
    pub fn u32(&mut self) -> Result<u32, SnapshotError> {
        let b = self.read_exact(4, "u32")?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Reads a little-endian `u64`.
    pub fn u64(&mut self) -> Result<u64, SnapshotError> {
        let b = self.read_exact(8, "u64")?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    /// Reads an `f32` by its raw bit pattern.
    pub fn f32(&mut self) -> Result<f32, SnapshotError> {
        let b = self.read_exact(4, "f32")?;
        Ok(f32::from_bits(u32::from_le_bytes([b[0], b[1], b[2], b[3]])))
    }

    /// Reads an `f64` by its raw bit pattern.
    pub fn f64(&mut self) -> Result<f64, SnapshotError> {
        let b = self.read_exact(8, "f64")?;
        Ok(f64::from_bits(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ])))
    }

    /// Reads a length-prefixed (`u32`) byte string; the length is bounded by
    /// the remaining input.
    pub fn bytes(&mut self) -> Result<&'a [u8], SnapshotError> {
        let len = self.u32()? as usize;
        self.read_exact(len, "bytes")
    }

    /// Reads a length-prefixed (`u32`) UTF-8 string.
    pub fn str(&mut self, what: &'static str) -> Result<&'a str, SnapshotError> {
        let len = self.u32()? as usize;
        let raw = self.read_exact(len, what)?;
        std::str::from_utf8(raw).map_err(|_| SnapshotError::InvalidUtf8(what))
    }
}

/// Fixed header of a snapshot container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotHeader {
    /// Header flags ([`FLAG_ALIFE`], [`FLAG_LUA`]).
    pub flags: u32,
    /// Simulation tick the snapshot was taken at.
    pub tick: u64,
    /// Fixed tick rate.
    pub hz: u32,
    /// Number of simulated agents.
    pub agents: u32,
    /// World seed (reserved; see the module docs).
    pub seed: u64,
    /// Level name (compatibility check).
    pub level: String,
    /// Asset root (informational).
    pub root: String,
}

impl Default for SnapshotHeader {
    fn default() -> Self {
        Self {
            flags: 0,
            tick: 0,
            hz: 60,
            agents: 0,
            seed: 0,
            level: String::new(),
            root: String::new(),
        }
    }
}

/// A parsed container: header plus the raw section payloads in file order.
#[derive(Clone, Debug, PartialEq)]
pub struct ParsedSnapshot<'a> {
    /// Container format version (always [`FORMAT_VERSION`] after parsing).
    pub version: u32,
    /// Numeric and string header fields.
    pub header: SnapshotHeader,
    sections: Vec<(u32, &'a [u8])>,
}

impl<'a> ParsedSnapshot<'a> {
    /// Payload of section `id`, if present.
    pub fn section(&self, id: u32) -> Option<&'a [u8]> {
        self.sections
            .iter()
            .find(|(sid, _)| *sid == id)
            .map(|(_, data)| *data)
    }

    /// All sections in file order.
    pub fn sections(&self) -> &[(u32, &'a [u8])] {
        &self.sections
    }

    /// Number of sections.
    pub fn section_count(&self) -> usize {
        self.sections.len()
    }

    /// Total on-disk size of the container header for this snapshot (fixed
    /// prefix + strings + section count; excludes the section table, section
    /// payloads and the checksum trailer).
    pub fn header_bytes(&self) -> usize {
        FIXED_PREFIX_BYTES
            + 4
            + self.header.level.len()
            + 4
            + self.header.root.len()
            + 4
    }
}

/// Encodes a container from `header` and `sections` (ids must be unique).
pub fn encode_container(
    header: &SnapshotHeader,
    sections: &[(u32, &[u8])],
) -> Result<Vec<u8>, SnapshotError> {
    append_container(header, sections, Vec::new(), 0)
}

/// Append the unchanged snapshot format to an archive prefix and reserve
/// room for the caller's trailer. Neither is included in the world checksum.
pub fn append_container(
    header: &SnapshotHeader,
    sections: &[(u32, &[u8])],
    prefix: Vec<u8>,
    trailer_capacity: usize,
) -> Result<Vec<u8>, SnapshotError> {
    append_streamed_container(header, sections, prefix, trailer_capacity, None, |_| Ok(()))
}

/// Stream a large leading section directly into the archive. Backpatch its
/// length before computing the checksum. The size hint is only for allocation.
pub fn append_streamed_container(
    header: &SnapshotHeader,
    sections: &[(u32, &[u8])],
    prefix: Vec<u8>,
    trailer_capacity: usize,
    first: Option<(u32, usize)>,
    write_first: impl FnOnce(&mut Writer) -> Result<(), SnapshotError>,
) -> Result<Vec<u8>, SnapshotError> {
    let count = sections.len() + usize::from(first.is_some());
    if header.flags & !KNOWN_FLAGS != 0 {
        return Err(SnapshotError::UnknownFlags(header.flags & !KNOWN_FLAGS));
    }
    if header.level.len() > MAX_STRING_BYTES {
        return Err(SnapshotError::StringTooLong {
            what: "level",
            len: header.level.len(),
            max: MAX_STRING_BYTES,
        });
    }
    if header.root.len() > MAX_STRING_BYTES {
        return Err(SnapshotError::StringTooLong {
            what: "root",
            len: header.root.len(),
            max: MAX_STRING_BYTES,
        });
    }
    if count > MAX_SECTIONS {
        return Err(SnapshotError::TooManySections(count));
    }
    for (i, (id, _)) in sections.iter().enumerate() {
        if first.is_some_and(|(key, _)| key == *id) || sections[..i].iter().any(|(prev, _)| prev == id) {
            return Err(SnapshotError::DuplicateSection(*id));
        }
    }
    let payload_len: usize = sections.iter().map(|(_, data)| 8 + data.len()).sum();
    let start = prefix.len();
    let mut w = Writer { buf: prefix };
    let extra = first.map_or(0, |(_, hint)| hint.saturating_add(8));
    w.buf.try_reserve_exact((
        FIXED_PREFIX_BYTES
            + 8
            + header.level.len()
            + header.root.len()
            + 4
            + payload_len
            + CHECKSUM_BYTES
            ).saturating_add(trailer_capacity).saturating_add(extra),
    ).map_err(|_| SnapshotError::InvalidData("cannot reserve world archive".into()))?;
    w.u8(MAGIC[0]);
    w.u8(MAGIC[1]);
    w.u8(MAGIC[2]);
    w.u8(MAGIC[3]);
    w.u8(MAGIC[4]);
    w.u8(MAGIC[5]);
    w.u8(MAGIC[6]);
    w.u8(MAGIC[7]);
    w.u32(FORMAT_VERSION);
    w.u32(header.flags);
    w.u64(header.tick);
    w.u32(header.hz);
    w.u32(header.agents);
    w.u64(header.seed);
    w.str(&header.level);
    w.str(&header.root);
    w.u32(count as u32);
    if let Some((id, _)) = first {
        w.u32(id);
        let offset = w.buf.len();
        w.u32(0);
        write_first(&mut w)?;
        let len = u32::try_from(w.buf.len() - offset - 4)
            .map_err(|_| SnapshotError::InvalidData("section exceeds u32 length".into()))?;
        w.buf[offset..offset + 4].copy_from_slice(&len.to_le_bytes());
        // A variable-length section can exceed the initial hint.
        w.buf.try_reserve_exact(payload_len.saturating_add(CHECKSUM_BYTES).saturating_add(trailer_capacity))
            .map_err(|_| SnapshotError::InvalidData("cannot reserve archive trailer".into()))?;
    }
    for (id, data) in sections {
        w.u32(*id);
        w.u32(data.len() as u32);
        w.buf.extend_from_slice(data);
    }
    let crc = crc32(&w.buf[start..]);
    w.u32(crc);
    Ok(w.finish())
}

/// Parses and validates a container: magic, version, flags, section table and
/// the CRC32 trailer. Unknown section ids are kept (the caller decides).
pub fn parse_container(bytes: &[u8]) -> Result<ParsedSnapshot<'_>, SnapshotError> {
    let mut r = Reader::new(bytes);
    let magic = r.read_exact(8, "magic")?;
    if magic != MAGIC {
        return Err(SnapshotError::BadMagic);
    }
    let version = r.u32()?;
    if version != FORMAT_VERSION {
        return Err(SnapshotError::UnsupportedVersion {
            found: version,
            supported: FORMAT_VERSION,
        });
    }
    let flags = r.u32()?;
    if flags & !KNOWN_FLAGS != 0 {
        return Err(SnapshotError::UnknownFlags(flags & !KNOWN_FLAGS));
    }
    let tick = r.u64()?;
    let hz = r.u32()?;
    let agents = r.u32()?;
    let seed = r.u64()?;
    let level = read_bounded_str(&mut r, "level")?;
    let root = read_bounded_str(&mut r, "root")?;
    let count = r.u32()? as usize;
    if count > MAX_SECTIONS {
        return Err(SnapshotError::TooManySections(count));
    }
    let mut sections: Vec<(u32, &[u8])> = Vec::with_capacity(count);
    for _ in 0..count {
        let id = r.u32()?;
        let len = r.u32()? as usize;
        let data = r.read_exact(len, "section payload")?;
        if sections.iter().any(|(prev, _)| *prev == id) {
            return Err(SnapshotError::DuplicateSection(id));
        }
        sections.push((id, data));
    }
    // The checksum trailer must be exactly the last 4 bytes of the file.
    if r.remaining() < CHECKSUM_BYTES {
        return Err(SnapshotError::Truncated {
            what: "checksum",
            needed: CHECKSUM_BYTES,
            available: r.remaining(),
        });
    }
    if r.remaining() > CHECKSUM_BYTES {
        return Err(SnapshotError::TrailingBytes(r.remaining() - CHECKSUM_BYTES));
    }
    let stored = r.u32()?;
    let body = &bytes[..bytes.len() - CHECKSUM_BYTES];
    let actual = crc32(body);
    if stored != actual {
        return Err(SnapshotError::ChecksumMismatch {
            expected: stored,
            actual,
        });
    }
    Ok(ParsedSnapshot {
        version,
        header: SnapshotHeader {
            flags,
            tick,
            hz,
            agents,
            seed,
            level: level.to_owned(),
            root: root.to_owned(),
        },
        sections,
    })
}

fn read_bounded_str<'a>(
    r: &mut Reader<'a>,
    what: &'static str,
) -> Result<&'a str, SnapshotError> {
    let len = r.u32()? as usize;
    if len > MAX_STRING_BYTES {
        return Err(SnapshotError::StringTooLong {
            what,
            len,
            max: MAX_STRING_BYTES,
        });
    }
    let raw = r.read_exact(len, what)?;
    std::str::from_utf8(raw).map_err(|_| SnapshotError::InvalidUtf8(what))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_header() -> SnapshotHeader {
        SnapshotHeader {
            flags: FLAG_ALIFE,
            tick: 600,
            hz: 60,
            agents: 1000,
            seed: 0x1234_5678_9ABC_DEF0,
            level: "factory".to_owned(),
            root: r"D:\Games\GlobalWarRust".to_owned(),
        }
    }

    #[test]
    fn crc32_matches_standard_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"GWESNAP"), crc32(b"GWESNAP"));
        assert_ne!(crc32(b"a"), crc32(b"b"));
    }

    #[test]
    fn writer_reader_primitives_roundtrip_bit_exact() {
        let mut w = Writer::new();
        w.u8(0xAB);
        w.bool(true);
        w.bool(false);
        w.u32(0xDEAD_BEEF);
        w.u64(0x0123_4567_89AB_CDEF);
        w.f32(-0.0);
        w.f32(f32::from_bits(0x7FC0_1234)); // NaN payload preserved
        w.f64(-1.5e-300);
        w.bytes(&[1, 2, 3]);
        w.str("labx8");
        let buf = w.finish();
        let mut r = Reader::new(&buf);
        assert_eq!(r.u8().unwrap(), 0xAB);
        assert!(r.bool().unwrap());
        assert!(!r.bool().unwrap());
        assert_eq!(r.u32().unwrap(), 0xDEAD_BEEF);
        assert_eq!(r.u64().unwrap(), 0x0123_4567_89AB_CDEF);
        assert_eq!(r.f32().unwrap().to_bits(), (-0.0f32).to_bits());
        assert_eq!(r.f32().unwrap().to_bits(), 0x7FC0_1234);
        assert_eq!(r.f64().unwrap().to_bits(), (-1.5e-300f64).to_bits());
        assert_eq!(r.bytes().unwrap(), &[1, 2, 3]);
        assert_eq!(r.str("test").unwrap(), "labx8");
        assert!(r.is_empty());
        // Reads past the end are errors, not panics.
        assert!(matches!(r.u8(), Err(SnapshotError::Truncated { .. })));
        assert!(matches!(r.u64(), Err(SnapshotError::Truncated { .. })));
        assert!(matches!(r.bytes(), Err(SnapshotError::Truncated { .. })));
    }

    #[test]
    fn reader_rejects_invalid_bool_and_utf8() {
        let mut w = Writer::new();
        w.u8(2);
        let buf = w.finish();
        assert!(matches!(
            Reader::new(&buf).bool(),
            Err(SnapshotError::InvalidData(_))
        ));
        let mut w = Writer::new();
        w.u32(2);
        w.u8(0xFF);
        w.u8(0xFE);
        let buf = w.finish();
        assert_eq!(
            Reader::new(&buf).str("name"),
            Err(SnapshotError::InvalidUtf8("name"))
        );
    }

    #[test]
    fn container_roundtrip_preserves_header_and_sections() {
        let header = sample_header();
        let sim = vec![1u8, 2, 3, 4, 5];
        let nav = vec![9u8; 128];
        let bytes = encode_container(&header, &[(1, &sim), (3, &nav)]).unwrap();
        let parsed = parse_container(&bytes).unwrap();
        assert_eq!(parsed.version, FORMAT_VERSION);
        assert_eq!(parsed.header, header);
        assert_eq!(parsed.section_count(), 2);
        assert_eq!(parsed.section(1), Some(sim.as_slice()));
        assert_eq!(parsed.section(3), Some(nav.as_slice()));
        assert_eq!(parsed.section(2), None);
        assert_eq!(
            parsed.header_bytes(),
            FIXED_PREFIX_BYTES + 4 + "factory".len() + 4 + r"D:\Games\GlobalWarRust".len() + 4
        );
        // 8 magic + 4 version + 4 flags + 8 tick + 4 hz + 4 agents + 8 seed = 40.
        assert_eq!(&bytes[..8], &MAGIC);
    }

    #[test]
    fn every_truncation_is_a_clean_error() {
        let header = sample_header();
        let bytes = encode_container(&header, &[(7, b"payload")]).unwrap();
        for cut in 0..bytes.len() {
            let res = parse_container(&bytes[..cut]);
            assert!(res.is_err(), "prefix of {cut} bytes must not parse");
        }
        assert!(matches!(
            parse_container(&bytes[..4]),
            Err(SnapshotError::Truncated { .. })
        ));
        // Cut inside the checksum trailer only.
        assert!(matches!(
            parse_container(&bytes[..bytes.len() - 1]),
            Err(SnapshotError::Truncated { .. })
        ));
    }

    #[test]
    fn bad_magic_and_unsupported_version_are_reported() {
        let mut bytes = encode_container(&sample_header(), &[(1, b"x")]).unwrap();
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert_eq!(parse_container(&bad), Err(SnapshotError::BadMagic));
        // Version is validated before the checksum, so patching it is enough.
        let next = FORMAT_VERSION + 1;
        bytes[8..12].copy_from_slice(&next.to_le_bytes());
        assert_eq!(
            parse_container(&bytes),
            Err(SnapshotError::UnsupportedVersion {
                found: next,
                supported: FORMAT_VERSION
            })
        );
    }

    #[test]
    fn checksum_mismatch_and_trailing_bytes_are_detected() {
        let bytes = encode_container(&sample_header(), &[(1, b"hello world")]).unwrap();
        let mut corrupt = bytes.clone();
        let last_payload = corrupt.len() - CHECKSUM_BYTES - 1;
        corrupt[last_payload] ^= 0x01;
        match parse_container(&corrupt) {
            Err(SnapshotError::ChecksumMismatch { expected, actual }) => {
                assert_ne!(expected, actual);
            }
            other => panic!("expected checksum mismatch, got {other:?}"),
        }
        let mut extended = bytes.clone();
        extended.push(0);
        assert_eq!(parse_container(&extended), Err(SnapshotError::TrailingBytes(1)));
    }

    #[test]
    fn structurally_invalid_containers_are_rejected() {
        let header = SnapshotHeader {
            flags: 0,
            level: "x".to_owned(),
            ..SnapshotHeader::default()
        };
        // Duplicate section id on encode.
        assert_eq!(
            encode_container(&header, &[(1, b"a"), (1, b"b")]),
            Err(SnapshotError::DuplicateSection(1))
        );
        // Unknown flag on encode.
        let bad_flags = SnapshotHeader {
            flags: 0x80,
            ..header.clone()
        };
        assert_eq!(
            encode_container(&bad_flags, &[]),
            Err(SnapshotError::UnknownFlags(0x80))
        );
        // Oversized string on encode.
        let big = SnapshotHeader {
            level: "x".repeat(MAX_STRING_BYTES + 1),
            ..header.clone()
        };
        assert!(matches!(
            encode_container(&big, &[]),
            Err(SnapshotError::StringTooLong { what: "level", .. })
        ));
        // Too many sections on encode.
        let many: Vec<(u32, &[u8])> = (0..=MAX_SECTIONS as u32).map(|i| (i, &b""[..])).collect();
        assert!(matches!(
            encode_container(&header, &many),
            Err(SnapshotError::TooManySections(_))
        ));
        // Duplicate section id in a hand-built (valid CRC) container.
        let mut w = Writer::new();
        w.u8(MAGIC[0]);
        w.u8(MAGIC[1]);
        w.u8(MAGIC[2]);
        w.u8(MAGIC[3]);
        w.u8(MAGIC[4]);
        w.u8(MAGIC[5]);
        w.u8(MAGIC[6]);
        w.u8(MAGIC[7]);
        w.u32(FORMAT_VERSION);
        w.u32(0);
        w.u64(0);
        w.u32(60);
        w.u32(0);
        w.u64(0);
        w.str("x");
        w.str("");
        w.u32(2);
        w.u32(5);
        w.u32(0);
        w.u32(5);
        w.u32(0);
        let crc = crc32(&w.buf);
        w.u32(crc);
        let dup = w.finish();
        assert_eq!(parse_container(&dup), Err(SnapshotError::DuplicateSection(5)));
        // Section count over the cap is rejected before any allocation.
        let mut w = Writer::new();
        w.u8(MAGIC[0]);
        w.u8(MAGIC[1]);
        w.u8(MAGIC[2]);
        w.u8(MAGIC[3]);
        w.u8(MAGIC[4]);
        w.u8(MAGIC[5]);
        w.u8(MAGIC[6]);
        w.u8(MAGIC[7]);
        w.u32(FORMAT_VERSION);
        w.u32(0);
        w.u64(0);
        w.u32(60);
        w.u32(0);
        w.u64(0);
        w.str("x");
        w.str("");
        w.u32((MAX_SECTIONS + 1) as u32);
        assert!(matches!(
            parse_container(&w.finish()),
            Err(SnapshotError::TooManySections(_))
        ));
    }

    #[test]
    fn empty_payload_sections_roundtrip() {
        let bytes = encode_container(&sample_header(), &[(9, &[])]).unwrap();
        let parsed = parse_container(&bytes).unwrap();
        assert_eq!(parsed.section(9), Some(&[][..]));
        // A container without sections at all is structurally valid.
        let bytes = encode_container(&sample_header(), &[]).unwrap();
        let parsed = parse_container(&bytes).unwrap();
        assert_eq!(parsed.section_count(), 0);
    }
}
