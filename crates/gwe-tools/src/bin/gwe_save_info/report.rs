//! Read-only inspection of `GWESAVE\0` v1 files: builds a [`SaveReport`] for
//! one slot file and a [`SlotListReport`] for a saves directory.
//!
//! The container is never re-implemented here: every structural decision
//! (magic, version, flags, metadata, section table, payload bounds, CRC32) is
//! delegated to `gwe_save::SaveFile::parse`. This module only derives
//! presentation data (canonical payload offsets, known-section lookup, a
//! UTC rendering of `saved_at_ms`) and never writes anything.

use std::fs;
use std::path::Path;

use gwe_save::{
    crc32, SaveError, SaveFile, SaveMetadata, Section, SlotManager, FORMAT_VERSION, MAX_FILE_BYTES,
    SECTION_FLAG_REQUIRED,
};

/// Application sections known to this build, with their payload version
/// (mirror of the `gwe-app` `save_app` known-section table; the inspector
/// keeps its own copy so it does not depend on the application crate).
pub const KNOWN_SECTIONS: &[(&str, u32)] = &[
    ("World/Sim", 1),
    ("Player", 1),
    ("Actor", 1),
    ("Inventory", 1),
    ("Equipment", 1),
    ("Trade", 1),
    ("Dialogs", 1),
    ("Items", 1),
    ("HUD", 1),
    ("Weather/Time", 1),
    (gwe_save::LUA_SECTION_NAME, gwe_save::LUA_SECTION_VERSION),
    ("LuaMeta", 1),
    ("Preview", 1),
];

/// Payload version of the known section `name`, if the name is known.
pub fn known_version(name: &str) -> Option<u32> {
    KNOWN_SECTIONS
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, version)| *version)
}

/// Bytes the container header takes before the payload (magic, version, flags,
/// metadata, section count and the section table). Mirrors the layout in
/// `gwe_save::container`; the section table size does not depend on the order
/// of its entries.
fn payload_start(metadata: &SaveMetadata, sections: &[Section]) -> usize {
    8 + 4 + 4
        + 4 + metadata.slot.len()
        + 4 + metadata.display_name.len()
        + 4 + metadata.level.len()
        + 16
        + 8 + 8 + 8 + 8
        + 4 + metadata.engine_version.len()
        + 4
        + sections
            .iter()
            .map(|section| 4 + section.name.len() + 4 + 4 + 4 + 8)
            .sum::<usize>()
}

/// Raw header fields read from the first 16 bytes of the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderReport {
    /// The first 8 bytes are `GWESAVE\0`.
    pub magic_ok: bool,
    /// `u32` at offset 8 (only meaningful when `magic_ok`).
    pub version: u32,
    /// `u32` at offset 12.
    pub flags: u32,
}

/// CRC32 trailer check computed independently of the strict parser, so a
/// structurally broken file still reports its checksum state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrcReport {
    /// Checksum stored in the last 4 bytes of the file.
    pub stored: u32,
    /// CRC32 (IEEE) over every preceding byte.
    pub computed: u32,
    /// `stored == computed`.
    pub matches: bool,
}

/// One section-table entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionReport {
    /// Section name.
    pub name: String,
    /// Section payload format version stored in the table.
    pub version: u32,
    /// Raw flags word stored in the table.
    pub flags: u32,
    /// [`SECTION_FLAG_REQUIRED`] is set.
    pub required: bool,
    /// Payload byte length.
    pub length: usize,
    /// Offset inside the payload (canonical layout: running sum in section
    /// name order, which is what `SaveFile::encode` writes).
    pub offset: u64,
    /// The section name is in [`KNOWN_SECTIONS`].
    pub known: bool,
    /// Version this build knows for the section, when `known`.
    pub known_version: Option<u32>,
    /// `version == known_version`, when `known`.
    pub version_matches: Option<bool>,
    /// The payload bytes at `offset` really are this section's bytes.
    pub layout_ok: bool,
}

