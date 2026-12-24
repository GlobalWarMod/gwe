//! Raw section access over the merged config map.
//!
//! Sections are stored as the parser produced them per file and then merged by
//! name (later files override / extend earlier ones, like the engine loading
//! several `.ltx` files into one `CInifile`).  Inheritance (`[section]:base1,
//! base2`) is resolved lazily on lookup, so it works across files:
//!
//! * `base` sections named in `[...]` are always lower-cased by the parser;
//! * own keys win over inherited ones; later bases in the list win over
//!   earlier bases (the same order the parser copies items in);
//! * cycles are cut off at depth 32.

use std::collections::BTreeMap;

use gwe_assets::LtxSection;

/// Merged section table keyed by lower-case section name.
pub type SectionMap = BTreeMap<String, LtxSection>;

/// Maximum inheritance depth followed by [`lookup`] / [`resolve_items`].
pub const MAX_INHERITANCE_DEPTH: usize = 32;

/// Raw section lookup by name (case-insensitive).
pub(crate) fn section<'a>(sections: &'a SectionMap, name: &str) -> Option<&'a LtxSection> {
    let key = name.trim().to_ascii_lowercase();
    sections.get(&key)
}

/// Resolved key lookup: own key first, then `base` sections in reverse order
/// (the last base overrides the earlier ones, matching the parser).
pub(crate) fn lookup<'a>(sections: &'a SectionMap, name: &str, key: &str) -> Option<&'a str> {
    let key_name = name.trim().to_ascii_lowercase();
    let mut stack = Vec::new();
    lookup_depth(sections, &key_name, key, &mut stack, 0)
}

fn lookup_depth<'a>(
    sections: &'a SectionMap,
    name: &str,
    key: &str,
    stack: &mut Vec<String>,
    depth: usize,
) -> Option<&'a str> {
    if depth > MAX_INHERITANCE_DEPTH || stack.iter().any(|visited| visited == name) {
        return None;
    }
    let sec = sections.get(name)?;
    if let Some(v) = sec.get(key) {
        return Some(v);
    }
    stack.push(name.to_owned());
    let mut found = None;
    for base in sec.base.iter().rev() {
        if base == name {
            continue;
        }
        if let Some(v) = lookup_depth(sections, base, key, stack, depth + 1) {
            found = Some(v);
            break;
        }
    }
    stack.pop();
    found
}

/// Fully resolved `key = value` pairs of a section (inheritance applied, own
/// keys override bases). Keys are lower-cased and the result is sorted by key.
pub(crate) fn resolve_items(sections: &SectionMap, name: &str) -> Vec<(String, String)> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    let mut stack: Vec<String> = Vec::new();
    let key = name.trim().to_ascii_lowercase();
    resolve_into(sections, &key, &mut out, &mut stack, 0);
    out.into_iter().collect()
}

fn resolve_into(
    sections: &SectionMap,
    name: &str,
    out: &mut BTreeMap<String, String>,
    stack: &mut Vec<String>,
    depth: usize,
) {
    if depth > MAX_INHERITANCE_DEPTH || stack.iter().any(|s| s == name) {
        return;
    }
    let Some(sec) = sections.get(name) else {
        return;
    };
    stack.push(name.to_owned());
    for base in &sec.base {
        if base != name {
            resolve_into(sections, base, out, stack, depth + 1);
        }
    }
    for (k, v) in &sec.items {
        out.insert(k.to_ascii_lowercase(), v.clone());
    }
    stack.pop();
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
