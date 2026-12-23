//! Squad description templates (`configs/misc/squad_descr*.ltx`).
//!
//! `configs/misc/squad_descr.ltx` includes the per-level `squad_descr_*.ltx`
//! files and the per-faction `squad_descr/*.ltx` templates. Every template is
//! a section based on `online_offline_group`:
//!
//! ```text
//! [esc_2_12_stalker_wolf_squad]:online_offline_group
//! faction = stalker
//! npc = esc_2_12_stalker_wolf
//! story_id = esc_2_12_stalker_wolf_squad
//!
//! [army_sim_squad_rybech]:online_offline_group
//! faction = army
//! npc_random = sim_default_military_zelen_0, sim_default_military_0, ...
//! npc_in_squad = 3, 3
//! ```
//!
//! `npc` lists concrete character names; `npc_random` lists name pools and
//! `npc_in_squad` gives the min/max squad size picked from them. The
//! templates are data for the offline squad model (factions, member counts);
//! the scripted spawn logic itself is not executed.

use std::collections::BTreeSet;

use gwe_assets::{AssetRoot, LtxDocument};

use crate::error::AlifeResult;

/// Virtual path of the root squad description document.
pub const SQUAD_DESCR_PATH: &str = "configs/misc/squad_descr.ltx";

/// One squad template (`[<section>]:online_offline_group`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquadDef {
    /// Section name (lower-case, as LTX sections are stored).
    pub section: String,
    /// Faction name (`faction = ...`), empty when missing.
    pub faction: String,
    /// Concrete character names (`npc = a, b, c`).
    pub npc: Vec<String>,
    /// Random character name pool (`npc_random = ...`).
    pub npc_random: Vec<String>,
    /// Squad size bounds (`npc_in_squad = min, max`).
    pub npc_in_squad: Option<(u32, u32)>,
    /// `story_id` when present.
    pub story_id: Option<String>,
}

impl SquadDef {
    /// Best-effort member count of the template: the `npc` list length when
    /// present, otherwise the upper bound of `npc_in_squad`, otherwise the
    /// size of the `npc_random` pool, at least 1.
    pub fn typical_members(&self) -> u32 {
        if !self.npc.is_empty() {
            return self.npc.len() as u32;
        }
        if let Some((min, max)) = self.npc_in_squad {
            return max.max(min).max(1);
        }
        self.npc_random.len().max(1) as u32
    }
}

/// Loaded squad templates.
#[derive(Debug, Clone, Default)]
pub struct SquadDefs {
    /// Templates in document order.
    pub defs: Vec<SquadDef>,
    /// Distinct faction names in ascending order.
    pub factions: Vec<String>,
    /// Parse warnings of the LTX document.
    pub warnings: Vec<String>,
}

impl SquadDefs {
    /// Number of templates.
    pub fn len(&self) -> usize {
        self.defs.len()
    }

    /// Whether no template was loaded.
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn parse_u32(text: &str) -> Option<u32> {
    text.trim().parse::<u32>().ok()
}

/// Load `configs/misc/squad_descr.ltx` with all its includes from the asset
/// root.
pub fn load_squad_defs(root: &AssetRoot) -> AlifeResult<SquadDefs> {
    let doc = LtxDocument::load(root, SQUAD_DESCR_PATH)?;
    let mut defs = Vec::new();
    let mut factions: BTreeSet<String> = BTreeSet::new();
    for section in doc.sections() {
        let is_squad = section.name.contains("online_offline_group")
            || section.base.iter().any(|b| b.contains("online_offline_group"))
            || section.contains("faction")
            || section.contains("npc")
            || section.contains("npc_random")
            || section.contains("npc_in_squad");
        if !is_squad {
            continue;
        }
        let faction = section.get("faction").unwrap_or("").trim().to_string();
        if !faction.is_empty() {
            factions.insert(faction.clone());
        }
        let npc = section.get("npc").map(split_list).unwrap_or_default();
        let npc_random = section.get("npc_random").map(split_list).unwrap_or_default();
        let npc_in_squad = section.get("npc_in_squad").and_then(|v| {
            let nums: Vec<u32> = v.split(',').filter_map(parse_u32).collect();
            match nums.as_slice() {
                [a] => Some((*a, *a)),
                [a, b, ..] => Some((*a, *b)),
                [] => None,
            }
        });
        let story_id = section
            .get("story_id")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        defs.push(SquadDef {
            section: section.name.clone(),
            faction,
            npc,
            npc_random,
            npc_in_squad,
            story_id,
        });
    }
    Ok(SquadDefs {
        defs,
        factions: factions.into_iter().collect(),
        warnings: doc.warnings().to_vec(),
    })
}
