//! `hud_item_measures` / anchor / laser key parsing of the HUD parser.
//!
//! Split from `parser.rs` to keep files small; shares the merged
//! [`super::sections::SectionStore`] and the value helpers.

use super::laser::{LaserConfig, LASER_KEYS};
use super::parser::{warn, HudParserStats};
use super::sections::*;
use super::types::*;

/// Counter of resolved measure keys of one profile.
#[derive(Clone, Copy, Debug, Default)]
struct Found {
    keys: usize,
    wide: bool,
}

/// Reader of the `hud_item_measures` keys of one section with `_16x9`
/// resolution and warning collection.
struct MeasureReader<'a> {
    store: &'a SectionStore,
    section: &'a str,
    widescreen: bool,
    warnings: &'a mut Vec<String>,
    max: usize,
    wide_keys: usize,
}

impl MeasureReader<'_> {
    /// Resolve a vector key: `_16x9` variant first on widescreen, base first on
    /// 4:3, the other variant as fallback (engine `read_if_exists` logic).
    fn vec3(&mut self, key: &str) -> Option<([f32; 3], bool)> {
        let wide_key = format!("{key}_16x9");
        let (first, second) = if self.widescreen {
            (wide_key.as_str(), key)
        } else {
            (key, wide_key.as_str())
        };
        let resolved = match self.store.get(self.section, first) {
            Some(raw) => Some((first.to_owned(), raw)),
            None => self
                .store
                .get(self.section, second)
                .map(|raw| (second.to_owned(), raw)),
        };
        let (raw_key, raw) = resolved?;
        match parse_vec3(raw) {
            Some(value) => {
                let wide = raw_key.ends_with("_16x9");
                if wide {
                    self.wide_keys += 1;
                }
                Some((value, wide))
            }
            None => {
                warn(
                    self.warnings,
                    format!("[{}]: invalid `{raw_key}` value `{raw}`", self.section),
                    self.max,
                );
                None
            }
        }
    }

    /// Resolve a `<key>_pos` / `<key>_rot` pair.
    fn pair(&mut self, key: &str, found: &mut Found) -> Option<HudOffset> {
        let pos = self.vec3(&format!("{key}_pos"));
        let rot = self.vec3(&format!("{key}_rot"));
        if pos.is_none() && rot.is_none() {
            return None;
        }
        let mut offset = HudOffset::ZERO;
        if let Some((v, wide)) = pos {
            offset.pos = v;
            found.keys += 1;
            found.wide |= wide;
        }
        if let Some((v, wide)) = rot {
            offset.rot = v;
            found.keys += 1;
            found.wide |= wide;
        }
        Some(offset)
    }
}

