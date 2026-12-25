//! Legacy GW / xray LTX parser (plan 47 §2B, brief §3.4.3 "совместимость с
//! контентом GW").
//!
//! Reads real configs read-only (through `gwe-assets` `AssetRoot` /
//! `LtxDocument`, so `#include` and `[section]:base` inheritance are resolved
//! like the engine) and produces [`AttachmentDef`]s (new-system `[addon]`
//! sections and old-scheme `WP_SCOPE` / `WP_SILEN` / `WP_GLAUN` sections) and
//! [`WeaponSockets`] (root sockets from `addon_slot_<name>_offset`, `_world`,
//! `_2`, whitelists `<slot>_addons`, `dont_detachable_slots`, defaults
//! `slot_X = section` and nested `slot_X.addon.slot_Y = section|left|right`,
//! `<addon>_scale/_offset`, conflict overrides, old-scheme `scopes` /
//! `silencer_name` / `grenade_launcher_name` sockets).
//!
//! Tolerant by design: every failure becomes a warning, never a panic, and a
//! missing root yields an empty result. Coverage counters live in
//! [`ParserStats`].

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Instant;

use gwe_assets::{AssetError, AssetRoot, LtxDocument};

use super::legacy_util::*;
use super::legacy_weapon::parse_weapon;
use crate::attachment::defs::*;
use crate::attachment::registry::mount_types_for_codes;
use crate::attachment::types::*;

/// Root-relative directory of the weapon configs.
pub const WEAPON_CONFIG_DIR: &str = "configs/weapons";
/// Addon libraries loaded first (their `#include`s pull `weapons/addons/**`).
pub const ADDON_FILES: &[&str] = &[
    "configs/weapons/weapon_addons.ltx",
    "configs/weapons/weapon_scopes.ltx",
    "configs/weapons/weapon_silencers.ltx",
    "configs/weapons/weapon_launchers.ltx",
];
/// Weapon directory files that never hold weapon / addon sections.
pub const SKIP_FILES: &[&str] = &[
    "weapons.ltx",
    "weapon_addons.ltx",
    "weapon_scopes.ltx",
    "weapon_silencers.ltx",
    "weapon_launchers.ltx",
    "weapon_ammo.ltx",
    "weapon_sounds.ltx",
    "weapon_upgrades.ltx",
    "upgrades_properties.ltx",
];
/// Weapon directory sub-directories that never hold weapon sections.
pub const SKIP_DIRS: &[&str] = &["upgrades", "sound_layers", "addons"];
/// Legacy named root sockets of the engine (`addon_slot_<name>_offset` →
/// `slot_<name>`). xray keeps this list in code; here it is parser data.
pub const LEGACY_NAMED_SOCKETS: &[&str] = &[
    "bh", "mag", "dtk", "grip", "sight", "tac_grip", "cover", "cev_up", "cev_down",
];
/// Maximum legacy numeric `slot_type` (`u16`).
pub(super) const MAX_CODE: f64 = 65535.0;

/// One LTX document together with the virtual path it was read from.
#[derive(Clone, Debug)]
pub struct LtxFile {
    /// Virtual path (e.g. `configs/weapons/weapon_addons.ltx`).
    pub path: String,
    /// Parsed document.
    pub doc: LtxDocument,
}

impl LtxFile {
    /// Wrap an already parsed document.
    pub fn new(path: &str, doc: LtxDocument) -> Self {
        Self {
            path: path.to_owned(),
            doc,
        }
    }

    /// Parse raw text without resolving `#include`s (for fixtures).
    pub fn parse(path: &str, text: &str) -> Self {
        Self::new(path, LtxDocument::parse(text))
    }

    /// Load `virtual_path` from `assets` (includes resolved).
    pub fn load(assets: &AssetRoot, virtual_path: &str) -> Result<Self, AssetError> {
        Ok(Self::new(virtual_path, LtxDocument::load(assets, virtual_path)?))
    }

    /// Open the asset root at `root` and load `virtual_path` from it.
    pub fn load_root(root: &Path, virtual_path: &str) -> Result<Self, AssetError> {
        let assets = AssetRoot::open(root)?;
        Self::load(&assets, virtual_path)
    }
}

