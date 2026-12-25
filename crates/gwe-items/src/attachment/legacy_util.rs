//! Pure helpers of the legacy LTX parser (value parsing, conflict key
//! splitting, group lists). Shared by `legacy` and `legacy_weapon`.

use super::legacy::{Section, MAX_CODE};
use crate::attachment::types::*;

/// Trim, strip one pair of quotes, trim again.
pub(super) fn strip(raw: &str) -> String {
    raw.trim().trim_matches('"').trim().to_owned()
}

/// Config boolean (`true`, `1`, `yes`, `on`).
pub(super) fn truthy(raw: Option<&str>) -> bool {
    match raw {
        Some(v) => matches!(strip(v).to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on"),
        None => false,
    }
}

/// Optional path / section value (`none` and empty are `None`).
pub(super) fn opt_path(raw: Option<&str>) -> Option<AssetPath> {
    raw.map(strip)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"))
}

/// Optional lower-case token (`none` and empty are `None`).
pub(super) fn opt_sym(raw: Option<&str>) -> Option<Sym> {
    raw.map(|v| strip(v).to_ascii_lowercase())
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"))
}

/// First comma / whitespace separated token of a value.
pub(super) fn first_token(raw: &str) -> &str {
    raw.trim()
        .trim_matches('"')
        .split(',')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
}

/// `f32` value of a key (first token), finite only.
pub(super) fn f32_of(sec: &Section, key: &str) -> Option<f32> {
    first_token(sec.get(key)?).parse::<f32>().ok().filter(|v| v.is_finite())
}

/// `i64` value of a key (first token, floats are rounded).
pub(super) fn i64_of(sec: &Section, key: &str) -> Option<i64> {
    let token = first_token(sec.get(key)?);
    if let Ok(v) = token.parse::<i64>() {
        return Some(v);
    }
    token.parse::<f32>().ok().filter(|v| v.is_finite()).map(|v| v.round() as i64)
}

/// `u32` value of a key.
pub(super) fn u32_of(sec: &Section, key: &str) -> Option<u32> {
    i64_of(sec, key).and_then(|v| u32::try_from(v).ok())
}

/// Legacy numeric code (`slot_type`) as the engine reads it: `u16` with the
/// truncation (`99999` → `34463`). Returns `(code, truncated)`.
pub(super) fn parse_code(raw: &str) -> Option<(u16, bool)> {
    let token = raw.trim().trim_matches('"');
    let value: f64 = token.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let rounded = value.round();
    let truncated = rounded > MAX_CODE;
    let code = if truncated { (rounded as u64) as u16 } else { rounded as u16 };
    Some((code, truncated))
}

/// Legacy numeric code of a key.
pub(super) fn code_of(sec: &Section, key: &str) -> Option<(u16, bool)> {
    parse_code(sec.get(key)?)
}

/// Exactly `expected` finite floats separated by commas.
pub(super) fn parse_floats(raw: &str, expected: usize) -> Option<Vec<f32>> {
    let mut out: Vec<f32> = Vec::with_capacity(expected);
    for part in raw.split(',') {
        let value = part.trim().parse::<f32>().ok()?;
        if !value.is_finite() {
            return None;
        }
        out.push(value);
    }
    if out.len() != expected {
        return None;
    }
    Some(out)
}

/// Comma separated lower-case tokens (empty items dropped).
pub(super) fn parse_groups(raw: &str) -> Vec<GroupId> {
    raw.split(',')
        .map(|part| part.trim().trim_matches('"').to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

/// Comma separated section list (`none` dropped).
pub(super) fn parse_section_list(raw: &str) -> Vec<String> {
    parse_groups(raw).into_iter().filter(|part| part != "none").collect()
}

/// Push a group id when not present yet (keeps first-seen order).
pub(super) fn push_group(groups: &mut Vec<String>, group: &str) {
    if !groups.iter().any(|g| g == group) {
        groups.push(group.to_owned());
    }
}

/// Field of a conflict override key.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ConflictField {
    /// `*_occupy_groups`.
    Occupy,
    /// `*_conflict_groups`.
    Conflict,
    /// `*_conflict_mode`.
    Mode,
}

/// Split `<base>_occupy_groups` / `<base>_conflict_groups` /
/// `<base>_conflict_mode` into the base and the field.
pub(super) fn split_conflict_key(key: &str) -> Option<(&str, ConflictField)> {
    for (suffix, field) in [
        ("_occupy_groups", ConflictField::Occupy),
        ("_conflict_groups", ConflictField::Conflict),
        ("_conflict_mode", ConflictField::Mode),
    ] {
        if let Some(base) = key.strip_suffix(suffix) {
            if !base.is_empty() {
                return Some((base, field));
            }
        }
    }
    None
}

/// Apply one `<slot>_*` override field (an empty value is an override too).
pub(super) fn set_slot_conflict(conflict: &mut SlotConflict, field: ConflictField, raw: &str) {
    match field {
        ConflictField::Occupy => conflict.occupy_groups = Some(parse_groups(raw)),
        ConflictField::Conflict => conflict.conflict_groups = Some(parse_groups(raw)),
        ConflictField::Mode => conflict.conflict_mode = Some(ConflictMode::parse(raw)),
    }
}

/// Apply one `<addon>_*` override field to the override list.
pub(super) fn set_addon_override(
    list: &mut Vec<AddonConflictOverride>,
    section: &str,
    field: ConflictField,
    raw: &str,
) {
    let position = match list.iter().position(|o| o.section == section) {
        Some(pos) => pos,
        None => {
            list.push(AddonConflictOverride {
                section: section.to_owned(),
                occupy_groups: None,
                conflict_groups: None,
                conflict_mode: None,
            });
            list.len() - 1
        }
    };
    let entry = &mut list[position];
    match field {
        ConflictField::Occupy => entry.occupy_groups = Some(parse_groups(raw)),
        ConflictField::Conflict => entry.conflict_groups = Some(parse_groups(raw)),
        ConflictField::Mode => entry.conflict_mode = Some(ConflictMode::parse(raw)),
    }
}

/// Group ids referenced by a slot conflict override.
pub(super) fn slot_groups(conflict: &SlotConflict) -> Vec<&String> {
    let mut out: Vec<&String> = Vec::new();
    if let Some(list) = &conflict.occupy_groups {
        out.extend(list.iter());
    }
    if let Some(list) = &conflict.conflict_groups {
        out.extend(list.iter());
    }
    out
}
