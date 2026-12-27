//! Raw section access over the merged config map.
//!
//! Sections are stored as the parser produced them per file (own keys only,
//! `LtxDocument::parse_raw`) and then merged by name (later files override /
//! extend earlier ones, like the engine loading several `.ltx` files into one
//! `CInifile`). Inheritance (`[section]:base1,base2`) is resolved lazily on
//! lookup with the shared policy of `gwe_assets::inheritance_chain` (review
//! 95 C2):
//!
//! * `base` sections named in `[...]` are always lower-cased by the parser;
//! * own keys win over inherited ones; later bases in the list win over
//!   earlier bases (the same order the parser copies items in);
//! * bases declared later in the config tree are visible (resolution runs
//!   over the whole merged graph, not the file declaration order);
//! * depth is limited to [`MAX_INHERITANCE_DEPTH`] and cycles are cut along
//!   the current path; each section is visited once per lookup, so diamonds
//!   and repeated missing keys do not blow up exponentially.

use std::collections::BTreeMap;

use gwe_assets::{inheritance_chain, LtxSection};

/// Merged section table keyed by lower-case section name.
pub type SectionMap = BTreeMap<String, LtxSection>;

/// Raw section lookup by name (case-insensitive).
pub(crate) fn section<'a>(sections: &'a SectionMap, name: &str) -> Option<&'a LtxSection> {
    let key = name.trim().to_ascii_lowercase();
    sections.get(&key)
}

/// One resolved key location: `(section name, item index)`.
pub(crate) type LookupSlot = (String, usize);

/// Resolved key lookup: own key first, then `base` sections in reverse order
/// (the last base overrides the earlier ones), following the shared
/// [`inheritance_chain`] policy.
pub(crate) fn lookup<'a>(sections: &'a SectionMap, name: &str, key: &str) -> Option<&'a str> {
    let key_name = name.trim().to_ascii_lowercase();
    let chain = inheritance_chain(&key_name, |name| sections.get(name));
    for candidate in chain {
        if let Some(value) = sections.get(&candidate).and_then(|sec| sec.get(key)) {
            return Some(value);
        }
    }
    None
}

/// Same resolution as [`lookup`], returning the winning section name and the
/// item index so [`crate::ConfigDb`] can cache both found and missing keys
/// without borrowing from a temporary (review 95 C2).
pub(crate) fn lookup_slot(sections: &SectionMap, name: &str, key: &str) -> Option<LookupSlot> {
    let key_name = name.trim().to_ascii_lowercase();
    let chain = inheritance_chain(&key_name, |name| sections.get(name));
    for candidate in chain {
        let Some(sec) = sections.get(&candidate) else {
            continue;
        };
        if let Some(index) = sec.items.iter().position(|(k, _)| k == key) {
            return Some((candidate, index));
        }
        if let Some(index) = sec
            .items
            .iter()
            .position(|(k, _)| k.eq_ignore_ascii_case(key))
        {
            return Some((candidate, index));
        }
    }
    None
}

/// Fully resolved `key = value` pairs of a section (inheritance applied, own
/// keys override bases). Keys are lower-cased and the result is sorted by key.
pub(crate) fn resolve_items(sections: &SectionMap, name: &str) -> Vec<(String, String)> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let key_name = name.trim().to_ascii_lowercase();
    let chain = inheritance_chain(&key_name, |name| sections.get(name));
    // Lowest priority first: later entries (own section, last base) override.
    for candidate in chain.iter().rev() {
        let Some(sec) = sections.get(candidate) else {
            continue;
        };
        for (k, v) in &sec.items {
            out.insert(k.to_ascii_lowercase(), v.clone());
        }
    }
    out.into_iter().collect()
}

/// Trims whitespace and one surrounding pair of double quotes.
pub(crate) fn clean_value(raw: &str) -> &str {
    let s = raw.trim();
    let s = s.strip_prefix('"').unwrap_or(s);
    let s = s.strip_suffix('"').unwrap_or(s);
    s.trim()
}