/// Parser coverage counters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ParserStats {
    /// LTX documents parsed.
    pub files: usize,
    /// Sections seen (merged across files).
    pub sections_scanned: usize,
    /// New-system addon definitions (`[addon]` inheritors).
    pub addon_sections: usize,
    /// Old-scheme addon definitions (`WP_SCOPE` / `WP_SILEN` / `WP_GLAUN`).
    pub old_scheme_addons: usize,
    /// Weapon socket tables.
    pub weapon_sections: usize,
    /// Weapons with `use_attachment_system`.
    pub attachment_system_weapons: usize,
    /// Weapons with old-scheme keys only.
    pub legacy_weapons: usize,
    /// Root sockets over all weapons.
    pub root_sockets: usize,
    /// Nested sockets over all addon definitions.
    pub nested_sockets: usize,
    /// Default addons over all weapons.
    pub defaults: usize,
    /// Root sockets with a whitelist.
    pub whitelists: usize,
    /// Root sockets marked required (`dont_detachable_slots`).
    pub required_slots: usize,
    /// Addon definitions with scope parameters.
    pub scopes: usize,
    /// Addon definitions with laser parameters.
    pub lasers: usize,
    /// Addon definitions with `has_ort`.
    pub with_ort: usize,
    /// Addon definitions with `inverted_attachment`.
    pub inverted: usize,
    /// Distinct conflict groups.
    pub conflict_groups: usize,
    /// Warnings collected.
    pub warnings: usize,
    /// Load duration in milliseconds.
    pub load_ms: f64,
}

/// Result of the legacy parser.
#[derive(Clone, Debug, Default)]
pub struct ParsedAttachments {
    /// Addon definitions (new system first, then old scheme).
    pub attachments: Vec<AttachmentDef>,
    /// Weapon socket tables.
    pub weapons: Vec<WeaponSockets>,
    /// Mount types for the legacy numeric codes observed (no builtins).
    pub mount_types: Vec<MountTypeDef>,
    /// Conflict groups observed in the configs.
    pub conflict_groups: Vec<ConflictGroupDef>,
    /// Non-fatal diagnostics (capped).
    pub warnings: Vec<String>,
    /// Coverage counters.
    pub stats: ParserStats,
}

impl ParsedAttachments {
    /// Parse the game configs under `root` (`<game>` with `gamedata/` or the
    /// `gamedata/` directory itself). A missing root yields an empty result
    /// with one warning.
    pub fn load(root: &Path) -> Self {
        let t0 = Instant::now();
        let mut warnings: Vec<String> = Vec::new();
        let assets = match AssetRoot::open(root) {
            Ok(assets) => assets,
            Err(e) => {
                warnings.push(format!("root {}: {e}", root.display()));
                return Self {
                    stats: ParserStats {
                        warnings: 1,
                        load_ms: t0.elapsed().as_secs_f64() * 1000.0,
                        ..ParserStats::default()
                    },
                    warnings,
                    ..Self::default()
                };
            }
        };
        let mut files: Vec<LtxFile> = Vec::new();
        for path in ADDON_FILES {
            if !assets.exists(path) {
                continue;
            }
            match LtxFile::load(&assets, path) {
                Ok(file) => files.push(file),
                Err(e) => warnings.push(format!("{path}: {e}")),
            }
        }
        let mut paths: Vec<String> = Vec::new();
        let mut dirs: Vec<String> = vec![WEAPON_CONFIG_DIR.to_owned()];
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
                    paths.push(format!("{dir}/{entry}"));
                }
            }
        }
        paths.sort();
        for path in paths {
            match LtxFile::load(&assets, &path) {
                Ok(file) => files.push(file),
                Err(e) => warnings.push(format!("{path}: {e}")),
            }
        }
        let mut parsed = parse_legacy_addons(&files);
        warnings.extend(parsed.warnings);
        warnings.truncate(128);
        parsed.stats.warnings = warnings.len();
        parsed.warnings = warnings;
        parsed.stats.load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        parsed
    }

    /// Parse already loaded documents.
    pub fn parse_files(files: &[LtxFile]) -> Self {
        parse_legacy_addons(files)
    }

    /// Addon definition by section (case-insensitive).
    pub fn attachment(&self, section: &str) -> Option<&AttachmentDef> {
        self.attachments
            .iter()
            .find(|d| d.section.eq_ignore_ascii_case(section))
    }

    /// Weapon socket table by section (case-insensitive).
    pub fn weapon(&self, section: &str) -> Option<&WeaponSockets> {
        self.weapons
            .iter()
            .find(|w| w.section.eq_ignore_ascii_case(section))
    }
}

