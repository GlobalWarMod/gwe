//! Weapon config resolution for `--weapon <section>`: maps a `gwe-items`
//! [`ItemDef`] (from the already loaded [`ItemRegistry`]) to the
//! [`ShotWeaponConfig`] of the Shot/Bullet Manager and resolves the HUD
//! viewmodel model from the item's `visual`.
//!
//! Mapping (first wave — stats + visual only; inventory/equipment wiring and
//! `ammo_class` / `fire_modes` behaviour come later):
//!
//! * `ammo_mag_size` / `mag_size` -> `magazine_cap` (default
//!   [`SHOT_MAGAZINE`] when the section has no key; an explicit `0` is
//!   rejected);
//! * reserve ammo -> `magazine * RESERVE_MULTIPLIER` (3x magazine;
//!   `startup_ammo` in the GW configs is not read by `gwe-items`);
//! * Weapon-specific `hit_power` -> `damage`. The generic
//!   `default_weapon_params` template keeps the manager's [`SHOT_DAMAGE`].
//! * `rpm` -> `interval_ticks = round(hz * 60 / rpm)` at [`WEAPON_HZ`]
//!   (default [`DEFAULT_RPM`] = 600 when absent);
//! * `fire_modes` / `ammo_class` are parsed and kept in [`WeaponSetup`] for
//!   later (auto / queue fire and ammo selection are out of this wave);
//! * staged reload and condition/misfire use the weapon section keys;
//! * the other `ShotWeaponConfig` fields keep the manager defaults
//!   ([`ShotWeaponConfig::new`]: range 60 m, reload 2 s, spread 0.6°, no
//!   wear/misfire).
//!
//! Visual: `--viewmodel <ogf>` still wins when given. Otherwise the item
//! `visual` is used, preferring the sibling `*_hud.ogf` model when the
//! `*_world.ogf` visual maps trivially to an installed file (the HUD model
//! lives next to the world model in GW: `wpn_ak74_n_world.ogf` ->
//! `wpn_ak74_n_hud.ogf`, `wpn_pm_world.ogf` -> `wpn_pm_hud.ogf`).

use std::fmt;
use std::path::Path;

use gwe_headless::sim::{ShotWeaponConfig, SHOT_DAMAGE, SHOT_MAGAZINE, SHOT_MISFIRE_MAX_PROB};
use gwe_items::{ItemDef, ItemKind, ItemRegistry};

/// Tick rate of the standalone weapon clock (`--weapon` is local/SP).
pub const WEAPON_HZ: u32 = 60;
/// Shot rate assumed when the item section has no `rpm` key (matches the
/// manager default 0.1 s interval).
pub const DEFAULT_RPM: f32 = 600.0;
/// Reserve ammo multiplier applied to the magazine capacity (`magazine * 3`).
pub const RESERVE_MULTIPLIER: u32 = 3;
/// Suffix of the world model visual replaced by the HUD sibling.
const WORLD_MODEL_SUFFIX: &str = "_world.ogf";
/// Suffix of the HUD model sibling derived from the world visual.
const HUD_MODEL_SUFFIX: &str = "_hud.ogf";

/// Error of resolving `--weapon <section>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WeaponError {
    /// The section name is empty.
    EmptySection,
    /// The section is not present in the item registry.
    UnknownSection(String),
    /// The section exists but is not a weapon item (`kind != Weapon`).
    NotAWeapon { section: String, kind: String },
    /// The weapon definition carries no `WeaponStats`.
    NoWeaponStats(String),
    /// A numeric weapon stat is invalid (non-finite / out of range).
    BadNumber {
        section: String,
        field: &'static str,
        reason: &'static str,
    },
}

impl fmt::Display for WeaponError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySection => write!(f, "empty weapon section name"),
            Self::UnknownSection(section) => write!(
                f,
                "section '{section}' is not in the item registry (no such item/weapon config)"
            ),
            Self::NotAWeapon { section, kind } => write!(
                f,
                "section '{section}' is a '{kind}' item, not a weapon (needs a weapon section, e.g. wpn_ak74_n)"
            ),
            Self::NoWeaponStats(section) => {
                write!(f, "weapon section '{section}' has no weapon stats")
            }
            Self::BadNumber {
                section,
                field,
                reason,
            } => write!(f, "weapon section '{section}': bad {field} ({reason})"),
        }
    }
}

impl std::error::Error for WeaponError {}