/// First comma-separated token, further cut at whitespace.
pub(crate) fn first_token(raw: &str) -> &str {
    clean_value(raw)
        .split(',')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches('"')
}

/// Parses a leading `f32` token (`+10`, `-3.5`, `0.05`, ...).
pub(crate) fn parse_f32(raw: &str) -> Option<f32> {
    first_token(raw)
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
}

/// Parses a leading integer token (integers or rounded floats).
pub(crate) fn parse_i32(raw: &str) -> Option<i32> {
    let token = first_token(raw);
    if let Ok(v) = token.parse::<i32>() {
        return Some(v);
    }
    token
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| v.round() as i32)
}

/// Parses a non-negative leading integer token.
pub(crate) fn parse_u32(raw: &str) -> Option<u32> {
    parse_i32(raw).and_then(|v| u32::try_from(v).ok())
}

/// Parses X-Ray booleans (`on`/`off`, `true`/`false`, `1`/`0`).
pub(crate) fn parse_bool(raw: &str) -> Option<bool> {
    match clean_value(raw).to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "yes" => Some(true),
        "off" | "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

/// Splits a comma-separated list, trims values, strips quotes, lower-cases
/// section names and drops empty entries.
pub(crate) fn parse_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|part| clean_value(part).to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

/// Resolved string value (`clean_value` applied), empty values become `None`.
pub(crate) fn lookup_owned(sections: &SectionMap, name: &str, key: &str) -> Option<String> {
    let v = clean_value(lookup(sections, name, key)?);
    if v.is_empty() {
        None
    } else {
        Some(v.to_owned())
    }
}

/// Generic spawnable-section view: every section of the database that has a
/// resolved `class` and/or `visual`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpawnSectionDef {
    /// Section name (lower-case).
    pub section: String,
    /// Resolved `class` token (`SM_BOARW`, `WP_AK74`, `EQU_STLK`, ...).
    pub class: Option<String>,
    /// Resolved `visual` path as written in the config.
    pub visual: Option<String>,
    /// Resolved `script_binding` (or `script`) hook.
    pub script: Option<String>,
}

/// Builds [`SpawnSectionDef`] for every section carrying a resolved `class` or
/// `visual`, sorted by section name.
pub(crate) fn build_spawn_sections(sections: &SectionMap) -> Vec<SpawnSectionDef> {
    let mut out = Vec::new();
    for name in sections.keys() {
        let class = lookup_owned(sections, name, "class");
        let visual = lookup_owned(sections, name, "visual");
        if class.is_none() && visual.is_none() {
            continue;
        }
        let script = lookup_owned(sections, name, "script_binding")
            .or_else(|| lookup_owned(sections, name, "script"));
        out.push(SpawnSectionDef {
            section: name.clone(),
            class,
            visual,
            script,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section(name: &str, bases: &[&str], items: &[(&str, &str)]) -> LtxSection {
        LtxSection {
            name: name.to_owned(),
            base: bases.iter().map(|b| (*b).to_owned()).collect(),
            items: items
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn lookup_terminates_on_diamond_of_base_cycles() {
        // `[a]:b,c  [b]:c,a  [c]:a,b` with two bases each: without a visited
        // stack the lookup is exponential in the cycle length.
        let mut sections = SectionMap::new();
        sections.insert("a".to_owned(), section("a", &["b", "c"], &[]));
        sections.insert("b".to_owned(), section("b", &["c", "a"], &[]));
        sections.insert("c".to_owned(), section("c", &["a", "b"], &[("key", "value")]));
        let started = std::time::Instant::now();
        assert_eq!(lookup(&sections, "a", "key"), Some("value"));
        assert_eq!(lookup(&sections, "b", "key"), Some("value"));
        assert_eq!(lookup(&sections, "a", "missing"), None);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "cyclic base lookup must not blow up: {:?}",
            started.elapsed()
        );
        // Own key still wins over a cycle.
        sections.insert("a".to_owned(), section("a", &["b", "c"], &[("key", "own")]));
        assert_eq!(lookup(&sections, "a", "key"), Some("own"));
    }
}