/// Legacy GW / xray LTX parser.
#[derive(Clone, Debug)]
pub struct LegacyAttachmentParser {
    /// Maximum number of warnings kept.
    pub max_warnings: usize,
    /// Parse old-scheme addon sections (`WP_SCOPE` / `WP_SILEN` / `WP_GLAUN`).
    pub include_old_scheme: bool,
}

impl Default for LegacyAttachmentParser {
    fn default() -> Self {
        Self {
            max_warnings: 128,
            include_old_scheme: true,
        }
    }
}

impl LegacyAttachmentParser {
    /// Parser with defaults (128 warnings, old scheme included).
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse `files` into [`ParsedAttachments`].
    pub fn parse(&mut self, files: &[LtxFile]) -> ParsedAttachments {
        let mut warnings: Vec<String> = Vec::new();
        let t0 = Instant::now();
        let sections = merge_docs(files, &mut warnings, self.max_warnings);
        let index: HashMap<String, usize> = sections
            .iter()
            .enumerate()
            .map(|(i, s)| (s.name.clone(), i))
            .collect();
        let mut new_addons: Vec<usize> = Vec::new();
        let mut old_addons: Vec<usize> = Vec::new();
        let mut weapon_idx: Vec<usize> = Vec::new();
        for (i, sec) in sections.iter().enumerate() {
            if is_new_addon(&sections, &index, sec) {
                new_addons.push(i);
            } else if self.include_old_scheme && is_old_addon(sec) {
                old_addons.push(i);
            } else if is_weapon_section(sec) {
                weapon_idx.push(i);
            }
        }
        let addon_names: HashSet<String> = new_addons
            .iter()
            .chain(old_addons.iter())
            .map(|i| sections[*i].name.clone())
            .collect();
        let mut stats = ParserStats {
            files: files.len(),
            sections_scanned: sections.len(),
            ..ParserStats::default()
        };
        let mut codes: Vec<u16> = Vec::new();
        let mut attachments: Vec<AttachmentDef> = Vec::new();
        for i in new_addons.iter().chain(old_addons.iter()) {
            let old = old_addons.contains(i);
            let def = parse_addon(
                &sections[*i],
                old,
                &addon_names,
                &mut codes,
                &mut warnings,
                self.max_warnings,
            );
            if old {
                stats.old_scheme_addons += 1;
            } else {
                stats.addon_sections += 1;
            }
            stats.nested_sockets += def.sockets.len();
            if def.scope.is_some() {
                stats.scopes += 1;
            }
            if def.laser.is_some() {
                stats.lasers += 1;
            }
            if def.has_ort {
                stats.with_ort += 1;
            }
            if def.inverted {
                stats.inverted += 1;
            }
            attachments.push(def);
        }
        let mut weapons: Vec<WeaponSockets> = Vec::new();
        for i in &weapon_idx {
            let ws = parse_weapon(
                &sections[*i],
                &sections,
                &index,
                &addon_names,
                &mut codes,
                &mut warnings,
                self.max_warnings,
            );
            stats.weapon_sections += 1;
            if ws.use_attachment_system {
                stats.attachment_system_weapons += 1;
            } else {
                stats.legacy_weapons += 1;
            }
            stats.root_sockets += ws.sockets.len();
            stats.defaults += ws.defaults.len();
            stats.whitelists += ws
                .sockets
                .iter()
                .filter(|s| s.whitelist.is_some())
                .count();
            stats.required_slots += ws.sockets.iter().filter(|s| s.required).count();
            weapons.push(ws);
        }
        let mut groups: Vec<String> = Vec::new();
        for def in &attachments {
            for group in def.occupy_groups.iter().chain(def.conflict_groups.iter()) {
                push_group(&mut groups, group);
            }
            for socket in &def.sockets {
                for group in slot_groups(&socket.conflict) {
                    push_group(&mut groups, group);
                }
            }
        }
        for ws in &weapons {
            for entry in &ws.slot_overrides {
                for group in slot_groups(&entry.conflict) {
                    push_group(&mut groups, group);
                }
            }
            for over in &ws.addon_overrides {
                for group in over
                    .occupy_groups
                    .iter()
                    .flatten()
                    .chain(over.conflict_groups.iter().flatten())
                {
                    push_group(&mut groups, group);
                }
            }
        }
        groups.sort();
        stats.conflict_groups = groups.len();
        let conflict_groups: Vec<ConflictGroupDef> =
            groups.iter().map(|g| ConflictGroupDef::new(g)).collect();
        warnings.truncate(self.max_warnings);
        stats.warnings = warnings.len();
        stats.load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        ParsedAttachments {
            attachments,
            weapons,
            mount_types: mount_types_for_codes(&codes),
            conflict_groups,
            warnings,
            stats,
        }
    }
}

