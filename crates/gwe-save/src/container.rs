//! `GWESAVE\0` v1 container: metadata, a sorted section table, payload and a
//! CRC32 trailer.
//!
//! See the [crate docs](crate) for the exact byte layout. In short:
//!
//! ```text
//! "GWESAVE\0" | version u32 | flags u32 | metadata | section_count u32
//! section table (name, version, flags, len, offset) * count
//! payload | crc32 u32
//! ```
//!
//! Sections are always written sorted by name (bytewise ascending) and the
//! payload follows that order, so encoding the same [`SaveFile`] yields the
//! exact same bytes. Parsing accepts any section-table order and re-sorts the
//! sections; every truncation, bad magic, bad version, bad flag, checksum
//! mismatch, oversized or out-of-bounds section is a typed [`SaveError`].

use std::sync::atomic::{AtomicU64, Ordering};

use crate::codec::{Reader, Writer};
use crate::crc32::crc32;
use crate::error::SaveError;

/// Total number of container encode calls in this process (`SaveFile::encode`
/// and `SaveFile::encode_with_slot`).
static ENCODE_CALLS: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// Per-thread encode counter (a save encodes on the thread that starts
    /// it, so a test can prove "one encode per save" without racing other
    /// tests running in parallel).
    static ENCODE_CALLS_TLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Container encodes performed on the current thread (diagnostics for the
/// "one encode per save" rule of plan 53 S1: a save bumps this exactly once).
pub fn encode_calls() -> u64 {
    ENCODE_CALLS_TLS.with(|calls| calls.get())
}

/// Container encodes performed on all threads since process start.
pub fn encode_calls_total() -> u64 {
    ENCODE_CALLS.load(Ordering::Relaxed)
}

/// Resets the current thread's [`encode_calls`] counter to zero.
pub fn reset_encode_calls() {
    ENCODE_CALLS_TLS.with(|calls| calls.set(0));
}

fn count_encode() {
    ENCODE_CALLS.fetch_add(1, Ordering::Relaxed);
    ENCODE_CALLS_TLS.with(|calls| calls.set(calls.get() + 1));
}

/// Container magic (`GWESAVE\0`, the successor of `GWESNAP\0`).
pub const MAGIC: [u8; 8] = *b"GWESAVE\0";
/// Container format version written by [`SaveFile::encode`].
///
/// * `1` — initial container (plan 44, stage 44B).
pub const FORMAT_VERSION: u32 = 1;
/// Header flag bits defined by [`FORMAT_VERSION`] (none yet: reserved).
pub const KNOWN_FLAGS: u32 = 0;
/// Section flag: the section is required for the save to be applied (unknown
/// or missing required sections are for the loader to reject).
pub const SECTION_FLAG_REQUIRED: u32 = 1;
/// Every section flag bit defined by [`FORMAT_VERSION`].
pub const KNOWN_SECTION_FLAGS: u32 = SECTION_FLAG_REQUIRED;
/// Maximum number of sections in one container.
pub const MAX_SECTIONS: usize = 64;
/// Maximum byte length of a section name.
pub const MAX_SECTION_NAME_BYTES: usize = 64;
/// Maximum byte length of a metadata string (`slot`, `display_name`, `level`,
/// `engine_version`).
pub const MAX_META_STRING_BYTES: usize = 1024;
/// Maximum payload size of one section.
pub const MAX_SECTION_BYTES: usize = 64 * 1024 * 1024;
/// Maximum size of the whole save file.
pub const MAX_FILE_BYTES: usize = 256 * 1024 * 1024;
/// Size of the CRC32 trailer.
pub const CHECKSUM_BYTES: usize = 4;

/// Metadata stored in the container header.
///
/// Everything a save menu needs to list a slot without decoding the sections:
/// the slot and its display name, the level and the level/asset fingerprint
/// the save belongs to, the simulation tick and in-game clock, the hours
/// played, the save wall-clock timestamp and the engine version string.
#[derive(Clone, Debug, PartialEq)]
pub struct SaveMetadata {
    /// Slot name (the file stem the save is stored under, e.g. `"quick"`).
    pub slot: String,
    /// Human-readable save name (`""` = fall back to `slot`).
    pub display_name: String,
    /// Level name (`"factory"`, `"l01_escape"`, ...).
    pub level: String,
    /// Level/asset fingerprint (`level.geom` + `cform` + `level.ltx` +
    /// `system.ltx`), checked by the loader before applying a save.
    pub fingerprint: [u8; 16],
    /// Simulation tick the save was taken at.
    pub tick: u64,
    /// In-game clock, milliseconds.
    pub game_time_ms: u64,
    /// Hours played.
    pub hours: f64,
    /// Unix timestamp of the save, milliseconds.
    pub saved_at_ms: u64,
    /// Version string of the engine that wrote the save.
    pub engine_version: String,
}

impl Default for SaveMetadata {
    fn default() -> Self {
        Self {
            slot: String::new(),
            display_name: String::new(),
            level: String::new(),
            fingerprint: [0u8; 16],
            tick: 0,
            game_time_ms: 0,
            hours: 0.0,
            saved_at_ms: 0,
            engine_version: String::new(),
        }
    }
}

/// One named container section.
///
/// `version` is the section payload format version owned by the subsystem
/// that writes the section; `flags` carries [`SECTION_FLAG_REQUIRED`]-style
/// bits (never unknown bits).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Section {
    /// Section name (`"World/Sim"`, `"Player"`, `"Lua"`, ...).
    pub name: String,
    /// Section payload format version.
    pub version: u32,
    /// Section flags ([`SECTION_FLAG_REQUIRED`]).
    pub flags: u32,
    /// Section payload bytes.
    pub bytes: Vec<u8>,
}