/// Inspection result for one `.gwesave` file.
#[derive(Clone, Debug)]
pub struct SaveReport {
    /// Path as given on the command line.
    pub path: String,
    /// File size in bytes.
    pub size: u64,
    /// The strict parser accepted the file.
    pub valid: bool,
    /// Parse error message, when `!valid`.
    pub error: Option<String>,
    /// First 16 bytes of the header, when the file is at least 16 bytes.
    pub header: Option<HeaderReport>,
    /// CRC32 trailer check, when the file is at least 4 bytes.
    pub crc: Option<CrcReport>,
    /// Container metadata, when `valid`.
    pub metadata: Option<SaveMetadata>,
    /// Section table (sorted by name), when `valid`.
    pub sections: Vec<SectionReport>,
    /// Payload byte length, when `valid`.
    pub payload_bytes: Option<usize>,
    /// Non-fatal findings (unknown section, version mismatch, layout).
    pub warnings: Vec<String>,
}

/// One slot entry of a saves directory listing.
#[derive(Clone, Debug)]
pub struct SlotEntry {
    /// Slot name (file stem).
    pub slot: String,
    /// Full path of the slot file.
    pub path: String,
    /// File size in bytes.
    pub size: u64,
    /// The file parsed cleanly.
    pub valid: bool,
    /// Parse error message, when `!valid`.
    pub error: Option<String>,
    /// Parsed metadata, when `valid`.
    pub metadata: Option<SaveMetadata>,
}

/// Listing of a saves directory.
#[derive(Clone, Debug)]
pub struct SlotListReport {
    /// Directory as given on the command line.
    pub dir: String,
    /// Slots sorted by name.
    pub entries: Vec<SlotEntry>,
    /// Number of valid slots.
    pub valid_count: usize,
    /// Number of invalid slots.
    pub invalid_count: usize,
}

/// Formats Unix milliseconds as `YYYY-MM-DDTHH:MM:SS.mmmZ` (UTC, no deps).
pub fn format_utc_ms(ms: u64) -> String {
    let total_secs = ms / 1000;
    let millis = ms % 1000;
    let days = (total_secs / 86_400) as i64;
    let of_day = total_secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        of_day / 3600,
        (of_day % 3600) / 60,
        of_day % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian `(year, month, day)`
/// (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn header_of(bytes: &[u8]) -> Option<HeaderReport> {
    if bytes.len() < 16 {
        return None;
    }
    let version = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let flags = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
    Some(HeaderReport {
        magic_ok: bytes[..8] == gwe_save::MAGIC,
        version,
        flags,
    })
}

fn crc_of(bytes: &[u8]) -> Option<CrcReport> {
    if bytes.len() < 4 {
        return None;
    }
    let end = bytes.len() - 4;
    let stored = u32::from_le_bytes([
        bytes[end],
        bytes[end + 1],
        bytes[end + 2],
        bytes[end + 3],
    ]);
    let computed = crc32(&bytes[..end]);
    Some(CrcReport {
        stored,
        computed,
        matches: stored == computed,
    })
}

fn section_reports(file: &SaveFile, bytes: &[u8], warnings: &mut Vec<String>) -> Vec<SectionReport> {
    let sections = file.sections();
    let payload_start = payload_start(&file.metadata, sections);
    let payload_end = bytes.len().saturating_sub(4);
    let mut offset: u64 = 0;
    let mut reports = Vec::with_capacity(sections.len());
    for section in sections {
        let length = section.bytes.len();
        let layout_ok = usize::try_from(offset)
            .ok()
            .and_then(|start| start.checked_add(length).map(|end| (start, end)))
            .and_then(|(start, end)| {
                let from = payload_start.checked_add(start)?;
                let to = payload_start.checked_add(end)?;
                (to <= payload_end).then(|| &bytes[from..to] == section.bytes.as_slice())
            })
            .unwrap_or(false);
        let known = known_version(&section.name);
        let version_matches = known.map(|version| version == section.version);
        if known.is_none() {
            warnings.push(format!(
                "unknown section `{}` (not a known application section)",
                section.name
            ));
        } else if version_matches == Some(false) {
            warnings.push(format!(
                "section `{}` has version {} (this build knows {})",
                section.name,
                section.version,
                known.unwrap_or_default()
            ));
        }
        reports.push(SectionReport {
            name: section.name.clone(),
            version: section.version,
            flags: section.flags,
            required: section.flags & SECTION_FLAG_REQUIRED != 0,
            length,
            offset,
            known: known.is_some(),
            known_version: known,
            version_matches,
            layout_ok,
        });
        offset += length as u64;
    }
    if reports.iter().any(|report| !report.layout_ok) {
        warnings.push(
            "non-canonical section layout: payload bytes do not match the sorted section offsets"
                .to_owned(),
        );
    }
    reports
}

