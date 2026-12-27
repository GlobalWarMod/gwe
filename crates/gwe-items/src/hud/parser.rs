//! Tolerant parser of the real GW HUD / laser configs (plan 48, wave 2C-2).
//!
//! Reads read-only through `gwe-assets` (`LtxFile`, so `#include` and
//! `[section]:base` headers are resolved like the engine), merges the sections
//! across files and resolves inherited keys (`hud_base`, `actor_hud`). Every
//! malformed value becomes a warning (capped), never a panic; a missing root
//! yields an empty result with one warning.
//!
//! Covered configs: `configs/creatures/actor.ltx`,
//! `configs/misc/outfit/*.ltx`, `configs/mp/mp_actor.ltx`,
//! `configs/defines.ltx` (`[hud_base]`), `configs/weapons/**/*.ltx` and detector configs.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use gwe_assets::AssetRoot;

use crate::attachment::legacy::LtxFile;
use crate::attachment::types::SectionId;

use super::laser::LaserConfig;
use super::measures::{parse_laser, parse_measures};
use super::sections::*;
use super::types::*;

/// Actor config (`player_hud_section` of the player).
pub const ACTOR_CONFIG: &str = "configs/creatures/actor.ltx";
/// Multiplayer actor config (`player_hud_section`).
pub const MP_ACTOR_CONFIG: &str = "configs/mp/mp_actor.ltx";
/// Base HUD section definitions (`[hud_base]`).
pub const DEFINES_CONFIG: &str = "configs/defines.ltx";
/// Outfit config directory (`player_hud_section` per costume).
pub const OUTFIT_CONFIG_DIR: &str = "configs/misc/outfit";
/// Weapon config directory (weapons, HUD sections, addons).
pub const WEAPON_CONFIG_DIR: &str = "configs/weapons";
const DETECTOR_CONFIG_DIR: &str = "configs/misc/items/detectors";
/// Weapon files never parsed by the HUD parser (includes / sounds / upgrades).
pub const SKIP_FILES: &[&str] = &[
    "weapons.ltx",
    "weapon_sounds.ltx",
    "weapon_upgrades.ltx",
    "upgrades_properties.ltx",
];
/// Weapon directories skipped by the HUD parser.
pub const SKIP_DIRS: &[&str] = &["sound_layers", "upgrades"];

/// Coverage counters of the HUD parser.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct HudParserStats {
    /// LTX documents parsed.
    pub files: usize,
    /// Sections seen (merged across files).
    pub sections_scanned: usize,
    /// Hands profiles (`[actor_hud*]` family / `player_hud_section` targets).
    pub hands_profiles: usize,
    /// Actor / outfit -> hands bindings (`player_hud_section`, own or inherited).
    pub hands_bindings: usize,
    /// Sections resolving `player_hud_section` (own or inherited).
    pub player_hud_section_refs: usize,
    /// Sections resolving `player_hud_section_left` / `left_hud_section`.
    pub player_hud_section_left_refs: usize,
    /// Weapon sections declaring `hud = <section>`.
    pub weapon_hud_refs: usize,
    /// Weapon HUD sections parsed (`HudProfileRegistry` size).
    pub hud_profiles: usize,
    /// Resolved rig profiles (`HudRigRegistry` size).
    pub rigs: usize,
    /// Profiles carrying `hud_item_measures` keys.
    pub measures_sections: usize,
    /// Non-normal hand-state offset pairs resolved (aim / gl / correct / alt).
    pub hand_states: usize,
    /// Anchors over all hands profiles (`ancor_N`, inherited included).
    pub anchors: usize,
    /// `_16x9` measure keys resolved.
    pub wide_16x9_keys: usize,
    /// Profiles carrying at least one `_16x9` measure key.
    pub wide_16x9_sections: usize,
    /// Rig profiles with `hud_fov` / `weapon_hud` / `hud_fov_addition_modifier`.
    pub fov_keys: usize,
    /// Sections with laser metadata (`LaserRegistry` size).
    pub laser_sections: usize,
    /// Known `laser_*` keys parsed.
    pub laser_keys: usize,
    /// Warnings collected.
    pub warnings: usize,
    /// Load duration in milliseconds.
    pub load_ms: f64,
}