impl Section {
    /// Section with `flags = 0`.
    pub fn new(name: impl Into<String>, version: u32, bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            version,
            flags: 0,
            bytes: bytes.into(),
        }
    }

    /// Marks the section as required ([`SECTION_FLAG_REQUIRED`]).
    pub fn required(mut self) -> Self {
        self.flags |= SECTION_FLAG_REQUIRED;
        self
    }

    /// `true` when [`SECTION_FLAG_REQUIRED`] is set.
    pub fn is_required(&self) -> bool {
        self.flags & SECTION_FLAG_REQUIRED != 0
    }
}

/// A parsed or assembled save: metadata plus sections sorted by name.
///
/// The sections are kept sorted by name (bytewise ascending) at all times,
/// which is what makes [`SaveFile::encode`] deterministic.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SaveFile {
    /// Container metadata.
    pub metadata: SaveMetadata,
    sections: Vec<Section>,
}

impl SaveFile {
    /// Save with `metadata` and no sections.
    pub fn new(metadata: SaveMetadata) -> Self {
        Self {
            metadata,
            sections: Vec::new(),
        }
    }

    /// Sections in canonical order (sorted by name).
    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    /// Section called `name`.
    pub fn section(&self, name: &str) -> Option<&Section> {
        self.sections.iter().find(|section| section.name == name)
    }

    /// Payload bytes of section `name`.
    pub fn section_bytes(&self, name: &str) -> Option<&[u8]> {
        self.section(name).map(|section| section.bytes.as_slice())
    }

    /// Mutable access to section `name`.
    pub fn section_mut(&mut self, name: &str) -> Option<&mut Section> {
        self.sections.iter_mut().find(|section| section.name == name)
    }

