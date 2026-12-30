//! Item registry: parses the game's LTX item configs into [`ItemDef`]s.
//!
//! Items are a view of one immutable [`ConfigDb`] generation. The same
//! include graph and inheritance order drive Lua, the manifest and the server.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use gwe_configs::ConfigDb;

/// Maximum warnings kept in [`ItemRegistry::warnings`].
const MAX_WARNINGS: usize = 64;

/// Category of an item definition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ItemKind {
    /// Generic inventory item (food, medkit, artefact, quest item, ...).
    Item,
    /// Weapon (`WP_*` class).
    Weapon,
    /// Ammunition (`AMMO*` class).
    Ammo,
    /// Outfit / armor / helmet (`EQU*` / `E_*` / `EQ*` class).
    Outfit,
    /// Any other class token (`Other("<class>")`).
    Other(String),
}

impl ItemKind {
    /// Short lower-case name (`"item"`, `"weapon"`, `"ammo"`, `"outfit"` or
    /// the raw class token).
    pub fn as_str(&self) -> &str {
        match self {
            Self::Item => "item",
            Self::Weapon => "weapon",
            Self::Ammo => "ammo",
            Self::Outfit => "outfit",
            Self::Other(class) => class.as_str(),
        }
    }

    /// Maps an X-Ray `class` token (`AMMO`, `WP_AK74`, `EQU_STLK`, `II_ATTCH`,
    /// `S_FOOD`, `ARTEFACT`, ...) to an [`ItemKind`].
    pub fn from_class(class: &str) -> Self {
        let token = class.trim().to_ascii_uppercase();
        // Script aliases and engine CLSIDs of attachments share the
        // weapon prefix but must never acquire a firing profile.
        match token.as_str() {
            "WP_SCOPE" | "WP_SILEN" | "WP_GLAUN" | "W_SCOPE" | "W_SILENC" | "W_GLAUNC" => {
                return Self::Item;
            }
            "S_VOG25" | "S_OG7B" | "S_M209" | "A_VOG25" | "A_OG7B" | "A_M209" => {
                return Self::Ammo;
            }
            _ => {}
        }
        if token.starts_with("AMMO") {
            return Self::Ammo;
        }
        if token.starts_with("WP_") || token.starts_with("W_") {
            return Self::Weapon;
        }
        if token.starts_with("EQU")
            || token.starts_with("EQ_")
            || token.starts_with("E_")
            || token.starts_with("AO")
            || token.starts_with("OUTFIT")
        {
            return Self::Outfit;
        }
        if token.is_empty()
            || token.starts_with("II_")
            || token.starts_with("S_")
            || token.starts_with("D_")
            || token.starts_with("TORCH")
            || token.starts_with("ARTEFACT")
            || token == "SCRPTART"
            || token.starts_with("G_")
        {
            return Self::Item;
        }
        Self::Other(token)
    }
}

/// Weapon-specific stats parsed from the item section (all optional: not
/// every weapon defines every key).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WeaponStats {
    /// Hit power (`hit_power`), when present.
    pub hit_power: Option<f32>,
    /// Rounds per minute (`rpm`).
    pub rpm: Option<f32>,
    /// Fire modes (`fire_modes`, e.g. `1, -1` for single + auto).
    pub fire_modes: Vec<i32>,
    /// Compatible ammo sections (`ammo_class`, lower-case).
    pub ammo_class: Vec<String>,
    /// Magazine size (`ammo_mag_size` / `mag_size`).
    pub mag_size: Option<u32>,
    /// Whether reload opens, inserts rounds individually and closes.
    pub tri_state_reload: bool,
    /// Whether weapon condition affects firing (enabled by default).
    pub use_condition: Option<bool>,
    /// Condition lost per shot.
    pub condition_shot_dec: Option<f32>,
    /// Condition below which a weapon can jam.
    pub misfire_start_condition: Option<f32>,
    /// Jam probability at the start threshold.
    pub misfire_start_prob: Option<f32>,
    /// Condition at which the maximum jam probability is reached.
    pub misfire_end_condition: Option<f32>,
    /// Jam probability at or below the end threshold.
    pub misfire_end_prob: Option<f32>,
}

/// Outfit-specific stats (minimal).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OutfitStats {
    /// Extra carrying capacity in kg (`additional_inventory_weight2` /
    /// `additional_inventory_weight`), when present.
    pub max_weight: Option<f32>,
}