/// Resolved weapon parameters of one `--weapon <section>` (diagnostics +
/// the first-wave config mapping result).
#[derive(Clone, Debug, PartialEq)]
pub struct WeaponSetup {
    /// Section name as resolved from the registry (lower-case).
    pub section: String,
    /// `inv_name` localization id of the item.
    pub name_id: String,
    /// Damage mapped from `hit_power` (or [`SHOT_DAMAGE`]).
    pub damage: f32,
    /// Rounds per minute mapped from `rpm` (or [`DEFAULT_RPM`]).
    pub rpm: f32,
    /// Magazine capacity mapped from `ammo_mag_size` / `mag_size`.
    pub magazine: u32,
    /// Initial reserve ammo (`magazine * RESERVE_MULTIPLIER`).
    pub reserve: u32,
    /// Parsed `fire_modes` (kept for the later auto/queue wave).
    pub fire_modes: Vec<i32>,
    /// Parsed `ammo_class` list (kept for the later ammo wave).
    pub ammo_class: Vec<String>,
    /// Raw item `visual` (relative to `gamedata/meshes`).
    pub item_visual: Option<String>,
    /// HUD viewmodel model used when `--viewmodel` is absent (normalised
    /// relative to `gamedata/meshes`).
    pub viewmodel_model: Option<String>,
    /// Source of [`Self::viewmodel_model`] (`item visual -> _hud.ogf`,
    /// `item visual`, `none`).
    pub model_source: &'static str,
}

/// Resolves only the near-field layer for the local weapon.
pub(super) fn local_shot_samples(
    registry: &ItemRegistry,
    section: &str,
    suppressed: bool,
) -> Vec<String> {
    let Some(db) = registry.configs() else { return Vec::new() };
    let key = if suppressed { "snd_silncer_shot" } else { "snd_shoot" };
    let mut samples = Vec::new();
    for variant in 0..8 {
        let key = if variant == 0 { key.to_owned() } else { format!("{key}{variant}") };
        let Some(value) = db.value(section, &key) else { continue };
        let name = value.split(',').next().unwrap_or_default().trim();
        if db.section(name).is_some() {
            for layer in 0..8 {
                let key = if layer == 0 { "snd_1_layer".to_owned() } else { format!("snd_1_layer{layer}") };
                if let Some(path) = db.value(name, &key).or_else(|| {
                    (layer == 0).then(|| db.value(name, "snd_1")).flatten()
                }) {
                    if let Some(path) = local_sample_path(path) {
                        if !samples.contains(&path) {
                            samples.push(path);
                        }
                    }
                }
            }
        } else if let Some(path) = local_sample_path(value) {
            if !samples.contains(&path) {
                samples.push(path);
            }
        }
        if samples.len() >= 8 {
            samples.truncate(8);
            break;
        }
    }
    samples
}

pub(super) fn local_sample_path(value: &str) -> Option<String> {
    let sample = value.split(',').next()?.trim().trim_matches('"').replace('\\', "/");
    if !sample.contains('/') || sample.split('/').any(|part| {
        part.is_empty() || part == "." || part == ".." || part.contains(':')
    }) {
        return None;
    }
    let extension = if sample.ends_with(".ogg") || sample.ends_with(".wav") { "" } else { ".ogg" };
    Some(format!("gamedata/sounds/{sample}{extension}"))
}

/// Maps rpm to the minimum shot interval in ticks at the given rate.
pub fn rpm_to_interval_ticks(rpm: f32, hz: u32) -> u64 {
    let hz = hz.max(1);
    let fallback = ShotWeaponConfig::new(hz).interval_ticks.max(1);
    if !rpm.is_finite() || rpm <= 0.0 {
        return fallback;
    }
    let ticks = (f64::from(hz) * 60.0 / f64::from(rpm)).round();
    if ticks.is_finite() && ticks >= 1.0 {
        ticks.min(u64::MAX as f64) as u64
    } else {
        1
    }
}

/// Maps [`gwe_items::WeaponStats`] of `section` to the Shot/Bullet Manager
/// weapon config at `hz`.
pub fn config_from_stats(
    section: &str,
    stats: &gwe_items::WeaponStats,
    hz: u32,
) -> Result<ShotWeaponConfig, WeaponError> {
    let base = ShotWeaponConfig::new(hz);
    let damage = match stats.hit_power {
        Some(v) if v.is_finite() && v >= 0.0 => v,
        Some(_) => {
            return Err(WeaponError::BadNumber {
                section: section.to_owned(),
                field: "hit_power",
                reason: "must be finite and >= 0",
            })
        }
        None => SHOT_DAMAGE,
    };
    let rpm = match stats.rpm {
        Some(v) if v.is_finite() && v > 0.0 => v,
        Some(_) => {
            return Err(WeaponError::BadNumber {
                section: section.to_owned(),
                field: "rpm",
                reason: "must be finite and > 0",
            })
        }
        None => DEFAULT_RPM,
    };
    let magazine = match stats.mag_size {
        Some(0) => {
            return Err(WeaponError::BadNumber {
                section: section.to_owned(),
                field: "ammo_mag_size",
                reason: "must be > 0",
            })
        }
        Some(v) => v,
        None => SHOT_MAGAZINE,
    };
    let reserve = magazine.saturating_mul(RESERVE_MULTIPLIER).max(magazine);
    let fraction = |value: Option<f32>, default| {
        value.filter(|v| v.is_finite()).map_or(default, |v| v.clamp(0.0, 1.0))
    };
    let misfire_start_condition = fraction(stats.misfire_start_condition, base.misfire_start_condition);
    Ok(ShotWeaponConfig {
        magazine_cap: magazine,
        reserve_cap: reserve,
        damage,
        interval_ticks: rpm_to_interval_ticks(rpm, hz),
        tri_state_reload: stats.tri_state_reload,
        use_condition: stats.use_condition.unwrap_or(base.use_condition),
        condition_shot_dec: fraction(stats.condition_shot_dec, base.condition_shot_dec),
        misfire_start_condition,
        misfire_start_prob: fraction(stats.misfire_start_prob, base.misfire_start_prob).min(SHOT_MISFIRE_MAX_PROB),
        misfire_end_condition: fraction(stats.misfire_end_condition, base.misfire_end_condition).min(misfire_start_condition),
        misfire_end_prob: fraction(stats.misfire_end_prob, base.misfire_end_prob).min(SHOT_MISFIRE_MAX_PROB),
        ..base
    })
}