/// Parse legacy LTX documents with the default parser.
pub fn parse_legacy_addons(files: &[LtxFile]) -> ParsedAttachments {
    LegacyAttachmentParser::new().parse(files)
}

/// Load and parse the game configs under `root`.
pub fn load_legacy_attachments(root: &Path) -> ParsedAttachments {
    ParsedAttachments::load(root)
}

// --- merged section store --------------------------------------------------

pub(super) struct Section {
    pub(super) name: String,
    pub(super) bases: Vec<String>,
    pub(super) items: Vec<(String, String)>,
}

impl Section {
    pub(super) fn get(&self, key: &str) -> Option<&str> {
        if let Some((_, v)) = self.items.iter().find(|(k, _)| k == key) {
            return Some(v.as_str());
        }
        self.items
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }

    pub(super) fn has(&self, key: &str) -> bool {
        self.get(key).is_some()
    }
}

fn merge_docs(files: &[LtxFile], warnings: &mut Vec<String>, max: usize) -> Vec<Section> {
    let mut list: Vec<Section> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for file in files {
        for sec in file.doc.sections() {
            match index.get(&sec.name) {
                Some(&i) => {
                    let target = &mut list[i];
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
                    index.insert(sec.name.clone(), list.len());
                    list.push(Section {
                        name: sec.name.clone(),
                        bases: sec.base.clone(),
                        items: sec.items.clone(),
                    });
                }
            }
        }
        for missing in file.doc.missing_includes() {
            warn(warnings, format!("{}: missing include {missing}", file.path), max);
        }
    }
    list
}

pub(super) fn warn(warnings: &mut Vec<String>, message: String, max: usize) {
    if warnings.len() < max {
        warnings.push(message);
    }
}

fn inherits(sections: &[Section], index: &HashMap<String, usize>, name: &str, target: &str, depth: u32) -> bool {
    if name == target {
        return true;
    }
    if depth > 16 {
        return false;
    }
    let Some(sec) = index.get(name).map(|i| &sections[*i]) else {
        return false;
    };
    sec.bases
        .iter()
        .any(|b| b == target || inherits(sections, index, b, target, depth + 1))
}

fn class_of(sec: &Section) -> String {
    sec.get("class")
        .map(|c| {
            c.trim()
                .trim_matches('"')
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_ascii_uppercase()
        })
        .unwrap_or_default()
}

fn has_visual(sec: &Section) -> bool {
    sec.get("visual").is_some_and(|v| !strip(v).is_empty())
}

fn is_new_addon(sections: &[Section], index: &HashMap<String, usize>, sec: &Section) -> bool {
    sec.name != "addon" && has_visual(sec) && inherits(sections, index, &sec.name, "addon", 0)
}

fn is_old_addon(sec: &Section) -> bool {
    has_visual(sec)
        && matches!(class_of(sec).as_str(), "WP_SCOPE" | "WP_SILEN" | "WP_GLAUN")
}

fn is_weapon_section(sec: &Section) -> bool {
    if sec.has("debugger_category") || sec.has("addon_type") || sec.has("slot_type") {
        return false;
    }
    if sec.has("use_attachment_system") {
        return true;
    }
    if sec.items.iter().any(|(k, _)| k.starts_with("addon_slot_")) {
        return true;
    }
    let class = class_of(sec);
    let weapon_class = class.starts_with("WP_") || class.starts_with("W_");
    weapon_class
        && [
            "scopes",
            "scope_status",
            "silencer_name",
            "silencer_status",
            "grenade_launcher_name",
            "grenade_launcher_status",
            "addon_flags",
        ]
        .iter()
        .any(|k| sec.has(k))
}