/// Effects in normalized actor units (health, stamina, radiation, bleeding, satiety).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ConsumableEffects {
    /// Changes applied once when a serving is consumed.
    pub instant: [f64; 5],
    /// Changes per second during the course.
    pub per_second: [f64; 5],
    /// Duration in fixed simulation ticks at 60 Hz.
    pub ticks: u32,
}

/// One item definition.
#[derive(Clone, Debug, PartialEq)]
pub struct ItemDef {
    /// Config section name (lower-case).
    pub section: String,
    /// `inv_name` value (localization id or literal name), quotes stripped.
    pub name_id: String,
    /// `inv_weight` in kg.
    pub weight: f32,
    /// `cost` in roubles (first value of a comma list; `0` when absent).
    pub cost: i64,
    /// `visual` model path (relative to `meshes/`, as written in the config).
    pub visual: Option<String>,
    /// Item category (from `class`).
    pub kind: ItemKind,
    /// Raw `class` token (`AMMO`, `WP_PM`, `II_ATTCH`, ...), `""` when absent.
    pub class: String,
    /// Weapon stats (only for [`ItemKind::Weapon`]).
    pub weapon: Option<WeaponStats>,
    /// Outfit stats (only for [`ItemKind::Outfit`]).
    pub outfit: Option<OutfitStats>,
    /// Instant health change when eaten (`eat_health`; positive = heals,
    /// negative = harms; `0.0` when absent or for non-food classes).
    pub eat_health: f32,
    /// Health regeneration rate (`boost_health_restore`; `0.0` when absent).
    /// Medkits in the GW configs restore health through this booster key
    /// (`boost_time` + `boost_health_restore`) rather than `eat_health`.
    pub boost_health_restore: f32,
}

impl ItemDef {
    /// Whether using this item is known to restore health: only
    /// [`ItemKind::Item`] definitions whose configs carry a positive health
    /// effect (`eat_health` or `boost_health_restore`). Documents, PDAs,
    /// torches, detectors and other non-consumables have no such effect and
    /// must never be spent as a medkit.
    pub fn is_healing_consumable(&self) -> bool {
        self.kind == ItemKind::Item && (self.eat_health > 0.0 || self.boost_health_restore > 0.0)
    }
}

/// Registry counters (see [`ItemRegistry::stats`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RegistryStats {
    /// Number of config files read (includes followed once).
    pub files_loaded: usize,
    /// Raw sections seen before filtering.
    pub sections_scanned: usize,
    /// Total definitions registered.
    pub total: usize,
    /// Definitions of kind [`ItemKind::Weapon`].
    pub weapons: usize,
    /// Definitions of kind [`ItemKind::Ammo`].
    pub ammo: usize,
    /// Definitions of kind [`ItemKind::Item`].
    pub items: usize,
    /// Definitions of kind [`ItemKind::Outfit`].
    pub outfits: usize,
    /// Definitions of kind [`ItemKind::Other`].
    pub other: usize,
    /// Warnings collected while loading.
    pub warnings: usize,
    /// Load duration in milliseconds.
    pub load_ms: f64,
}

/// Item definitions parsed from the game configs.
#[derive(Clone, Debug, Default)]
pub struct ItemRegistry {
    configs: Option<Arc<ConfigDb>>,
    defs: Vec<ItemDef>,
    index: HashMap<String, usize>,
    warnings: Vec<String>,
    stats: RegistryStats,
}

impl ItemRegistry {
    /// Empty registry (no definitions).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Loads the item registry from `root` (`<game>` containing `gamedata/` or
    /// the `gamedata/` directory itself). Never panics: errors end up in
    /// [`ItemRegistry::warnings`] and the registry holds whatever parsed.
    pub fn load(root: &Path) -> Self {
        let _z = gwe_profiler::zone!("items/load_registry");
        let t0 = Instant::now();
        let mut reg = Self::from_config(Arc::new(ConfigDb::load(root)));
        reg.stats.load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        reg
    }

    /// The exact definition generation used by this registry, if loaded.
    pub fn configs(&self) -> Option<&Arc<ConfigDb>> {
        self.configs.as_ref()
    }

