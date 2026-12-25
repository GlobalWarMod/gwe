//! Merged LTX section store and value helpers of the HUD parser.
//!
//! Merges the sections of all loaded documents by name (later files override
//! earlier keys) and resolves `[section]:base` inheritance at lookup time, so
//! `hud_base` / `actor_hud` defaults defined in another file are visible.

use std::collections::HashMap;

use crate::attachment::legacy::LtxFile;
use crate::attachment::types::{AssetPath, BoneName, SectionId};

use super::laser::LASER_KEYS;
use super::parser::warn;

/// One merged LTX section.
pub(super) struct Section {
    /// Base sections declared after `]`.
    pub(super) bases: Vec<String>,
    /// Key/value pairs in merged declaration order.
    pub(super) items: Vec<(String, String)>,
}

impl Section {
    /// Value of a key (exact match first, then ASCII case-insensitive).
    pub(super) fn get(&self, key: &str) -> Option<&str> {
        if let Some((_, v)) = self.items.iter().find(|(k, _)| k == key) {
            return Some(v.as_str());
        }
        self.items
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

/// Sections of all parsed documents merged by name.
pub(super) struct SectionStore {
    list: Vec<Section>,
    index: HashMap<String, usize>,
}

impl SectionStore {
    /// Merge the sections of `files`; missing includes become warnings.
    pub(super) fn from_files(files: &[LtxFile], warnings: &mut Vec<String>, max: usize) -> Self {
        let mut store = Self {
            list: Vec::new(),
            index: HashMap::new(),
        };
        for file in files {
            for sec in file.doc.sections() {
                match store.index.get(&sec.name).copied() {
                    Some(i) => {
                        let target = &mut store.list[i];
                        for (k, v) in &sec.items {
                            match target.items.iter_mut().find(|(ek, _)| ek == k) {
                                Some(slot) => slot.1 = v.clone(),
                                None => target.items.push((k.clone(), v.clone())),
                            }
                        }
                        for base in &sec.base {
                            if !target.bases.contains(base) {
                                target.bases.push(base.clone());
                            }
                        }
                    }
                    None => {
                        store.index.insert(sec.name.clone(), store.list.len());
                        store.list.push(Section {
                            bases: sec.base.clone(),
                            items: sec.items.clone(),
                        });
                    }
                }
            }
            for missing in file.doc.missing_includes() {
                warn(
                    warnings,
                    format!("{}: missing include {missing}", file.path),
                    max,
                );
            }
        }
        store
    }

    /// Number of merged sections.
    pub(super) fn len(&self) -> usize {
        self.list.len()
    }

    /// Sections in deterministic name order.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&String, &Section)> + '_ {
        let mut names: Vec<&String> = self.index.keys().collect();
        names.sort();
        names.into_iter().map(|k| (k, &self.list[self.index[k]]))
    }

    /// Section by name (ASCII case-insensitive).
    pub(super) fn section(&self, name: &str) -> Option<&Section> {
        self.index
            .get(&name.to_ascii_lowercase())
            .map(|i| &self.list[*i])
    }

    /// True when the section exists.
    pub(super) fn contains(&self, name: &str) -> bool {
        self.section(name).is_some()
    }

    /// Own value of a key (no inheritance).
    pub(super) fn own(&self, name: &str, key: &str) -> Option<&str> {
        self.section(name)?.get(key)
    }

    /// Base sections of a section.
    pub(super) fn bases(&self, name: &str) -> &[String] {
        self.section(name).map(|s| s.bases.as_slice()).unwrap_or(&[])
    }

    /// Value of a key, resolved through `[section]:base` inheritance.
    pub(super) fn get(&self, name: &str, key: &str) -> Option<&str> {
        let mut visited: Vec<String> = Vec::new();
        self.get_rec(name, key, 0, &mut visited)
    }

    fn get_rec<'a>(
        &'a self,
        name: &str,
        key: &str,
        depth: u32,
        visited: &mut Vec<String>,
    ) -> Option<&'a str> {
        if depth > 16 {
            return None;
        }
        let lower = name.to_ascii_lowercase();
        if visited.iter().any(|v| v == &lower) {
            return None;
        }
        visited.push(lower);
        let section = self.section(name)?;
        if let Some(v) = section.get(key) {
            return Some(v);
        }
        for base in &section.bases {
            if let Some(v) = self.get_rec(base, key, depth + 1, visited) {
                return Some(v);
            }
        }
        None
    }

    /// True when `name` is `target` or inherits it (transitively).
    pub(super) fn inherits(&self, name: &str, target: &str) -> bool {
        let mut visited: Vec<String> = Vec::new();
        self.inherits_rec(name, target, 0, &mut visited)
    }

    fn inherits_rec(&self, name: &str, target: &str, depth: u32, visited: &mut Vec<String>) -> bool {
        if name.eq_ignore_ascii_case(target) {
            return true;
        }
        if depth > 16 {
            return false;
        }
        let lower = name.to_ascii_lowercase();
        if visited.iter().any(|v| v == &lower) {
            return false;
        }
        visited.push(lower);
        let Some(section) = self.section(name) else {
            return false;
        };
        section
            .bases
            .iter()
            .any(|b| self.inherits_rec(b, target, depth + 1, visited))
    }

    /// Own items plus inherited base items (base first, own wins per key).
    pub(super) fn merged_items(&self, name: &str) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = Vec::new();
        let mut visited: Vec<String> = Vec::new();
        self.merged_rec(name, 0, &mut visited, &mut out);
        out
    }

    fn merged_rec(
        &self,
        name: &str,
        depth: u32,
        visited: &mut Vec<String>,
        out: &mut Vec<(String, String)>,
    ) {
        if depth > 16 {
            return;
        }
        let lower = name.to_ascii_lowercase();
        if visited.iter().any(|v| v == &lower) {
            return;
        }
        visited.push(lower);
        let Some(section) = self.section(name) else {
            return;
        };
        for base in &section.bases {
            self.merged_rec(base, depth + 1, visited, out);
        }
        for (k, v) in &section.items {
            match out.iter_mut().find(|(ek, _)| ek == k) {
                Some(slot) => slot.1 = v.clone(),
                None => out.push((k.clone(), v.clone())),
            }
        }
    }

    /// True when the section (or a base) declares a known `laser_*` key.
    pub(super) fn has_laser_key(&self, name: &str) -> bool {
        self.merged_items(name)
            .iter()
            .any(|(k, _)| k.starts_with("laser_") && LASER_KEYS.contains(&k.as_str()))
    }
}