/// Result of the HUD parser.
#[derive(Clone, Debug, Default)]
pub struct ParsedHud {
    /// Hands profiles (`HudSlotRegistry` records).
    pub hands: Vec<HudProfileDef>,
    /// Weapon HUD sections (`HudProfileRegistry` records).
    pub profiles: Vec<HudProfileDef>,
    /// Resolved rig profiles (`HudRigRegistry` records).
    pub rigs: Vec<HudRigProfile>,
    /// Actor / outfit hands bindings (`HudHandsBindingRegistry` records).
    pub bindings: Vec<HudHandsBinding>,
    /// Laser metadata (`LaserRegistry` records).
    pub lasers: Vec<LaserConfig>,
    /// `[actor] player_hud_section` (default hands section of the player).
    pub actor_hud: Option<SectionId>,
    /// Non-fatal diagnostics (capped).
    pub warnings: Vec<String>,
    /// Coverage counters.
    pub stats: HudParserStats,
}

impl ParsedHud {
    /// Parse the game configs under `root` (`<game>` with `gamedata/` or the
    /// `gamedata/` directory itself). A missing root yields an empty result
    /// with one warning.
    pub fn load(root: &Path) -> Self {
        Self::load_with_screen_mode(root, true)
    }

    /// Parse the game configs with the measure variants of the selected screen mode.
    pub fn load_with_screen_mode(root: &Path, widescreen: bool) -> Self {
        let t0 = Instant::now();
        let mut warnings: Vec<String> = Vec::new();
        let assets = match AssetRoot::open(root) {
            Ok(assets) => assets,
            Err(e) => {
                warnings.push(format!("root {}: {e}", root.display()));
                return Self {
                    stats: HudParserStats {
                        warnings: 1,
                        load_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        ..HudParserStats::default()
                    },
                    warnings,
                    ..Self::default()
                };
            }
        };
        let mut paths: Vec<String> = Vec::new();
        for fixed in [ACTOR_CONFIG, MP_ACTOR_CONFIG, DEFINES_CONFIG] {
            if assets.exists(fixed) {
                paths.push(fixed.to_owned());
            }
        }
        if let Ok(entries) = assets.list_dir(OUTFIT_CONFIG_DIR) {
            let mut outfit: Vec<String> = entries
                .into_iter()
                .filter(|e| !e.ends_with('/') && e.to_ascii_lowercase().ends_with(".ltx"))
                .map(|e| format!("{OUTFIT_CONFIG_DIR}/{e}"))
                .collect();
            outfit.sort();
            paths.extend(outfit);
        }
        let mut dirs = [WEAPON_CONFIG_DIR, DETECTOR_CONFIG_DIR].map(str::to_owned).to_vec();
        let mut weapons: Vec<String> = Vec::new();
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = assets.list_dir(&dir) else {
                continue;
            };
            for entry in entries {
                if entry.ends_with('/') {
                    let name = entry.trim_end_matches('/');
                    if !SKIP_DIRS.contains(&name) {
                        dirs.push(format!("{dir}/{name}"));
                    }
                    continue;
                }
                let lower = entry.to_ascii_lowercase();
                if lower.ends_with(".ltx") && !SKIP_FILES.contains(&lower.as_str()) {
                    weapons.push(format!("{dir}/{entry}"));
                }
            }
        }
        weapons.sort();
        paths.extend(weapons);
        let mut files: Vec<LtxFile> = Vec::new();
        for path in &paths {
            match LtxFile::load(&assets, path) {
                Ok(file) => files.push(file),
                Err(e) => warnings.push(format!("{path}: {e}")),
            }
        }
        let mut parsed = Self::parse_files_with(&files, widescreen);
        warnings.extend(parsed.warnings);
        warnings.truncate(128);
        parsed.stats.warnings = warnings.len();
        parsed.warnings = warnings;
        parsed.stats.load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        parsed
    }

    /// Parse already loaded documents with the default parser.
    pub fn parse_files(files: &[LtxFile]) -> Self {
        HudParser::new().parse(files)
    }

    /// Parse already loaded documents with an explicit screen mode.
    pub fn parse_files_with(files: &[LtxFile], widescreen: bool) -> Self {
        HudParser {
            widescreen,
            ..HudParser::default()
        }
        .parse(files)
    }

    /// Hands profile by `player_hud_section`.
    pub fn hands_profile(&self, section: &str) -> Option<&HudProfileDef> {
        self.hands
            .iter()
            .find(|p| p.section.eq_ignore_ascii_case(section))
    }

    /// Weapon HUD profile by HUD section.
    pub fn profile(&self, section: &str) -> Option<&HudProfileDef> {
        self.profiles
            .iter()
            .find(|p| p.section.eq_ignore_ascii_case(section))
    }

    /// Rig profile by weapon / item section.
    pub fn rig(&self, section: &str) -> Option<&HudRigProfile> {
        self.rigs
            .iter()
            .find(|r| r.section.eq_ignore_ascii_case(section))
    }

    /// Rig profile searched by its HUD section.
    pub fn rig_by_hud_section(&self, hud_section: &str) -> Option<&HudRigProfile> {
        self.rigs.iter().find(|r| {
            r.hud_section
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(hud_section))
        })
    }

    /// Laser metadata by section.
    pub fn laser(&self, section: &str) -> Option<&LaserConfig> {
        self.lasers
            .iter()
            .find(|l| l.section.eq_ignore_ascii_case(section))
    }

    /// Hands binding by actor / outfit section.
    pub fn binding(&self, section: &str) -> Option<&HudHandsBinding> {
        self.bindings
            .iter()
            .find(|b| b.section.eq_ignore_ascii_case(section))
    }
}

