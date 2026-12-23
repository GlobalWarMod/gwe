//! Smart terrain configurations (`configs/scripts/<level>/smart/*.ltx`).
//!
//! In GlobalWar / Call of Pripyat style content every smart terrain is one
//! LTX file named after the smart terrain object in the spawn (the spawn
//! `smart_terrain` object with the same `name_replace` carries its
//! position). The file has a `[smart_terrain]` section with
//! `squad_id`, `max_population` and optional `respawn_params`,
//! `respawn_idle`, `respawn_radius`, plus `[exclusive]` (named jobs) and
//! arbitrary scheme sections (`[respawn@<name>]`, `[spawn_monsters]`, ...).
//!
//! Positions are not stored in the LTX files; they come from the spawn
//! (`level.spawn` smart terrain objects of the level, or `all.spawn`).
//! Smart terrains that exist in the spawn but have no config file (e.g. the
//! `factory` test map has no `configs/scripts/factory` directory) are still
//! returned, with `config_path == None`.

use gwe_assets::{AssetRoot, LtxDocument};

use crate::error::{AlifeError, AlifeResult};
use crate::spawn::{SpawnObject, SMART_TERRAIN_SECTION};

/// Default capacity used when neither a config `max_population` nor a
/// caller-provided default is available.
pub const DEFAULT_MAX_POPULATION: u32 = 8;

/// One smart terrain definition (LTX config + spawn position if matched).
#[derive(Debug, Clone, PartialEq)]
pub struct SmartTerrainDef {
    /// Smart terrain name (config file stem, or the spawn object name for
    /// spawn-only terrains).
    pub name: String,
    /// Level key (directory name under `configs/scripts/`, or the requested
    /// level name for spawn-only terrains).
    pub level: String,
    /// Virtual path of the config file inside the asset root
    /// (`None` for spawn-only terrains).
    pub config_path: Option<String>,
    /// `[smart_terrain] squad_id`.
    pub squad_id: Option<u32>,
    /// `[smart_terrain] max_population` (0 when missing).
    pub max_population: u32,
    /// `[smart_terrain] respawn_params`.
    pub respawn_params: Option<String>,
    /// `[smart_terrain] respawn_idle` (milliseconds).
    pub respawn_idle: Option<u32>,
    /// `[smart_terrain] respawn_radius`.
    pub respawn_radius: Option<f32>,
    /// Number of entries of the `[exclusive]` job table.
    pub exclusive_count: usize,
    /// Total number of sections in the config document.
    pub sections: usize,
    /// World position from the matching spawn smart terrain object.
    pub position: Option<[f32; 3]>,
    /// Spawn id of the matching smart terrain object.
    pub spawn_id: Option<u32>,
}

impl SmartTerrainDef {
    /// Usable capacity in agents: `max_population` when positive, otherwise
    /// `default`.
    pub fn capacity(&self, default: u32) -> u32 {
        if self.max_population > 0 {
            self.max_population
        } else if default > 0 {
            default
        } else {
            DEFAULT_MAX_POPULATION
        }
    }

    /// Whether this definition came from a config file (false = spawn-only).
    pub fn has_config(&self) -> bool {
        self.config_path.is_some()
    }
}

/// Summary of a [`load_level_terrains`] call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LevelTerrainsStats {
    /// Config files (`smart/*.ltx`) found for the level.
    pub config_files: usize,
    /// Config definitions that matched a spawn smart terrain object.
    pub matched_positions: usize,
    /// Smart terrain objects in the spawn without a config file.
    pub spawn_only: usize,
    /// Config definitions without a matching spawn object (no position).
    pub config_only: usize,
}

fn parse_u32(text: &str) -> Option<u32> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<u32>().ok().or_else(|| t.parse::<f32>().ok().map(|f| f as u32))
}

fn parse_f32(text: &str) -> Option<f32> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    t.parse::<f32>().ok()
}

fn def_from_document(
    level: &str,
    name: &str,
    config_path: &str,
    doc: &LtxDocument,
) -> SmartTerrainDef {
    let section = doc.section("smart_terrain");
    let squad_id = section.and_then(|s| s.get("squad_id")).and_then(parse_u32);
    let max_population = section
        .and_then(|s| s.get("max_population"))
        .and_then(parse_u32)
        .unwrap_or(0);
    let respawn_params = section
        .and_then(|s| s.get("respawn_params"))
        .map(|v| v.to_string());
    let respawn_idle = section.and_then(|s| s.get("respawn_idle")).and_then(parse_u32);
    let respawn_radius = section
        .and_then(|s| s.get("respawn_radius"))
        .and_then(parse_f32);
    let exclusive_count = doc.section("exclusive").map(|s| s.len()).unwrap_or(0);
    SmartTerrainDef {
        name: name.to_string(),
        level: level.to_string(),
        config_path: Some(config_path.to_string()),
        squad_id,
        max_population,
        respawn_params,
        respawn_idle,
        respawn_radius,
        exclusive_count,
        sections: doc.len(),
        position: None,
        spawn_id: None,
    }
}