    /// Reads the treatment and nourishment keys from the resolved item section.
    pub fn consumable(&self, section: &str) -> Option<ConsumableEffects> {
        let item = self.get(section)?;
        if item.kind != ItemKind::Item {
            return None;
        }
        let configs = self.configs.as_ref()?;
        let read = |key| configs.value(section, key)
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|value| value.is_finite())
            .unwrap_or(0.0);
        let instant = [
            read("eat_health"),
            read("eat_power"),
            read("eat_radiation"),
            -read("eat_wounds_heal"),
            read("eat_satiety"),
        ];
        let per_second = [
            read("boost_health_restore"),
            read("boost_power_restore"),
            -read("boost_radiation_restore"),
            -read("boost_bleeding_restore"),
            read("boost_satiety_restore"),
        ];
        let ticks = (read("boost_time") * 60.0).ceil().clamp(0.0, f64::from(u32::MAX)) as u32;
        (instant.iter().any(|&v| v != 0.0)
            || ticks != 0 && per_second.iter().any(|&v| v != 0.0))
            .then_some(ConsumableEffects { instant, per_second, ticks })
    }

    /// Builds the item index without reopening any configuration files.
    pub fn from_config(configs: Arc<ConfigDb>) -> Self {
        let t0 = Instant::now();
        let mut reg = Self::default();
        let mut warnings = Vec::new();
        for message in configs.errors().iter().chain(configs.warnings()).take(MAX_WARNINGS) {
            warnings.push(message.clone());
        }
        reg.stats.sections_scanned = configs.len();
        for name in configs.sections_with_value("inv_name") {
            let items = configs.resolved_items(name);
            if let Some(def) = build_def(name, &items, &mut warnings) {
                let idx = reg.defs.len();
                match def.kind {
                    ItemKind::Weapon => reg.stats.weapons += 1,
                    ItemKind::Ammo => reg.stats.ammo += 1,
                    ItemKind::Item => reg.stats.items += 1,
                    ItemKind::Outfit => reg.stats.outfits += 1,
                    ItemKind::Other(_) => reg.stats.other += 1,
                }
                reg.index.insert(def.section.clone(), idx);
                reg.defs.push(def);
            }
        }
        reg.stats.total = reg.defs.len();
        reg.stats.files_loaded = configs.stats().files_parsed;
        reg.configs = Some(configs);
        reg.warnings = warnings;
        reg.warnings.truncate(MAX_WARNINGS);
        reg.stats.warnings = reg.warnings.len();
        reg.stats.load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        reg
    }

    /// Item definition by section (case-insensitive).
    pub fn get(&self, section: &str) -> Option<&ItemDef> {
        let key = section.trim().to_ascii_lowercase();
        self.index.get(&key).map(|&i| &self.defs[i])
    }

    /// Number of registered definitions.
    pub fn len(&self) -> usize {
        self.defs.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// All definitions in load order.
    pub fn defs(&self) -> &[ItemDef] {
        &self.defs
    }

    /// Section names of every definition.
    pub fn sections(&self) -> Vec<&str> {
        self.defs.iter().map(|d| d.section.as_str()).collect()
    }

    /// Warnings collected during [`ItemRegistry::load`].
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Load counters (definition counts by kind, files, load time).
    pub fn stats(&self) -> &RegistryStats {
        &self.stats
    }
}

fn push_warning(warnings: &mut Vec<String>, message: String) {
    if warnings.len() < MAX_WARNINGS {
        warnings.push(message);
    }
}

/// Strips whitespace around a config value and one pair of surrounding
/// quotes.
fn strip_quotes(raw: &str) -> String {
    let v = raw.trim();
    let v = v
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(v);
    v.trim().to_owned()
}

fn lookup<'a>(items: &'a [(String, String)], key: &str) -> Option<&'a str> {
    items
        .iter()
        .find(|(k, _)| k == key)
        .or_else(|| items.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)))
        .map(|(_, v)| v.as_str())
}

fn first_token(raw: &str) -> &str {
    let cleaned = raw.trim().trim_matches('"');
    cleaned
        .split(',')
        .next()
        .unwrap_or("")
        .split_whitespace()
        .next()
        .unwrap_or("")
}