/// `gamedata/meshes` directory of `root` (`<root>/gamedata/meshes`, or
/// `<root>/meshes` when `root` itself is the gamedata directory).
fn meshes_dir(root: &str) -> std::path::PathBuf {
    let root_path = Path::new(root);
    let gamedata = root_path.join("gamedata");
    if gamedata.is_dir() {
        gamedata.join("meshes")
    } else {
        root_path.join("meshes")
    }
}

/// Normalises an item `visual` (`\` -> `/`) and prefers the sibling HUD
/// model (`*_world.ogf` -> `*_hud.ogf`) when that file exists under `root`.
pub fn resolve_viewmodel_model(
    root: Option<&str>,
    item_visual: Option<&str>,
) -> (Option<String>, &'static str) {
    let Some(raw) = item_visual else {
        return (None, "none");
    };
    let normalised = raw.trim().replace('\\', "/");
    if normalised.is_empty() {
        return (None, "none");
    }
    if normalised.len() > WORLD_MODEL_SUFFIX.len()
        && normalised
            .to_ascii_lowercase()
            .ends_with(WORLD_MODEL_SUFFIX)
    {
        let stem = &normalised[..normalised.len() - WORLD_MODEL_SUFFIX.len()];
        let hud = format!("{stem}{HUD_MODEL_SUFFIX}");
        if let Some(root) = root {
            if meshes_dir(root).join(&hud).is_file() {
                return (Some(hud), "item visual -> sibling _hud.ogf");
            }
        }
    }
    (Some(normalised), "item visual")
}

/// Resolves `section` from `registry` into the [`WeaponSetup`] summary.
pub fn resolve_setup(
    registry: &ItemRegistry,
    section: &str,
    root: Option<&str>,
) -> Result<WeaponSetup, WeaponError> {
    let trimmed = section.trim();
    if trimmed.is_empty() {
        return Err(WeaponError::EmptySection);
    }
    let def: &ItemDef = registry
        .get(trimmed)
        .ok_or_else(|| WeaponError::UnknownSection(trimmed.to_owned()))?;
    if def.kind != ItemKind::Weapon {
        return Err(WeaponError::NotAWeapon {
            section: def.section.clone(),
            kind: def.kind.as_str().to_owned(),
        });
    }
    let stats = def
        .weapon
        .as_ref()
        .ok_or_else(|| WeaponError::NoWeaponStats(def.section.clone()))?;
    let config = config_from_registry(registry, &def.section, WEAPON_HZ)?;
    let (viewmodel_model, model_source) = resolve_viewmodel_model(root, def.visual.as_deref());
    Ok(WeaponSetup {
        section: def.section.clone(),
        name_id: def.name_id.clone(),
        damage: config.damage,
        rpm: match stats.rpm {
            Some(v) if v.is_finite() && v > 0.0 => v,
            _ => DEFAULT_RPM,
        },
        magazine: config.magazine_cap,
        reserve: config.reserve_cap,
        fire_modes: stats.fire_modes.clone(),
        ammo_class: stats.ammo_class.clone(),
        item_visual: def.visual.clone(),
        viewmodel_model,
        model_source,
    })
}

/// Resolves the weapon config of `setup.section` from `registry` (used both
/// by [`resolve_setup`] callers and tests).
pub fn config_from_registry(
    registry: &ItemRegistry,
    section: &str,
    hz: u32,
) -> Result<ShotWeaponConfig, WeaponError> {
    let def = registry
        .get(section.trim())
        .ok_or_else(|| WeaponError::UnknownSection(section.trim().to_owned()))?;
    if def.kind != ItemKind::Weapon {
        return Err(WeaponError::NotAWeapon {
            section: def.section.clone(),
            kind: def.kind.as_str().to_owned(),
        });
    }
    let stats = def
        .weapon
        .as_ref()
        .ok_or_else(|| WeaponError::NoWeaponStats(def.section.clone()))?;
    let mut config = config_from_stats(&def.section, stats, hz)?;
    // The global X-Ray template carries the generic hit_power placeholder.
    // Keep the shot manager's damage default until a weapon (or a weapon
    // family) supplies its own value. The resolved LTX remains available.
    if registry.configs().and_then(|db| db.value_owner(&def.section, "hit_power")).as_deref()
        == Some("default_weapon_params")
    {
        config.damage = SHOT_DAMAGE;
    }
    Ok(config)
}