/// Parse the `hud_item_measures` keys of a section. Returns
/// `(measures, wide_16x9_keys, hand_states)`; `measures` is `None` when the
/// section carries no measure keys at all.
pub(super) fn parse_measures(
    store: &SectionStore,
    name: &str,
    widescreen: bool,
    warnings: &mut Vec<String>,
    max: usize,
) -> (Option<HudMeasures>, usize, usize) {
    let mut reader = MeasureReader {
        store,
        section: name,
        widescreen,
        warnings,
        max,
        wide_keys: 0,
    };
    let mut out = HudMeasures::new(widescreen);
    let mut found = Found::default();
    let mut hand_states = 0usize;

    if let Some((v, wide)) = reader.vec3("hands_position") {
        out.hands_attach.pos = v;
        found.keys += 1;
        found.wide |= wide;
    }
    if let Some((v, wide)) = reader.vec3("hands_orientation") {
        out.hands_attach.rot = v;
        found.keys += 1;
        found.wide |= wide;
    }
    if let Some((v, wide)) = reader.vec3("item_position") {
        out.item_attach.pos = v;
        found.keys += 1;
        found.wide |= wide;
    }
    if let Some((v, wide)) = reader.vec3("item_orientation") {
        out.item_attach.rot = v;
        found.keys += 1;
        found.wide |= wide;
    }
    for state in HudHandState::ALL {
        let Some(prefix) = state.key_prefix() else {
            continue;
        };
        let mut state_found = Found::default();
        let Some(offset) = reader.pair(prefix, &mut state_found) else {
            continue;
        };
        found.keys += state_found.keys;
        found.wide |= state_found.wide;
        out.hands[state.index()] = offset;
        hand_states += 1;
    }
    out.alt_aim_offset = reader.pair("aim_hud_offset_alt", &mut found);
    out.lean_offset = reader.pair("lean_hud_offset", &mut found);
    out.lowered_offset = reader.pair("lowered_hud_offset", &mut found);
    out.base_offset = reader.pair("base_hud_offset", &mut found);
    // `hands_position_reload` / `hands_orientation_reload` are named apart.
    {
        let pos = reader.vec3("hands_position_reload");
        let rot = reader.vec3("hands_orientation_reload");
        if pos.is_some() || rot.is_some() {
            let mut offset = HudOffset::ZERO;
            if let Some((v, wide)) = pos {
                offset.pos = v;
                found.keys += 1;
                found.wide |= wide;
            }
            if let Some((v, wide)) = rot {
                offset.rot = v;
                found.keys += 1;
                found.wide |= wide;
            }
            out.reload_hands_attach = Some(offset);
        }
    }
    out.fire_bone = store.get(name, "fire_bone").and_then(|v| opt_bone(Some(v)));
    if let Some((v, wide)) = reader.vec3("fire_point") {
        out.fire_point = v;
        found.keys += 1;
        found.wide |= wide;
    }
    out.fire_bone2 = store.get(name, "fire_bone2").and_then(|v| opt_bone(Some(v)));
    if let Some((v, wide)) = reader.vec3("fire_point2") {
        out.fire_point2 = v;
        found.keys += 1;
        found.wide |= wide;
    }
    out.shell_bone = store.get(name, "shell_bone").and_then(|v| opt_bone(Some(v)));
    if let Some((v, wide)) = reader.vec3("shell_point") {
        out.shell_point = v;
        found.keys += 1;
        found.wide |= wide;
    }
    if let Some((v, wide)) = reader.vec3("shell_dir") {
        out.shell_dir = Some(v);
        found.keys += 1;
        found.wide |= wide;
    }
    if let Some(raw) = store.get(name, "freelook_z_offset_mul") {
        match parse_f32(raw) {
            Some(v) => {
                out.freelook_z_offset_mul = Some(v);
                found.keys += 1;
            }
            None => warn(
                reader.warnings,
                format!("[{name}]: invalid `freelook_z_offset_mul` value `{raw}`"),
                max,
            ),
        }
    }
    let wide_keys = reader.wide_keys;
    out.has_16x9 = found.wide;
    out.key_count = found.keys;
    let measures = if found.keys > 0 { Some(out) } else { None };
    (measures, wide_keys, hand_states)
}
/// Parse one `laser_*` / `lsa` section into [`LaserConfig`].
pub(super) fn parse_laser(
    store: &SectionStore,
    name: &str,
    is_lsa: bool,
    warnings: &mut Vec<String>,
    max: usize,
    stats: &mut HudParserStats,
) -> Option<LaserConfig> {
    let mut config = if is_lsa {
        LaserConfig::dot(name)
    } else {
        LaserConfig::new(name)
    };
    let mut saw_key = false;
    for (key, raw) in store.merged_items(name) {
        if !key.starts_with("laser_") || !LASER_KEYS.contains(&key.as_str()) {
            continue;
        }
        saw_key = true;
        stats.laser_keys += 1;
        match key.as_str() {
            "laser_status" => config.enabled = truthy(Some(&raw)),
            "laser_color" => match parse_color(&raw) {
                Some(color) => config.color = color,
                None => warn(
                    warnings,
                    format!("[{name}]: invalid `laser_color` value `{raw}`"),
                    max,
                ),
            },
            "laser_range" => match parse_f32(&raw) {
                Some(v) => config.range = v,
                None => warn(
                    warnings,
                    format!("[{name}]: invalid `laser_range` value `{raw}`"),
                    max,
                ),
            },
            "laser_beam" => config.beam = truthy(Some(&raw)),
            "laser_glow_texture" => config.glow_texture = opt_path(Some(&raw)),
            "laser_glow_radius" => match parse_f32(&raw) {
                Some(v) => config.glow_radius = v,
                None => warn(
                    warnings,
                    format!("[{name}]: invalid `laser_glow_radius` value `{raw}`"),
                    max,
                ),
            },
            "laser_brightness" => match parse_f32(&raw) {
                Some(v) => config.brightness = v,
                None => warn(
                    warnings,
                    format!("[{name}]: invalid `laser_brightness` value `{raw}`"),
                    max,
                ),
            },
            "laser_min_pixels" => match parse_f32(&raw) {
                Some(v) => config.min_pixels = v,
                None => warn(
                    warnings,
                    format!("[{name}]: invalid `laser_min_pixels` value `{raw}`"),
                    max,
                ),
            },
            "laser_max_pixels" => match parse_f32(&raw) {
                Some(v) => config.max_pixels = v,
                None => warn(
                    warnings,
                    format!("[{name}]: invalid `laser_max_pixels` value `{raw}`"),
                    max,
                ),
            },
            "laser_attenuation" => match parse_f32(&raw) {
                Some(v) => config.attenuation = v,
                None => warn(
                    warnings,
                    format!("[{name}]: invalid `laser_attenuation` value `{raw}`"),
                    max,
                ),
            },
            "laser_dot_bone" => {
                if let Some(bone) = opt_bone(Some(&raw)) {
                    config.dot_bone = bone;
                }
            }
            _ => {}
        }
    }
    if !saw_key && !is_lsa {
        return None;
    }
    Some(config)
}