    /// Adds `section`, replacing an existing section with the same name.
    pub fn set_section(&mut self, section: Section) -> Result<(), SaveError> {
        validate_section_name(&section.name)?;
        validate_section_flags(&section.name, section.flags)?;
        match self
            .sections
            .iter_mut()
            .find(|existing| existing.name == section.name)
        {
            Some(existing) => *existing = section,
            None => {
                if self.sections.len() >= MAX_SECTIONS {
                    return Err(SaveError::TooManySections(self.sections.len() + 1));
                }
                self.sections.push(section);
                self.sections.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
            }
        }
        Ok(())
    }

    /// Adds `section`; fails when a section with the same name already
    /// exists ([`SaveError::DuplicateSection`]).
    pub fn add_section(&mut self, section: Section) -> Result<(), SaveError> {
        if self.section(&section.name).is_some() {
            return Err(SaveError::DuplicateSection(section.name));
        }
        self.set_section(section)
    }

    /// Removes and returns section `name`.
    pub fn remove_section(&mut self, name: &str) -> Option<Section> {
        let index = self.sections.iter().position(|s| s.name == name)?;
        Some(self.sections.remove(index))
    }

    /// Serialized size for admission control, without encoding the payload.
    /// The worker still validates the complete metadata and section table.
    pub(crate) fn encoded_size(&self) -> u64 {
        self.sections.iter().fold(
            (header_fixed_bytes(&self.metadata) + CHECKSUM_BYTES) as u64,
            |n, section| n.saturating_add(24)
                .saturating_add(section.name.len() as u64)
                .saturating_add(section.bytes.len() as u64),
        )
    }

    /// Encodes the container (canonical, deterministic bytes).
    pub fn encode(&self) -> Result<Vec<u8>, SaveError> {
        self.encode_impl(None)
    }

    /// Like [`SaveFile::encode`], but an empty `metadata.slot` is written as
    /// `slot` instead of an empty string (used by slot writes without cloning
    /// and re-encoding the container).
    pub fn encode_with_slot(&self, slot: &str) -> Result<Vec<u8>, SaveError> {
        self.encode_impl(Some(slot))
    }

    fn encode_impl(&self, slot_override: Option<&str>) -> Result<Vec<u8>, SaveError> {
        count_encode();
        // Metadata is tiny (strings only): filling an empty slot name on a
        // local copy avoids cloning the sections and encoding twice.
        let mut metadata = self.metadata.clone();
        if metadata.slot.is_empty() {
            if let Some(slot) = slot_override {
                metadata.slot = slot.to_owned();
            }
        }
        let metadata = &metadata;
        if self.sections.len() > MAX_SECTIONS {
            return Err(SaveError::TooManySections(self.sections.len()));
        }
        validate_metadata(metadata)?;
        let mut sorted: Vec<&Section> = self.sections.iter().collect();
        sorted.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        let mut payload_len = 0usize;
        let mut table_bytes = 0usize;
        for (index, section) in sorted.iter().enumerate() {
            validate_section_name(&section.name)?;
            validate_section_flags(&section.name, section.flags)?;
            if index > 0 && sorted[index - 1].name == section.name {
                return Err(SaveError::DuplicateSection(section.name.clone()));
            }
            if section.bytes.len() > MAX_SECTION_BYTES {
                return Err(SaveError::SectionTooLarge {
                    section: section.name.clone(),
                    len: section.bytes.len(),
                    max: MAX_SECTION_BYTES,
                });
            }
            table_bytes += 4 + section.name.len() + 4 + 4 + 4 + 8;
            payload_len = payload_len
                .checked_add(section.bytes.len())
                .ok_or(SaveError::FileTooLarge {
                    len: usize::MAX,
                    max: MAX_FILE_BYTES,
                })?;
        }
        if payload_len > MAX_SECTION_BYTES * MAX_SECTIONS {
            return Err(SaveError::FileTooLarge {
                len: payload_len,
                max: MAX_FILE_BYTES,
            });
        }
        let mut w = Writer::with_capacity(
            (header_fixed_bytes(metadata) + table_bytes + payload_len).min(16 * 1024 * 1024),
        );
        w.u8(MAGIC[0]);
        w.u8(MAGIC[1]);
        w.u8(MAGIC[2]);
        w.u8(MAGIC[3]);
        w.u8(MAGIC[4]);
        w.u8(MAGIC[5]);
        w.u8(MAGIC[6]);
        w.u8(MAGIC[7]);
        w.u32(FORMAT_VERSION);
        w.u32(0); // container flags: no bits defined by v1
        write_metadata(&mut w, metadata);
        w.u32(sorted.len() as u32);
        let mut offset = 0u64;
        for section in &sorted {
            w.str(&section.name);
            w.u32(section.version);
            w.u32(section.flags);
            w.u32(section.bytes.len() as u32);
            w.u64(offset);
            offset += section.bytes.len() as u64;
        }
        for section in &sorted {
            w.raw(&section.bytes);
        }
        let total = w.len() + CHECKSUM_BYTES;
        if total > MAX_FILE_BYTES {
            return Err(SaveError::FileTooLarge {
                len: total,
                max: MAX_FILE_BYTES,
            });
        }
        let crc = crc32(w.as_slice());
        w.u32(crc);
        Ok(w.into_vec())
    }

