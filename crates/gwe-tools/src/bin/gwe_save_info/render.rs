//! Text rendering for `gwe-save-info`: one `key: value` line per field so the
//! output is stable and easy to grep.

use std::fmt::Write as _;

use gwe_save::SaveMetadata;

use crate::json::quote;
use crate::report::{format_utc_ms, hex_fingerprint, SaveReport, SlotListReport};

fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn opt_yes_no(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "yes",
        Some(false) => "no",
        None => "n/a",
    }
}

fn metadata_lines(out: &mut String, metadata: &SaveMetadata) {
    let _ = writeln!(out, "metadata:");
    let _ = writeln!(out, "  slot: {}", metadata.slot);
    let _ = writeln!(out, "  display_name: {}", metadata.display_name);
    let _ = writeln!(out, "  level: {}", metadata.level);
    let _ = writeln!(out, "  engine_version: {}", metadata.engine_version);
    let _ = writeln!(
        out,
        "  fingerprint: {}",
        hex_fingerprint(&metadata.fingerprint)
    );
    let _ = writeln!(out, "  tick: {}", metadata.tick);
    let _ = writeln!(out, "  game_time_ms: {}", metadata.game_time_ms);
    let _ = writeln!(out, "  hours: {}", format_hours(metadata.hours));
    let _ = writeln!(
        out,
        "  saved_at_ms: {} ({})",
        metadata.saved_at_ms,
        format_utc_ms(metadata.saved_at_ms)
    );
    // `GWESAVE\0` v1 stores a single wall-clock stamp (`saved_at_ms`).
    let _ = writeln!(
        out,
        "  created_at_ms: absent (v1 stores only saved_at_ms)"
    );
}

/// `hours` is a plain `f64`; non-finite values are printed as `null`-like text
/// so the output stays readable for hand-crafted files.
pub fn format_hours(hours: f64) -> String {
    if hours.is_finite() {
        format!("{hours}")
    } else {
        format!("non-finite({hours})")
    }
}

/// Renders the full text report of one slot file.
pub fn save_report_text(report: &SaveReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "save: {}", report.path);
    let _ = writeln!(out, "size: {} bytes", report.size);
    let _ = writeln!(out, "valid: {}", yes_no(report.valid));
    if let Some(error) = &report.error {
        let _ = writeln!(out, "error: {error}");
    }
    match &report.header {
        Some(header) => {
            let _ = writeln!(
                out,
                "header: magic={} version={} flags={}",
                if header.magic_ok { "ok" } else { "bad" },
                header.version,
                header.flags
            );
        }
        None => {
            let _ = writeln!(out, "header: absent (file is shorter than 16 bytes)");
        }
    }
    match &report.crc {
        Some(crc) => {
            let _ = writeln!(
                out,
                "crc: stored={:#010x} computed={:#010x} match={}",
                crc.stored,
                crc.computed,
                yes_no(crc.matches)
            );
        }
        None => {
            let _ = writeln!(out, "crc: absent (file is shorter than 4 bytes)");
        }
    }
    if let Some(metadata) = &report.metadata {
        metadata_lines(&mut out, metadata);
    }
    if report.valid {
        let _ = writeln!(out, "sections: {}", report.sections.len());
        for section in &report.sections {
            let _ = writeln!(
                out,
                "  section: name={} version={} flags={:#x} required={} length={} offset={} known={} known_version={} version_matches={} layout={}",
                quote(&section.name),
                section.version,
                section.flags,
                yes_no(section.required),
                section.length,
                section.offset,
                yes_no(section.known),
                section
                    .known_version
                    .map(|version| version.to_string())
                    .unwrap_or_else(|| "n/a".to_owned()),
                opt_yes_no(section.version_matches),
                if section.layout_ok { "canonical" } else { "non-canonical" }
            );
        }
        if let Some(payload_bytes) = report.payload_bytes {
            let _ = writeln!(out, "payload: {payload_bytes} bytes");
        }
    }
    for warning in &report.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    match (&report.error, report.valid) {
        (_, true) => {
            let _ = writeln!(
                out,
                "validation: OK ({} section(s), {} payload byte(s))",
                report.sections.len(),
                report.payload_bytes.unwrap_or(0)
            );
        }
        (Some(error), false) => {
            let _ = writeln!(out, "validation: FAILED: {error}");
        }
        (None, false) => {
            let _ = writeln!(out, "validation: FAILED");
        }
    }
    out
}

/// Renders the full text report of a saves directory listing.
pub fn slot_list_text(report: &SlotListReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "dir: {}", report.dir);
    let _ = writeln!(
        out,
        "slots: {} (valid {}, invalid {})",
        report.entries.len(),
        report.valid_count,
        report.invalid_count
    );
    for entry in &report.entries {
        let _ = write!(
            out,
            "  slot: name={} valid={} size={}",
            entry.slot,
            yes_no(entry.valid),
            entry.size
        );
        match &entry.metadata {
            Some(metadata) => {
                let _ = writeln!(
                    out,
                    " level={} tick={} hours={} saved_at_ms={} saved_at_utc={} display_name={} engine_version={}",
                    metadata.level,
                    metadata.tick,
                    format_hours(metadata.hours),
                    metadata.saved_at_ms,
                    format_utc_ms(metadata.saved_at_ms),
                    quote(&metadata.display_name),
                    quote(&metadata.engine_version)
                );
            }
            None => {
                let _ = writeln!(
                    out,
                    " error={}",
                    quote(entry.error.as_deref().unwrap_or("unknown error"))
                );
            }
        }
    }
    out
}