/// HUD config parser options.
#[derive(Clone, Debug)]
pub struct HudParser {
    /// Use the `_16x9` key variants (engine `UICore::is_widescreen()`).
    pub widescreen: bool,
    /// Maximum number of warnings kept.
    pub max_warnings: usize,
}

impl Default for HudParser {
    fn default() -> Self {
        Self {
            widescreen: true,
            max_warnings: 128,
        }
    }
}

impl HudParser {
    /// Parser with defaults (`widescreen = true`, 128 warnings).
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse `files` into [`ParsedHud`].
    pub fn parse(&mut self, files: &[LtxFile]) -> ParsedHud {
        let t0 = Instant::now();
        let mut warnings: Vec<String> = Vec::new();
        let store = SectionStore::from_files(files, &mut warnings, self.max_warnings);
        let mut stats = HudParserStats {
            files: files.len(),
            sections_scanned: store.len(),
            ..HudParserStats::default()
        };

        // 1. Hands bindings (`player_hud_section`, `player_hud_section_left`).
        let mut bindings: Vec<HudHandsBinding> = Vec::new();
        let mut hands_targets: HashSet<String> = HashSet::new();
        for (name, _) in store.iter() {
            let right = store.get(name, "player_hud_section").and_then(opt_section);
            let left = store
                .get(name, "player_hud_section_left")
                .or_else(|| store.get(name, "left_hud_section"))
                .and_then(opt_section);
            if store.own(name, "player_hud_section").is_some() {
                stats.player_hud_section_refs += 1;
            }
            if store.own(name, "player_hud_section_left").is_some() {
                stats.player_hud_section_left_refs += 1;
            }
            if right.is_none() && left.is_none() {
                continue;
            }
            if let Some(right) = &right {
                hands_targets.insert(right.clone());
            }
            if let Some(left) = &left {
                hands_targets.insert(left.clone());
            }
            bindings.push(HudHandsBinding {
                section: name.clone(),
                right,
                left,
            });
        }
        let actor_hud = store
            .get("actor", "player_hud_section")
            .and_then(opt_section);
        stats.hands_bindings = bindings.len();

        // 2. Weapon sections, `hud` references and HUD section names.
        let mut weapon_sections: Vec<String> = Vec::new();
        let mut hud_targets: HashSet<String> = HashSet::new();
        for (name, _) in store.iter() {
            if store.inherits(name, "hud_base")
                || name.ends_with("_hud")
                || store.get(name, "addon_type").is_some()
                || store.inherits(name, "addon")
            {
                continue;
            }
            let has_hud = store.get(name, "hud").is_some();
            let has_fov = store.get(name, "hud_fov").is_some()
                || store.get(name, "weapon_hud").is_some()
                || store.get(name, "hud_fov_addition_modifier").is_some();
            let has_laser = store.get(name, "laser_status").is_some();
            let has_visual = store.get(name, "visual").is_some();
            let fallback_hud = format!("{name}_hud");
            let class_weapon = store
                .get(name, "class")
                .map(|c| {
                    let c = strip(c).to_ascii_uppercase();
                    c.starts_with("WP_") || c.starts_with("W_")
                })
                .unwrap_or(false);
            if !has_hud
                && !has_fov
                && !has_laser
                && !(class_weapon && has_visual && store.contains(&fallback_hud))
            {
                continue;
            }
            if let Some(raw) = store.get(name, "hud") {
                if let Some(target) = opt_section(raw) {
                    hud_targets.insert(target);
                    stats.weapon_hud_refs += 1;
                }
            }
            weapon_sections.push(name.clone());
        }
        // HUD sections: referenced by `hud`, `*_hud`, inheriting `hud_base`.
        let mut hud_sections: Vec<String> = Vec::new();
        for (name, _) in store.iter() {
            if name == "hud_base" {
                continue;
            }
            if hud_targets.contains(name) || name.ends_with("_hud") || store.inherits(name, "hud_base") {
                hud_sections.push(name.clone());
            }
        }

        // 3. Hands profiles: `actor_hud` family, `player_hud_section` targets.
        let mut hands_names: Vec<String> = Vec::new();
        let mut seen_hands: HashSet<String> = HashSet::new();
        for (name, _) in store.iter() {
            let is_hands = name == "actor_hud"
                || store.inherits(name, "actor_hud")
                || name.starts_with("actor_hud")
                || name.starts_with("act_hand")
                || name.starts_with("wpn_hand")
                || hands_targets.contains(name);
            if is_hands && seen_hands.insert(name.clone()) {
                hands_names.push(name.clone());
            }
        }
        hands_names.sort();
        let mut hands: Vec<HudProfileDef> = Vec::new();
        for name in &hands_names {
            let profile = parse_profile(
                &store,
                name,
                HudProfileKind::Hands,
                self.widescreen,
                &mut warnings,
                self.max_warnings,
                &mut stats,
            );
            stats.hands_profiles += 1;
            stats.anchors += profile.anchor_count();
            if profile.measures.is_some() {
                stats.measures_sections += 1;
            }
            hands.push(profile);
        }

        // 4. Weapon HUD sections -> `HudProfileDef` (Weapon).
        hud_sections.sort();
        let mut profiles: Vec<HudProfileDef> = Vec::new();
        for name in &hud_sections {
            if seen_hands.contains(name) {
                continue;
            }
            let profile = parse_profile(
                &store,
                name,
                HudProfileKind::Weapon,
                self.widescreen,
                &mut warnings,
                self.max_warnings,
                &mut stats,
            );
            if profile.measures.is_some() {
                stats.measures_sections += 1;
            }
            stats.hud_profiles += 1;
            profiles.push(profile);
        }
        let profile_index: HashMap<String, usize> = profiles
            .iter()
            .enumerate()
            .map(|(i, p)| (p.section.clone(), i))
            .collect();

        // 5. Rig profiles for weapon sections.
        weapon_sections.sort();
        let mut rigs: Vec<HudRigProfile> = Vec::new();
        for name in &weapon_sections {
            let mut rig = HudRigProfile::new(name);
            rig.fov = store.get(name, "hud_fov").and_then(parse_f32);
            rig.weapon_hud = store.get(name, "weapon_hud").and_then(parse_f32);
            rig.fov_addition = store
                .get(name, "hud_fov_addition_modifier")
                .and_then(parse_f32);
            if rig.fov.is_some() || rig.weapon_hud.is_some() || rig.fov_addition.is_some() {
                stats.fov_keys += 1;
            }
            rig.laser_status = truthy(store.get(name, "laser_status"));
            let hud_section = store.get(name, "hud").and_then(opt_section).or_else(|| {
                let fallback = format!("{name}_hud");
                if store.contains(&fallback) {
                    Some(fallback)
                } else {
                    None
                }
            });
            if let Some(hud) = &hud_section {
                rig.hud_section = Some(hud.clone());
                if let Some(&idx) = profile_index.get(hud) {
                    let profile = &profiles[idx];
                    rig.visual = profile.visual.clone();
                    rig.visual_left = profile.visual_left.clone();
                    rig.monolithic = profile.monolithic;
                    rig.measures = profile.measures_or_default();
                    rig.measures.widescreen = self.widescreen;
                    rig.attach_place_idx = profile.attach_place_idx;
                    rig.zoom_hide_crosshair = profile.zoom_hide_crosshair;
                    if rig.fov.is_none() {
                        rig.fov = profile.fov;
                    }
                    if rig.fov_addition.is_none() {
                        rig.fov_addition = profile.fov_addition;
                    }
                } else if store.contains(hud) {
                    let profile = parse_profile(
                        &store,
                        hud,
                        HudProfileKind::Weapon,
                        self.widescreen,
                        &mut warnings,
                        self.max_warnings,
                        &mut stats,
                    );
                    rig.measures = profile.measures_or_default();
                    rig.visual = profile.visual;
                    rig.visual_left = profile.visual_left;
                    rig.monolithic = profile.monolithic;
                    rig.attach_place_idx = profile.attach_place_idx;
                    rig.zoom_hide_crosshair = profile.zoom_hide_crosshair;
                } else {
                    warn(
                        &mut warnings,
                        format!("[{name}]: hud section `{hud}` not found"),
                        self.max_warnings,
                    );
                }
            }
            if let Some(hands_section) = store.get(name, "player_hud_section").and_then(opt_section) {
                if let Some(hands_profile) = hands.iter().find(|h| h.section == hands_section) {
                    rig = rig.with_hands(hands_profile);
                } else {
                    rig.hands_section = Some(hands_section);
                }
            }
            rigs.push(rig);
        }
        stats.rigs = rigs.len();

        // 6. Laser metadata: `laser_*` keys, `addon_type = lsa` addons with a
        //    visual and weapon `laser_status` sections.
        let mut lasers: Vec<LaserConfig> = Vec::new();
        for (name, _) in store.iter() {
            let is_lsa = name != "lsa"
                && (store.inherits(name, "lsa")
                || store
                    .get(name, "addon_type")
                    .map(|v| strip(v).eq_ignore_ascii_case("lsa"))
                    .unwrap_or(false))
                && store
                    .own(name, "visual")
                    .map(|v| !strip(v).is_empty())
                    .unwrap_or(false);
            let has_laser_key = store.has_laser_key(name);
            if !is_lsa && !has_laser_key {
                continue;
            }
            if let Some(laser) = parse_laser(
                &store,
                name,
                is_lsa,
                &mut warnings,
                self.max_warnings,
                &mut stats,
            ) {
                lasers.push(laser);
            }
        }
        lasers.sort_by(|a, b| a.section.cmp(&b.section));
        stats.laser_sections = lasers.len();
        stats.wide_16x9_sections = profiles
            .iter()
            .chain(hands.iter())
            .filter(|p| p.measures.as_ref().is_some_and(|m| m.has_16x9))
            .count();
        warnings.truncate(self.max_warnings);
        stats.warnings = warnings.len();
        stats.load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        ParsedHud {
            hands,
            profiles,
            rigs,
            bindings,
            lasers,
            actor_hud,
            warnings,
            stats,
        }
    }
}
/// Parse one HUD section into a profile.
#[allow(clippy::too_many_arguments)]
fn parse_profile(
    store: &SectionStore,
    name: &str,
    kind: HudProfileKind,
    widescreen: bool,
    warnings: &mut Vec<String>,
    max: usize,
    stats: &mut HudParserStats,
) -> HudProfileDef {
    let mut profile = HudProfileDef::new(name, kind);
    profile.base = store.bases(name).first().cloned();
    match kind {
        HudProfileKind::Hands => {
            profile.visual = opt_path(store.get(name, "visual"));
            profile.visual_left = opt_path(store.get(name, "visual_left"));
            profile.left_section = store
                .get(name, "left_hud_section")
                .or_else(|| store.get(name, "player_hud_section_left"))
                .and_then(opt_section)
                .filter(|s| s != name);
            profile.position = parse_vec3_key(store, name, "position", warnings, max);
            profile.orientation = parse_vec3_key(store, name, "orientation", warnings, max);
        }
        HudProfileKind::Weapon | HudProfileKind::Generic => {
            let item_visual = opt_path(store.get(name, "item_visual"));
            let visual = opt_path(store.get(name, "visual"));
            profile.monolithic = item_visual.is_none() && visual.is_some();
            let motion = |key, legacy_key| {
                let mut alias = store.get(name, key).or_else(|| store.get(name, legacy_key))?.split(',');
                let hands = alias.next()?.trim();
                let item = alias.next().map(str::trim).filter(|name| !name.is_empty()).unwrap_or(hands);
                let speed = alias.next().and_then(|raw| parse_f32(raw.trim()))
                    .filter(|speed| *speed > 0.0).unwrap_or(1.0);
                (!hands.is_empty()).then(|| HudActionMotion {
                    hands: hands.to_ascii_lowercase(), item: item.to_ascii_lowercase(), speed,
                })
            };
            profile.idle_motion = motion("anm_idle", "anim_idle").map(|clip| clip.hands);
            profile.aim_idle_motion = motion("anm_idle_aim", "anim_idle_aim").map(|clip| clip.hands);
            profile.moving_motion = motion("anm_idle_moving", "anim_idle_moving").map(|clip| (clip.hands, clip.speed));
            profile.sprint_motion = motion("anm_idle_sprint", "anim_idle_sprint").map(|clip| (clip.hands, clip.speed));
            profile.action_motions = [
                motion("anm_shots", "anim_shots"),
                motion("anm_shots_aim", "anim_shots_aim"),
                motion("anm_reload", "anim_reload"),
                motion("anm_reload_empty", "anim_reload_empty"),
                motion("anm_open", "anim_open").or_else(|| motion("anm_open", "anim_open_weapon")),
                motion("anm_open_empty", "anim_open_empty"),
                motion("anm_add_cartridge", "anim_add_cartridge"),
                motion("anm_add_cartridge_empty", "anim_add_cartridge_empty"),
                motion("anm_close", "anim_close").or_else(|| motion("anm_close", "anim_close_weapon")),
                motion("anm_close_empty", "anim_close_empty"),
                motion("anm_reload_misfire", "anim_reload_misfire"),
            ];
            profile.visual = item_visual.or(visual);
            profile.visual_left = opt_path(store.get(name, "visual_left"));
        }
    }
    profile.anchors = parse_anchors(store, name);
    let (measures, wide_keys, hand_states) =
        parse_measures(store, name, widescreen, warnings, max);
    stats.wide_16x9_keys += wide_keys;
    stats.hand_states += hand_states;
    profile.measures = measures;
    profile.attach_place_idx = store
        .get(name, "attach_place_idx")
        .and_then(parse_u32)
        .unwrap_or(0);
    profile.zoom_hide_crosshair = store.get(name, "zoom_hide_crosshair").map(|v| truthy(Some(v)));
    profile.fov = store.get(name, "hud_fov").and_then(parse_f32);
    profile.fov_addition = store
        .get(name, "hud_fov_addition_modifier")
        .and_then(parse_f32);
    profile
}

/// `ancor_N` bones of a section (inherited included), sorted by `N`.
fn parse_anchors(store: &SectionStore, name: &str) -> Vec<HudAnchor> {
    let mut anchors: Vec<HudAnchor> = Vec::new();
    for (key, value) in store.merged_items(name) {
        let Some(digits) = key.strip_prefix("ancor_") else {
            continue;
        };
        let Ok(index) = digits.parse::<u32>() else {
            continue;
        };
        let bone = strip(&value).to_ascii_lowercase();
        if bone.is_empty() || bone == "none" {
            continue;
        }
        match anchors.iter_mut().find(|a| a.index == index) {
            Some(slot) => slot.bone = bone,
            None => anchors.push(HudAnchor { index, bone }),
        }
    }
    anchors.sort_by_key(|a| a.index);
    anchors
}


pub(super) fn warn(warnings: &mut Vec<String>, message: String, max: usize) {
    if warnings.len() < max {
        warnings.push(message);
    }
}