/// Load all smart terrain definitions of all levels from
/// `configs/scripts/<level>/smart/*.ltx` (positions are not attached).
pub fn load_all_defs(root: &AssetRoot) -> AlifeResult<Vec<SmartTerrainDef>> {
    let mut out = Vec::new();
    let levels = root.list_dir("configs/scripts")?;
    for entry in levels {
        let Some(level) = entry.strip_suffix('/') else {
            continue;
        };
        let smart_dir = format!("configs/scripts/{level}/smart");
        let Ok(files) = root.list_dir(&smart_dir) else {
            continue;
        };
        for file in files {
            if file.ends_with('/') {
                continue;
            }
            if !file.to_ascii_lowercase().ends_with(".ltx") {
                continue;
            }
            let path = format!("{smart_dir}/{file}");
            let doc = LtxDocument::load(root, &path)?;
            let stem = &file[..file.len() - 4];
            out.push(def_from_document(level, stem, &path, &doc));
        }
    }
    Ok(out)
}

/// Load the smart terrains of one level: config definitions from
/// `configs/scripts/<level>/smart/*.ltx` matched by name (case-insensitive)
/// with the `smart_terrain` spawn objects of `spawn_objects`, plus
/// spawn-only terrains (no config file) with `max_population` left at 0 so
/// callers apply their own default capacity.
///
/// The returned order is deterministic: config definitions sorted by file
/// name, followed by spawn-only definitions sorted by spawn name; each
/// spawn object is consumed at most once (first match by spawn id).
pub fn load_level_terrains(
    root: &AssetRoot,
    level: &str,
    spawn_objects: &[SpawnObject],
) -> AlifeResult<(Vec<SmartTerrainDef>, LevelTerrainsStats)> {
    let mut defs = Vec::new();
    let mut stats = LevelTerrainsStats::default();
    let smart_dir = format!("configs/scripts/{level}/smart");
    let files = root.list_dir(&smart_dir).unwrap_or_default();
    for file in files {
        if file.ends_with('/') {
            continue;
        }
        if !file.to_ascii_lowercase().ends_with(".ltx") {
            continue;
        }
        let path = format!("{smart_dir}/{file}");
        let doc = LtxDocument::load(root, &path)?;
        let stem = &file[..file.len() - 4];
        defs.push(def_from_document(level, stem, &path, &doc));
        stats.config_files += 1;
    }

    // Pair config definitions with spawn smart terrain objects by name.
    let mut used = vec![false; spawn_objects.len()];
    for def in &mut defs {
        for (i, obj) in spawn_objects.iter().enumerate() {
            if used[i] {
                continue;
            }
            if obj.is_smart_terrain() && obj.name.eq_ignore_ascii_case(&def.name) {
                used[i] = true;
                def.position = Some(obj.position);
                def.spawn_id = Some(obj.spawn_id);
                stats.matched_positions += 1;
                break;
            }
        }
        if def.position.is_none() {
            stats.config_only += 1;
        }
    }

    // Smart terrains present in the spawn but without a config file.
    let mut spawn_only: Vec<SmartTerrainDef> = Vec::new();
    for (i, obj) in spawn_objects.iter().enumerate() {
        if used[i] || !obj.is_smart_terrain() {
            continue;
        }
        spawn_only.push(SmartTerrainDef {
            name: obj.name.clone(),
            level: level.to_string(),
            config_path: None,
            squad_id: None,
            max_population: 0,
            respawn_params: None,
            respawn_idle: None,
            respawn_radius: None,
            exclusive_count: 0,
            sections: 0,
            position: Some(obj.position),
            spawn_id: Some(obj.spawn_id),
        });
    }
    spawn_only.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()).then(a.name.cmp(&b.name)));
    stats.spawn_only = spawn_only.len();
    defs.extend(spawn_only);
    Ok((defs, stats))
}

/// Find a smart terrain object section name (used in tests / diagnostics).
pub fn spawn_section() -> &'static str {
    SMART_TERRAIN_SECTION
}

/// Validate that the level name is usable as a virtual directory component.
pub(crate) fn validate_level_name(level: &str) -> AlifeResult<()> {
    if level.is_empty()
        || level.contains('/')
        || level.contains('\\')
        || level.contains("..")
        || level.contains(':')
    {
        return Err(AlifeError::invalid(
            "level name",
            format!("'{level}' is not a valid level directory name"),
        ));
    }
    Ok(())
}