    /// Parses and validates a container (magic, version, flags, metadata,
    /// section table bounds, CRC32 trailer).
    ///
    /// Sections come back sorted by name, so `encode(parse(x)) == x` for a
    /// canonical file.
    pub fn parse(bytes: &[u8]) -> Result<Self, SaveError> {
        if bytes.len() > MAX_FILE_BYTES {
            return Err(SaveError::FileTooLarge {
                len: bytes.len(),
                max: MAX_FILE_BYTES,
            });
        }
        let mut r = Reader::new(bytes);
        let magic = r.read_exact(8, "magic")?;
        if magic != MAGIC {
            return Err(SaveError::BadMagic);
        }
        let version = r.u32()?;
        if version != FORMAT_VERSION {
            return Err(SaveError::UnsupportedVersion {
                found: version,
                supported: FORMAT_VERSION,
            });
        }
        let flags = r.u32()?;
        if flags & !KNOWN_FLAGS != 0 {
            return Err(SaveError::UnknownFlags(flags & !KNOWN_FLAGS));
        }
        let metadata = read_metadata(&mut r)?;
        let count = r.u32()? as usize;
        if count > MAX_SECTIONS {
            return Err(SaveError::TooManySections(count));
        }
        // Each table entry needs at least 4 + 4 + 4 + 4 + 8 bytes plus a name.
        if count > r.remaining() / 24 {
            return Err(SaveError::Truncated {
                what: "section table",
                needed: count.saturating_mul(24),
                available: r.remaining(),
            });
        }
        struct Entry {
            name: String,
            version: u32,
            flags: u32,
            len: usize,
            offset: u64,
        }
        let mut entries: Vec<Entry> = Vec::with_capacity(count);
        for _ in 0..count {
            let name = r
                .str_limited(MAX_SECTION_NAME_BYTES, "section name")?
                .to_owned();
            validate_section_name(&name)?;
            if entries.iter().any(|entry| entry.name == name) {
                return Err(SaveError::DuplicateSection(name));
            }
            let version = r.u32()?;
            let flags = r.u32()?;
            validate_section_flags(&name, flags)?;
            let len = r.u32()? as usize;
            let offset = r.u64()?;
            entries.push(Entry {
                name,
                version,
                flags,
                len,
                offset,
            });
        }
        let payload_start = r.position();
        if bytes.len() < payload_start + CHECKSUM_BYTES {
            return Err(SaveError::Truncated {
                what: "checksum",
                needed: CHECKSUM_BYTES,
                available: bytes.len().saturating_sub(payload_start),
            });
        }
        let payload_end = bytes.len() - CHECKSUM_BYTES;
        let payload_len = payload_end - payload_start;
        let payload = &bytes[payload_start..payload_end];
        let mut sections: Vec<Section> = Vec::with_capacity(count);
        for entry in entries {
            if entry.len > MAX_SECTION_BYTES {
                return Err(SaveError::SectionTooLarge {
                    section: entry.name,
                    len: entry.len,
                    max: MAX_SECTION_BYTES,
                });
            }
            let start = usize::try_from(entry.offset).map_err(|_| SaveError::SectionOutOfBounds {
                section: entry.name.clone(),
                offset: entry.offset,
                len: entry.len,
                payload: payload_len,
            })?;
            let end = start
                .checked_add(entry.len)
                .filter(|end| *end <= payload_len)
                .ok_or_else(|| SaveError::SectionOutOfBounds {
                    section: entry.name.clone(),
                    offset: entry.offset,
                    len: entry.len,
                    payload: payload_len,
                })?;
            sections.push(Section {
                name: entry.name,
                version: entry.version,
                flags: entry.flags,
                bytes: payload[start..end].to_vec(),
            });
        }
        sections.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
        let stored = u32::from_le_bytes([
            bytes[payload_end],
            bytes[payload_end + 1],
            bytes[payload_end + 2],
            bytes[payload_end + 3],
        ]);
        let actual = crc32(&bytes[..payload_end]);
        if stored != actual {
            return Err(SaveError::ChecksumMismatch {
                expected: stored,
                actual,
            });
        }
        Ok(Self { metadata, sections })
    }
}