fn parse_scope(sec: &Section, kind: &AddonKind) -> Option<ScopeParams> {
    const SCOPE_KEYS: &[&str] = &[
        "scope_zoom_factor",
        "scope_zoom_factor_alt",
        "scope_zoom_steps",
        "scope_dynamic_zoom",
        "scope_nightvision",
        "scope_alive_detector",
        "scope_inertion_factor",
        "min_zoom_k",
        "scope_reticle_sfp",
        "3d_fov",
        "3d_zoom_factor",
        "scope_lense_fov",
    ];
    let has_texture = sec.has("scope_texture");
    let any_key = SCOPE_KEYS.iter().any(|k| sec.has(k));
    let scope_kind = matches!(kind, AddonKind::BaseScope | AddonKind::ColimScope);
    if !has_texture && !any_key && !scope_kind {
        return None;
    }
    let mut scope = ScopeParams::with_aim_bones();
    scope.has_scope_texture = has_texture;
    scope.scope_texture = opt_path(sec.get("scope_texture"));
    scope.zoom_factor = f32_of(sec, "scope_zoom_factor");
    scope.zoom_factor_alt = f32_of(sec, "scope_zoom_factor_alt");
    scope.zoom_steps = u32_of(sec, "scope_zoom_steps");
    scope.zoom_dynamic = truthy(sec.get("scope_dynamic_zoom"));
    scope.nightvision = truthy(sec.get("scope_nightvision"));
    scope.alive_detector = truthy(sec.get("scope_alive_detector"));
    scope.inertion_factor = f32_of(sec, "scope_inertion_factor");
    scope.min_zoom_k = f32_of(sec, "min_zoom_k");
    scope.reticle_sfp = opt_path(sec.get("scope_reticle_sfp"));
    scope.fov_3d = f32_of(sec, "3d_fov");
    scope.zoom_3d = f32_of(sec, "3d_zoom_factor");
    scope.lense_fov = f32_of(sec, "scope_lense_fov");
    scope.aim_z_rot = f32_of(sec, "aim_z_rot");
    Some(scope)
}

fn parse_laser(sec: &Section, kind: &AddonKind) -> Option<LaserParams> {
    let any_key = sec.items.iter().any(|(k, _)| k.starts_with("laser_"));
    if !any_key && *kind != AddonKind::Lsa {
        return None;
    }
    let mut laser = LaserParams::dot();
    if let Some(raw) = sec.get("laser_color") {
        if let Some(values) = parse_floats(raw, 3) {
            laser.color = Some([values[0], values[1], values[2]]);
        }
    }
    laser.range = f32_of(sec, "laser_range");
    laser.beam = truthy(sec.get("laser_beam"));
    laser.enabled = sec
        .get("laser_status")
        .map(|v| truthy(Some(v)))
        .unwrap_or(true);
    Some(laser)
}

fn parse_mods(sec: &Section, kind: &AddonKind, weight: f32) -> Vec<StatModifier> {
    let mut mods = Vec::new();
    if weight > 0.0 {
        mods.push(StatModifier::add(StatId::Weight, weight));
    }
    if *kind == AddonKind::Silencer {
        mods.push(StatModifier::set(StatId::Silence, 1.0));
    }
    if kind.is_scope_like() {
        if let Some(zoom) = f32_of(sec, "scope_zoom_factor") {
            mods.push(StatModifier::set(StatId::ZoomFactor, zoom));
        }
    }
    if let Some(inertion) = f32_of(sec, "scope_inertion_factor") {
        mods.push(StatModifier::set(StatId::ZoomInertion, inertion));
    }
    if let Some(size) = u32_of(sec, "ammo_mag_size") {
        mods.push(StatModifier::set(StatId::MagSize, size as f32));
    }
    if let Some(range) = f32_of(sec, "laser_range") {
        mods.push(StatModifier::set(StatId::LaserRange, range));
    }
    mods
}

