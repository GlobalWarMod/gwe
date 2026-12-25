//! Deterministic JSON rendering for `gwe-save-info` (same escaping rules and
//! hand-written writer style as `gwe_addon/json.rs`).

use gwe_save::SaveMetadata;

use crate::report::{
    format_utc_ms, hex_fingerprint, supported_version, SaveReport, SectionReport, SlotEntry,
    SlotListReport,
};

pub fn b(value: bool) -> &'static str {
    if value {
        "true"
    } else {
        "false"
    }
}

/// JSON string literal with the same escaping rules as `gwe_addon::json::jstr`.
pub fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn opt_quote(value: Option<&str>) -> String {
    match value {
        Some(value) => quote(value),
        None => "null".to_owned(),
    }
}

fn opt_num(value: Option<u64>) -> String {
    match value {
        Some(value) => value.to_string(),
        None => "null".to_owned(),
    }
}

fn opt_bool(value: Option<bool>) -> String {
    match value {
        Some(value) => b(value).to_owned(),
        None => "null".to_owned(),
    }
}

/// `hours` as a JSON number; non-finite values become `null` (JSON has no
/// `NaN`/`Infinity`).
fn hours_json(hours: f64) -> String {
    if hours.is_finite() {
        format!("{hours}")
    } else {
        "null".to_owned()
    }
}

fn metadata_json(metadata: &SaveMetadata) -> String {
    format!(
        "{{\"slot\":{},\"display_name\":{},\"level\":{},\"engine_version\":{},\"fingerprint\":{},\"tick\":{},\"game_time_ms\":{},\"hours\":{},\"saved_at_ms\":{},\"saved_at_utc\":{},\"created_at_ms\":null}}",
        quote(&metadata.slot),
        quote(&metadata.display_name),
        quote(&metadata.level),
        quote(&metadata.engine_version),
        quote(&hex_fingerprint(&metadata.fingerprint)),
        metadata.tick,
        metadata.game_time_ms,
        hours_json(metadata.hours),
        metadata.saved_at_ms,
        quote(&format_utc_ms(metadata.saved_at_ms))
    )
}

fn section_json(section: &SectionReport) -> String {
    format!(
        "{{\"name\":{},\"version\":{},\"flags\":{},\"required\":{},\"length\":{},\"offset\":{},\"known\":{},\"known_version\":{},\"version_matches\":{},\"layout\":{}}}",
        quote(&section.name),
        section.version,
        section.flags,
        b(section.required),
        section.length,
        section.offset,
        b(section.known),
        opt_num(section.known_version.map(|version| version as u64)),
        opt_bool(section.version_matches),
        quote(if section.layout_ok {
            "canonical"
        } else {
            "non-canonical"
        })
    )
}

fn strings_json(values: &[String]) -> String {
    let mut json = String::from("[");
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        json.push_str(&quote(value));
    }
    json.push(']');
    json
}

/// JSON report of one inspected file (deterministic field order).
pub fn save_report_json(report: &SaveReport) -> String {
    let mut json = String::from("{");
    json.push_str(&format!("\"ok\":{},", b(report.valid)));
    json.push_str(&format!("\"path\":{},", quote(&report.path)));
    json.push_str(&format!("\"size\":{},", report.size));
    json.push_str(&format!("\"valid\":{},", b(report.valid)));
    json.push_str(&format!("\"error\":{},", opt_quote(report.error.as_deref())));
    match &report.header {
        Some(header) => json.push_str(&format!(
            "\"header\":{{\"magic_ok\":{},\"version\":{},\"flags\":{},\"supported_version\":{}}},",
            b(header.magic_ok),
            header.version,
            header.flags,
            supported_version()
        )),
        None => json.push_str("\"header\":null,"),
    }
    match &report.crc {
        Some(crc) => json.push_str(&format!(
            "\"crc\":{{\"stored\":{},\"stored_hex\":{},\"computed\":{},\"computed_hex\":{},\"match\":{}}},",
            crc.stored,
            quote(&format!("{:#010x}", crc.stored)),
            crc.computed,
            quote(&format!("{:#010x}", crc.computed)),
            b(crc.matches)
        )),
        None => json.push_str("\"crc\":null,"),
    }
    match &report.metadata {
        Some(metadata) => json.push_str(&format!("\"metadata\":{},", metadata_json(metadata))),
        None => json.push_str("\"metadata\":null,"),
    }
    json.push_str(&format!("\"payload_bytes\":{},", opt_num(report.payload_bytes.map(|n| n as u64))));
    json.push_str(&format!("\"section_count\":{},", report.sections.len()));
    json.push_str("\"sections\":[");
    for (index, section) in report.sections.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        json.push_str(&section_json(section));
    }
    json.push_str("],");
    json.push_str(&format!("\"warnings\":{},", strings_json(&report.warnings)));
    // Validation block: container errors plus the non-fatal warnings.
    json.push_str(&format!(
        "\"validation\":{{\"ok\":{},\"errors\":{},\"warnings\":{}}}",
        b(report.valid),
        strings_json(&report.error.clone().map(|e| vec![e]).unwrap_or_default()),
        strings_json(&report.warnings)
    ));
    json.push('}');
    json
}

fn slot_entry_json(entry: &SlotEntry) -> String {
    format!(
        "{{\"slot\":{},\"path\":{},\"size\":{},\"valid\":{},\"error\":{},\"metadata\":{}}}",
        quote(&entry.slot),
        quote(&entry.path),
        entry.size,
        b(entry.valid),
        opt_quote(entry.error.as_deref()),
        match &entry.metadata {
            Some(metadata) => metadata_json(metadata),
            None => "null".to_owned(),
        }
    )
}

/// JSON report of a saves directory listing (deterministic field order).
pub fn slot_list_json(report: &SlotListReport) -> String {
    let mut json = String::from("{");
    json.push_str(&format!("\"ok\":{},", b(report.invalid_count == 0)));
    json.push_str(&format!("\"dir\":{},", quote(&report.dir)));
    json.push_str(&format!("\"count\":{},", report.entries.len()));
    json.push_str(&format!("\"valid\":{},", report.valid_count));
    json.push_str(&format!("\"invalid\":{},", report.invalid_count));
    json.push_str("\"slots\":[");
    for (index, entry) in report.entries.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        json.push_str(&slot_entry_json(entry));
    }
    json.push_str("]}");
    json
}