/// Fixed header bytes before the section table, excluding the table itself.
fn header_fixed_bytes(metadata: &SaveMetadata) -> usize {
    8 + 4 + 4 // magic, version, flags
        + 4 + metadata.slot.len()
        + 4 + metadata.display_name.len()
        + 4 + metadata.level.len()
        + 16 // fingerprint
        + 8 + 8 + 8 + 8 // tick, game_time_ms, hours, saved_at_ms
        + 4 + metadata.engine_version.len()
        + 4 // section count
}

fn validate_metadata(metadata: &SaveMetadata) -> Result<(), SaveError> {
    for (field, value) in [
        ("metadata.slot", metadata.slot.as_str()),
        ("metadata.display_name", metadata.display_name.as_str()),
        ("metadata.level", metadata.level.as_str()),
        ("metadata.engine_version", metadata.engine_version.as_str()),
    ] {
        if value.len() > MAX_META_STRING_BYTES {
            return Err(SaveError::LimitExceeded {
                what: field,
                value: value.len(),
                limit: MAX_META_STRING_BYTES,
            });
        }
    }
    Ok(())
}

fn validate_section_name(name: &str) -> Result<(), SaveError> {
    if name.is_empty() || name.len() > MAX_SECTION_NAME_BYTES || name.chars().any(char::is_control) {
        return Err(SaveError::InvalidSectionName(name.to_owned()));
    }
    Ok(())
}

fn validate_section_flags(name: &str, flags: u32) -> Result<(), SaveError> {
    if flags & !KNOWN_SECTION_FLAGS != 0 {
        return Err(SaveError::UnknownSectionFlags {
            section: name.to_owned(),
            flags: flags & !KNOWN_SECTION_FLAGS,
        });
    }
    Ok(())
}

fn write_metadata(w: &mut Writer, metadata: &SaveMetadata) {
    w.str(&metadata.slot);
    w.str(&metadata.display_name);
    w.str(&metadata.level);
    w.raw(&metadata.fingerprint);
    w.u64(metadata.tick);
    w.u64(metadata.game_time_ms);
    w.f64(metadata.hours);
    w.u64(metadata.saved_at_ms);
    w.str(&metadata.engine_version);
}