/// Trim, strip one pair of quotes, trim again.
pub(super) fn strip(raw: &str) -> String {
    raw.trim().trim_matches('"').trim().to_owned()
}

/// Config boolean (`true`, `1`, `yes`, `on`).
pub(super) fn truthy(raw: Option<&str>) -> bool {
    match raw {
        Some(v) => matches!(
            strip(v).to_ascii_lowercase().as_str(),
            "true" | "1" | "yes" | "on"
        ),
        None => false,
    }
}

/// Optional path / visual (`none` and empty are `None`).
pub(super) fn opt_path(raw: Option<&str>) -> Option<AssetPath> {
    raw.map(strip)
        .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none"))
}

/// Optional lower-case section name (`none` and empty are `None`).
pub(super) fn opt_section(raw: &str) -> Option<SectionId> {
    let value = strip(raw).to_ascii_lowercase();
    if value.is_empty() || value == "none" {
        None
    } else {
        Some(value)
    }
}

/// Optional lower-case bone name (`none` and empty are `None`).
pub(super) fn opt_bone(raw: Option<&str>) -> Option<BoneName> {
    raw.map(|v| strip(v).to_ascii_lowercase())
        .filter(|v| !v.is_empty() && v != "none")
}

/// Finite `f32` of a scalar value (whole token, then first whitespace token).
pub(super) fn parse_f32(raw: &str) -> Option<f32> {
    let value = strip(raw);
    if let Ok(v) = value.parse::<f32>() {
        if v.is_finite() {
            return Some(v);
        }
    }
    let token = value.split_whitespace().next()?;
    token.parse::<f32>().ok().filter(|v| v.is_finite())
}

/// `u32` of a scalar value (floats are rounded).
pub(super) fn parse_u32(raw: &str) -> Option<u32> {
    let value = strip(raw);
    value
        .parse::<u32>()
        .ok()
        .or_else(|| parse_f32(&value).map(|v| v.round().max(0.0) as u32))
}

/// Exactly three finite comma separated floats.
pub(super) fn parse_vec3(raw: &str) -> Option<[f32; 3]> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 {
        return None;
    }
    let mut out = [0.0f32; 3];
    for (i, part) in parts.iter().enumerate() {
        let v = part.trim().parse::<f32>().ok()?;
        if !v.is_finite() {
            return None;
        }
        out[i] = v;
    }
    Some(out)
}

/// RGB color from 3 or 4 comma separated floats (alpha ignored).
pub(super) fn parse_color(raw: &str) -> Option<[f32; 3]> {
    let parts: Vec<&str> = raw.split(',').collect();
    if parts.len() != 3 && parts.len() != 4 {
        return None;
    }
    let mut out = [0.0f32; 3];
    for (i, part) in parts.iter().take(3).enumerate() {
        let v = part.trim().parse::<f32>().ok()?;
        if !v.is_finite() {
            return None;
        }
        out[i] = v;
    }
    Some(out)
}

/// Vector key of a section with a warning on a malformed value.
pub(super) fn parse_vec3_key(
    store: &SectionStore,
    section: &str,
    key: &str,
    warnings: &mut Vec<String>,
    max: usize,
) -> Option<[f32; 3]> {
    let raw = store.get(section, key)?;
    match parse_vec3(raw) {
        Some(v) => Some(v),
        None => {
            warn(
                warnings,
                format!("[{section}]: invalid `{key}` value `{raw}`"),
                max,
            );
            None
        }
    }
}