/// Inspects one `.gwesave` file. `Err` is an I/O-level failure (missing file,
/// directory given, unreadable path); a parse/CRC failure is `Ok` with
/// `valid == false`.
pub fn inspect_file(path: &Path) -> Result<SaveReport, String> {
    let display = path.display().to_string();
    if path.is_dir() {
        return Err(format!(
            "cannot read '{display}': is a directory, expected a .gwesave file"
        ));
    }
    let size = fs::metadata(path)
        .map(|meta| meta.len())
        .map_err(|error| format!("cannot read '{display}': {error}"))?;
    let mut report = SaveReport {
        path: display.clone(),
        size,
        valid: false,
        error: None,
        header: None,
        crc: None,
        metadata: None,
        sections: Vec::new(),
        payload_bytes: None,
        warnings: Vec::new(),
    };
    if size > MAX_FILE_BYTES as u64 {
        // Do not pull an oversized file into memory: the container limit is
        // the same check `SaveFile::parse` performs first.
        report.error = Some(
            SaveError::FileTooLarge {
                len: usize::try_from(size).unwrap_or(usize::MAX),
                max: MAX_FILE_BYTES,
            }
            .to_string(),
        );
        return Ok(report);
    }
    let bytes = fs::read(path).map_err(|error| format!("cannot read '{display}': {error}"))?;
    report.size = bytes.len() as u64;
    report.header = header_of(&bytes);
    report.crc = crc_of(&bytes);
    match SaveFile::parse(&bytes) {
        Ok(file) => {
            report.valid = true;
            report.sections = section_reports(&file, &bytes, &mut report.warnings);
            report.payload_bytes = Some(file.sections().iter().map(|s| s.bytes.len()).sum());
            report.metadata = Some(file.metadata);
        }
        Err(error) => report.error = Some(error.to_string()),
    }
    Ok(report)
}

/// Lists every `*.gwesave` slot of `dir` through `gwe_save::SlotManager`.
/// `Err` when the directory itself cannot be listed.
pub fn list_slots(dir: &Path) -> Result<SlotListReport, String> {
    let display = dir.display().to_string();
    if !dir.is_dir() {
        return Err(format!(
            "cannot list '{display}': not a directory (missing or not readable)"
        ));
    }
    let infos = SlotManager::new(dir)
        .list()
        .map_err(|error| format!("cannot list '{display}': {error}"))?;
    let entries: Vec<SlotEntry> = infos
        .into_iter()
        .map(|info| {
            let valid = info.is_valid();
            SlotEntry {
                slot: info.slot,
                path: info.path.display().to_string(),
                size: info.size,
                valid,
                error: info.error,
                metadata: info.metadata,
            }
        })
        .collect();
    let valid_count = entries.iter().filter(|entry| entry.valid).count();
    let invalid_count = entries.len() - valid_count;
    Ok(SlotListReport {
        dir: display,
        entries,
        valid_count,
        invalid_count,
    })
}

/// Formats a fingerprint as 32 lowercase hex digits.
pub fn hex_fingerprint(fingerprint: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for byte in fingerprint {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Header version this build supports (for the JSON report).
pub fn supported_version() -> u32 {
    FORMAT_VERSION
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formatting_matches_known_instants() {
        assert_eq!(format_utc_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_utc_ms(1_766_000_000_123), "2025-12-17T19:33:20.123Z");
        assert_eq!(format_utc_ms(1_000), "1970-01-01T00:00:01.000Z");
        assert_eq!(format_utc_ms(951_782_400_500), "2000-02-29T00:00:00.500Z");
    }

    #[test]
    fn known_section_lookup() {
        assert_eq!(known_version("Lua"), Some(1));
        assert_eq!(known_version("World/Sim"), Some(1));
        assert_eq!(known_version("Future/Extra"), None);
        assert_eq!(KNOWN_SECTIONS.len(), 13);
    }
}