fn read_metadata(r: &mut Reader<'_>) -> Result<SaveMetadata, SaveError> {
    let slot = r.str_limited(MAX_META_STRING_BYTES, "metadata.slot")?.to_owned();
    let display_name = r
        .str_limited(MAX_META_STRING_BYTES, "metadata.display_name")?
        .to_owned();
    let level = r
        .str_limited(MAX_META_STRING_BYTES, "metadata.level")?
        .to_owned();
    let _fingerprint = r.read_exact(16, "metadata.fingerprint")?;
    let mut fingerprint = [0u8; 16];
    fingerprint.copy_from_slice(_fingerprint);
    let tick = r.u64()?;
    let game_time_ms = r.u64()?;
    let hours = r.f64()?;
    let saved_at_ms = r.u64()?;
    let engine_version = r
        .str_limited(MAX_META_STRING_BYTES, "metadata.engine_version")?
        .to_owned();
    Ok(SaveMetadata {
        slot,
        display_name,
        level,
        fingerprint,
        tick,
        game_time_ms,
        hours,
        saved_at_ms,
        engine_version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_metadata() -> SaveMetadata {
        SaveMetadata {
            slot: "quick".to_owned(),
            display_name: "Быстрое сохранение".to_owned(),
            level: "factory".to_owned(),
            fingerprint: [
                0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE,
                0xFF, 0x00,
            ],
            tick: 12_345,
            game_time_ms: 3_600_500,
            hours: 2.75,
            saved_at_ms: 1_766_000_000_123,
            engine_version: "gwe 0.1.0".to_owned(),
        }
    }

    fn sample_file() -> SaveFile {
        let mut file = SaveFile::new(sample_metadata());
        file.set_section(Section::new("World/Sim", 1, vec![1, 2, 3, 4]))
            .unwrap();
        file.set_section(Section::new("Lua", 1, vec![9, 8, 7]).required())
            .unwrap();
        file.set_section(Section::new("Player", 2, Vec::new())).unwrap();
        file
    }

    #[test]
    fn container_roundtrip_is_deterministic_and_sorted() {
        let file = sample_file();
        let bytes = file.encode().unwrap();
        assert_eq!(&bytes[..8], &MAGIC);
        assert_eq!(&bytes[8..12], &FORMAT_VERSION.to_le_bytes());
        assert_eq!(&bytes[12..16], &0u32.to_le_bytes());
        let parsed = SaveFile::parse(&bytes).unwrap();
        assert_eq!(parsed, file);
        // Sections come back sorted by name.
        let names: Vec<&str> = parsed.sections().iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Lua", "Player", "World/Sim"]);
        assert_eq!(parsed.section_bytes("Player"), Some(&[][..]));
        assert_eq!(parsed.section_bytes("World/Sim"), Some(&[1, 2, 3, 4][..]));
        assert!(parsed.section("Lua").unwrap().is_required());
        assert_eq!(parsed.section("Player").unwrap().version, 2);
        // Encode is deterministic regardless of insertion order.
        let mut reordered = SaveFile::new(sample_metadata());
        reordered.set_section(Section::new("Player", 2, Vec::new())).unwrap();
        reordered.set_section(Section::new("Lua", 1, vec![9, 8, 7]).required()).unwrap();
        reordered.set_section(Section::new("World/Sim", 1, vec![1, 2, 3, 4])).unwrap();
        assert_eq!(reordered.encode().unwrap(), bytes);
        // Re-encode after parse is byte-identical.
        assert_eq!(parsed.encode().unwrap(), bytes);
        // A container without sections is valid.
        let empty = SaveFile::new(sample_metadata());
        let empty_bytes = empty.encode().unwrap();
        assert_eq!(SaveFile::parse(&empty_bytes).unwrap(), empty);
    }

    #[test]
    fn replacements_and_removals_keep_the_canonical_invariant() {
        let mut file = sample_file();
        file.set_section(Section::new("Player", 3, vec![7])).unwrap();
        assert_eq!(file.section("Player").unwrap().version, 3);
        assert_eq!(file.section_bytes("Player"), Some(&[7u8][..]));
        assert_eq!(file.sections().len(), 3);
        assert!(matches!(
            file.add_section(Section::new("Player", 1, vec![])),
            Err(SaveError::DuplicateSection(name)) if name == "Player"
        ));
        let removed = file.remove_section("Lua").unwrap();
        assert_eq!(removed.name, "Lua");
        assert!(file.section("Lua").is_none());
        assert!(file.remove_section("Lua").is_none());
        // Section names are validated.
        assert!(matches!(
            file.set_section(Section::new("", 1, vec![])),
            Err(SaveError::InvalidSectionName(_))
        ));
        assert!(matches!(
            file.set_section(Section::new("bad\nname", 1, vec![])),
            Err(SaveError::InvalidSectionName(_))
        ));
        let mut flagged = Section::new("X", 1, vec![]);
        flagged.flags = 0x80;
        assert!(matches!(
            file.set_section(flagged),
            Err(SaveError::UnknownSectionFlags { .. })
        ));
    }

    #[test]
    fn every_truncation_and_bit_flip_is_a_clean_error() {
        let bytes = sample_file().encode().unwrap();
        for cut in 0..bytes.len() {
            assert!(
                SaveFile::parse(&bytes[..cut]).is_err(),
                "prefix of {cut} bytes must not parse"
            );
        }
        // Bit flips anywhere in the body break the CRC.
        for index in 0..bytes.len() - CHECKSUM_BYTES {
            let mut corrupt = bytes.clone();
            corrupt[index] ^= 0x01;
            let result = SaveFile::parse(&corrupt);
            assert!(
                result.is_err(),
                "flip at byte {index} must be rejected (got {result:?})"
            );
        }
        // Bit flip inside the CRC trailer: mismatch, not garbage.
        let mut corrupt = bytes.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0x01;
        let actual_crc = crc32(&bytes[..bytes.len() - CHECKSUM_BYTES]);
        let stored = u32::from_le_bytes([
            bytes[bytes.len() - 4],
            bytes[bytes.len() - 3],
            bytes[bytes.len() - 2],
            bytes[bytes.len() - 1],
        ]);
        assert_eq!(stored, actual_crc);
        match SaveFile::parse(&corrupt) {
            Err(SaveError::ChecksumMismatch { expected: e, actual }) => {
                // The last stored byte is the most significant one.
                assert_eq!(e, stored ^ 0x0100_0000);
                assert_eq!(actual, actual_crc);
            }
            other => panic!("expected checksum mismatch, got {other:?}"),
        }
    }

    #[test]
    fn bad_magic_version_flags_are_reported() {
        let bytes = sample_file().encode().unwrap();
        let mut bad = bytes.clone();
        bad[0] = b'X';
        assert_eq!(SaveFile::parse(&bad), Err(SaveError::BadMagic));
        let mut bad = bytes.clone();
        bad[8..12].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        assert_eq!(
            SaveFile::parse(&bad),
            Err(SaveError::UnsupportedVersion {
                found: FORMAT_VERSION + 1,
                supported: FORMAT_VERSION
            })
        );
        let mut bad = bytes.clone();
        bad[12..16].copy_from_slice(&0x4u32.to_le_bytes());
        assert_eq!(SaveFile::parse(&bad), Err(SaveError::UnknownFlags(4)));
        // A GWE snapshot (`GWESNAP\0`) is not a save.
        let snap = b"GWESNAP\0\x02\0\0\0";
        assert_eq!(SaveFile::parse(snap), Err(SaveError::BadMagic));
    }

    #[test]
    fn hand_built_structural_errors_are_rejected() {
        // Builds a container with a valid CRC so the structural checks are hit.
        fn build(meta: &SaveMetadata, table: &[u8], payload: &[u8]) -> Vec<u8> {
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
            write_metadata(&mut w, meta);
            w.u32(0); // section count: the raw table below is appended by hand
            let mut bytes = w.into_vec();
            // Restore section count placeholder: the callers pass a full table
            // (name/version/flags/len/offset...) and we patch the count in.
            let count_pos = bytes.len() - 4;
            let count = u32::from_le_bytes([table[0], table[1], table[2], table[3]]);
            bytes[count_pos..count_pos + 4].copy_from_slice(&count.to_le_bytes());
            bytes.extend_from_slice(&table[4..]);
            bytes.extend_from_slice(payload);
            let crc = crc32(&bytes);
            bytes.extend_from_slice(&crc.to_le_bytes());
            bytes
        }
        let meta = sample_metadata();

        // Duplicate section names.
        let mut table = Writer::new();
        table.u32(2);
        for _ in 0..2 {
            table.str("Lua");
            table.u32(1);
            table.u32(0);
            table.u32(0);
            table.u64(0);
        }
        let bytes = build(&meta, &table.into_vec(), &[]);
        assert_eq!(
            SaveFile::parse(&bytes),
            Err(SaveError::DuplicateSection("Lua".to_owned()))
        );

        // Section range outside the payload.
        let mut table = Writer::new();
        table.u32(1);
        table.str("Lua");
        table.u32(1);
        table.u32(0);
        table.u32(10);
        table.u64(0);
        let bytes = build(&meta, &table.into_vec(), &[1, 2, 3]);
        assert!(matches!(
            SaveFile::parse(&bytes),
            Err(SaveError::SectionOutOfBounds { ref section, len: 10, payload: 3, .. }) if section == "Lua"
        ));

        // Huge offset.
        let mut table = Writer::new();
        table.u32(1);
        table.str("Lua");
        table.u32(1);
        table.u32(0);
        table.u32(0);
        table.u64(u64::MAX);
        let bytes = build(&meta, &table.into_vec(), &[1, 2, 3]);
        assert!(matches!(
            SaveFile::parse(&bytes),
            Err(SaveError::SectionOutOfBounds { .. })
        ));

        // Unknown section flags.
        let mut table = Writer::new();
        table.u32(1);
        table.str("Lua");
        table.u32(1);
        table.u32(0x40);
        table.u32(0);
        table.u64(0);
        let bytes = build(&meta, &table.into_vec(), &[]);
        assert_eq!(
            SaveFile::parse(&bytes),
            Err(SaveError::UnknownSectionFlags {
                section: "Lua".to_owned(),
                flags: 0x40
            })
        );

        // Too many sections declared.
        let mut table = Writer::new();
        table.u32((MAX_SECTIONS + 1) as u32);
        let bytes = build(&meta, &table.into_vec(), &[]);
        assert!(matches!(
            SaveFile::parse(&bytes),
            Err(SaveError::TooManySections(_))
        ));

        // Section larger than allowed.
        let mut table = Writer::new();
        table.u32(1);
        table.str("Lua");
        table.u32(1);
        table.u32(0);
        table.u32((MAX_SECTION_BYTES + 1) as u32);
        table.u64(0);
        let bytes = build(&meta, &table.into_vec(), &[]);
        assert!(matches!(
            SaveFile::parse(&bytes),
            Err(SaveError::SectionTooLarge { ref section, .. }) if section == "Lua"
        ));

        // The encoder rejects an oversized section and oversized metadata.
        let mut file = SaveFile::new(sample_metadata());
        file.set_section(Section::new("Big", 1, vec![0u8; MAX_SECTION_BYTES + 1]))
            .unwrap();
        assert!(matches!(
            file.encode(),
            Err(SaveError::SectionTooLarge { ref section, .. }) if section == "Big"
        ));
        let mut meta = sample_metadata();
        meta.level = "x".repeat(MAX_META_STRING_BYTES + 1);
        let file = SaveFile::new(meta);
        assert!(matches!(
            file.encode(),
            Err(SaveError::LimitExceeded { what: "metadata.level", .. })
        ));
    }
}