fn parse_addon(
    sec: &Section,
    old_scheme: bool,
    addon_names: &HashSet<String>,
    codes: &mut Vec<u16>,
    warnings: &mut Vec<String>,
    max: usize,
) -> AttachmentDef {
    let mut def = AttachmentDef::new(&sec.name);
    def.visual = opt_path(sec.get("visual"));
    def.visual_right = opt_path(sec.get("visual_right"));
    let class = class_of(sec);
    let kind_raw = sec.get("addon_type").map(strip).unwrap_or_default();
    def.kind = if !kind_raw.is_empty() {
        AddonKind::parse(&kind_raw)
    } else if old_scheme {
        match class.as_str() {
            "WP_SILEN" => AddonKind::Silencer,
            "WP_GLAUN" => AddonKind::Other("gl".to_owned()),
            _ => AddonKind::BaseScope,
        }
    } else {
        AddonKind::BaseScope
    };
    if old_scheme {
        def.mount = match class.as_str() {
            "WP_SILEN" => MOUNT_LEGACY_SILENCER.to_owned(),
            "WP_GLAUN" => MOUNT_LEGACY_LAUNCHER.to_owned(),
            _ => MOUNT_LEGACY_SCOPE.to_owned(),
        };
        def.legacy.source = LegacySource::OldScheme;
    } else {
        def.legacy.source = LegacySource::AttachmentSystem;
    }
    if let Some((code, truncated)) = code_of(sec, "slot_type") {
        if !old_scheme {
            def.mount = legacy_mount_id(code);
            codes.push(code);
        }
        def.legacy.raw_slot_type = Some(code);
        def.legacy.raw_slot_type_truncated = truncated;
    }
    if let Some((code, _)) = code_of(sec, "provided_slot_type") {
        def.provides = vec![legacy_mount_id(code)];
        def.legacy.raw_provided_slot_type = Some(code);
        codes.push(code);
    }
    // Nested socket types `slot_<N>` and their conflict overrides.
    for (key, value) in &sec.items {
        let lower = key.to_ascii_lowercase();
        if let Some(digits) = lower.strip_prefix("slot_") {
            if digits.bytes().all(|b| b.is_ascii_digit()) && !digits.is_empty() {
                let socket_id = format!("slot_{digits}");
                match parse_code(value) {
                    Some((code, _)) => {
                        let index = digits.parse::<u32>().unwrap_or(0);
                        codes.push(code);
                        def.legacy.raw_nested.push((index, code));
                        def.sockets.push(SocketDef::new(&socket_id, &legacy_mount_id(code)));
                    }
                    None => warn(
                        warnings,
                        format!("[{}]: invalid `{key}` value `{value}`", sec.name),
                        max,
                    ),
                }
            }
        }
    }
    for (key, value) in &sec.items {
        let lower = key.to_ascii_lowercase();
        let Some((base, field)) = split_conflict_key(&lower) else {
            continue;
        };
        let base = base.to_owned();
        if base == "attachment" {
            continue;
        }
        if base.starts_with("slot_") {
            let socket_id = base.to_owned();
            let provided = def
                .provides
                .first()
                .cloned()
                .unwrap_or_else(|| MOUNT_NONE.to_owned());
            let position = match def.sockets.iter().position(|s| s.id == socket_id) {
                Some(pos) => pos,
                None => {
                    def.sockets.push(SocketDef {
                        id: socket_id.clone(),
                        mount: provided,
                        ui_label: Some(socket_id.clone()),
                        ..SocketDef::default()
                    });
                    def.sockets.len() - 1
                }
            };
            set_slot_conflict(&mut def.sockets[position].conflict, field, value);
        } else if addon_names.contains(&base) {
            set_addon_override(&mut def.addon_overrides, &base, field, value);
        }
    }
    def.weight = f32_of(sec, "inv_weight").unwrap_or(0.0).max(0.0);
    def.cost = i64_of(sec, "cost").unwrap_or(0).max(0);
    def.name_id = opt_path(sec.get("inv_name"));
    def.has_ort = truthy(sec.get("has_ort"));
    def.inverted = truthy(sec.get("inverted_attachment"));
    def.mag_type = opt_sym(sec.get("mag_type"));
    def.grip_type = opt_sym(sec.get("grip_type"));
    def.mag_size = u32_of(sec, "ammo_mag_size");
    def.occupy_groups = sec
        .get("attachment_occupy_groups")
        .map(parse_groups)
        .unwrap_or_default();
    def.conflict_groups = sec
        .get("attachment_conflict_groups")
        .map(parse_groups)
        .unwrap_or_default();
    def.conflict_mode = ConflictMode::parse(sec.get("attachment_conflict_mode").unwrap_or(""));
    def.hide_bones = sec
        .get("hide_bones")
        .map(parse_groups)
        .unwrap_or_default();
    def.show_bones = sec
        .get("show_bones")
        .map(parse_groups)
        .unwrap_or_default();
    def.scope = parse_scope(sec, &def.kind);
    def.laser = parse_laser(sec, &def.kind);
    if def.laser.is_some() && !def.hide_bones.iter().any(|b| b == LASER_DOT_BONE) {
        def.hide_bones.push(LASER_DOT_BONE.to_owned());
    }
    def.mods = parse_mods(sec, &def.kind, def.weight);
    def.legacy.inherited = sec.bases.clone();
    def
}