fn parse_bool(items: &[(String, String)], key: &str) -> Option<bool> {
    match lookup(items, key)?.trim().to_ascii_lowercase().as_str() {
        "on" | "yes" | "true" | "1" => Some(true),
        "off" | "no" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn parse_f32(items: &[(String, String)], key: &str) -> Option<f32> {
    let raw = lookup(items, key)?;
    first_token(raw).parse::<f32>().ok().filter(|v| v.is_finite())
}

fn parse_i64(items: &[(String, String)], key: &str) -> Option<i64> {
    let raw = lookup(items, key)?;
    let token = first_token(raw);
    if let Ok(v) = token.parse::<i64>() {
        return Some(v);
    }
    token
        .parse::<f32>()
        .ok()
        .filter(|v| v.is_finite())
        .map(|v| v.round() as i64)
}

fn parse_u32(items: &[(String, String)], key: &str) -> Option<u32> {
    parse_i64(items, key).and_then(|v| u32::try_from(v).ok())
}

fn parse_i32_list(items: &[(String, String)], key: &str) -> Vec<i32> {
    let Some(raw) = lookup(items, key) else {
        return Vec::new();
    };
    raw.split(',')
        .filter_map(|part| part.trim().trim_matches('"').parse::<i32>().ok())
        .collect()
}

fn parse_str_list(items: &[(String, String)], key: &str) -> Vec<String> {
    let Some(raw) = lookup(items, key) else {
        return Vec::new();
    };
    raw.split(',')
        .map(|part| part.trim().trim_matches('"').to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect()
}

fn build_def(
    section: &str,
    items: &[(String, String)],
    warnings: &mut Vec<String>,
) -> Option<ItemDef> {
    let name_id = lookup(items, "inv_name").map(strip_quotes).unwrap_or_default();
    if name_id.is_empty() {
        return None;
    }
    let class = lookup(items, "class").map(strip_quotes).unwrap_or_default();
    let kind = ItemKind::from_class(&class);
    let weight = match lookup(items, "inv_weight") {
        Some(raw) => match parse_f32(items, "inv_weight") {
            Some(v) => v.max(0.0),
            None => {
                push_warning(
                    warnings,
                    format!("[{section}]: invalid inv_weight `{raw}`"),
                );
                0.0
            }
        },
        None => 0.0,
    };
    let cost = parse_i64(items, "cost").unwrap_or(0).max(0);
    let visual = lookup(items, "visual")
        .map(strip_quotes)
        .filter(|v| !v.is_empty());
    let weapon = if kind == ItemKind::Weapon {
        Some(WeaponStats {
            hit_power: parse_f32(items, "hit_power"),
            rpm: parse_f32(items, "rpm"),
            fire_modes: parse_i32_list(items, "fire_modes"),
            ammo_class: parse_str_list(items, "ammo_class"),
            mag_size: parse_u32(items, "ammo_mag_size").or_else(|| parse_u32(items, "mag_size")),
            tri_state_reload: parse_bool(items, "tri_state_reload").unwrap_or(false),
            use_condition: parse_bool(items, "use_condition"),
            condition_shot_dec: parse_f32(items, "condition_shot_dec"),
            misfire_start_condition: parse_f32(items, "misfire_start_condition"),
            misfire_start_prob: parse_f32(items, "misfire_start_prob"),
            misfire_end_condition: parse_f32(items, "misfire_end_condition"),
            misfire_end_prob: parse_f32(items, "misfire_end_prob"),
        })
    } else {
        None
    };
    let outfit = if kind == ItemKind::Outfit {
        Some(OutfitStats {
            max_weight: parse_f32(items, "additional_inventory_weight2")
                .or_else(|| parse_f32(items, "additional_inventory_weight")),
        })
    } else {
        None
    };
    // Health effects of consumables: medkits in the GW configs restore health
    // through the booster keys (`boost_health_restore` over `boost_time`),
    // food and some medical items through `eat_health`. Negative values harm
    // and are clamped to `0.0` so they never count as a healing effect.
    let eat_health = parse_f32(items, "eat_health").unwrap_or(0.0).max(0.0);
    let boost_health_restore = parse_f32(items, "boost_health_restore")
        .unwrap_or(0.0)
        .max(0.0);
    Some(ItemDef {
        section: section.to_owned(),
        name_id,
        weight,
        cost,
        visual,
        kind,
        class,
        weapon,
        outfit,
        eat_health,
        boost_health_restore,
    })
}
