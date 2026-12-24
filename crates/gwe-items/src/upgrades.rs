//! Upgrade catalog: nodes `[up_*]`, groups `[up_gr_*]`, stat effects
//! `[up_sect_*]` and technician availability tables (`misc/upgrade_infos/`)
//! built on top of [`gwe_configs::ConfigDb`] typed views.
//!
//! Real GW format (outfits and weapons share it):
//!
//! * an item lists the upgrade groups it supports in `upgrades = up_gr_*`;
//! * a group (`[up_gr_*]`) lists its upgrade nodes in `elements = up_*`;
//! * a node (`[up_*]`) names the effect section (`section = up_sect_*`) and the
//!   groups unlocked once installed (`effects = up_gr_*`);
//! * an effect (`[up_sect_*]`) carries `cost`, `value` (percentage) and the
//!   stat deltas (`fire_wound_protection = 0.05`, `hit_fraction_actor = -0.15`,
//!   `inv_weight = -3.5`, `additional_inventory_weight = 10`, ...) plus
//!   optional section references (`bones_koeff_protection_add`,
//!   `immunities_sect_add`).

use std::collections::BTreeMap;

use gwe_configs::ConfigDb;

/// One installable upgrade node.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpgradeSpec {
    /// Node section (`up_firsta_stalker_outfit`).
    pub section: String,
    /// Effect section installed with the node (`up_sect_*`).
    pub target: Option<String>,
    /// Classification (`prop_armor`, `prop_reliability`, ...).
    pub property: Option<String>,
    /// `name` localization id.
    pub name_id: Option<String>,
    /// `description` localization id.
    pub description_id: Option<String>,
    /// `icon` UI texture id.
    pub icon: Option<String>,
    /// Whether the node is visible before any upgrade (`known`).
    pub known: bool,
    /// `scheme_index` (`column, row` in the upgrade tree).
    pub scheme_index: Option<(i32, i32)>,
    /// Groups unlocked once the node is installed (`effects = up_gr_*`).
    pub effects: Vec<String>,
    /// `cost` of the effect section in roubles (`0` when absent).
    pub cost: i64,
    /// `value` percentage of the effect section (`0.0` when absent).
    pub value: f32,
    /// Numeric stat deltas of the effect (`key -> delta`), sorted by key.
    pub numeric_deltas: BTreeMap<String, f32>,
    /// Non-numeric effect keys kept as `key -> value` (section references such
    /// as `immunities_sect_add`, `bones_koeff_protection_add`, ...).
    pub named_modifiers: Vec<(String, String)>,
    /// Whether the node declares script hooks (`precondition_*`, `effect_*`,
    /// `prereq_*` functors) that Rust cannot evaluate.
    pub has_script_hooks: bool,
}

/// Counters of [`UpgradeCatalog`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UpgradeCatalogStats {
    /// Number of upgrade nodes.
    pub nodes: usize,
    /// Number of upgrade groups.
    pub groups: usize,
    /// Number of effect sections referenced by nodes.
    pub effects_resolved: usize,
    /// Number of nodes with numeric stat deltas.
    pub nodes_with_deltas: usize,
    /// Number of technician availability tables.
    pub infos: usize,
    /// Total technician availability entries.
    pub info_entries: usize,
    /// Warnings collected while building the catalog.
    pub warnings: usize,
}

/// Upgrade catalog (nodes, groups, technician availability).
#[derive(Clone, Debug, Default)]
pub struct UpgradeCatalog {
    nodes: BTreeMap<String, UpgradeSpec>,
    groups: BTreeMap<String, Vec<String>>,
    infos: BTreeMap<String, Vec<String>>,
    warnings: Vec<String>,
    stats: UpgradeCatalogStats,
}

impl UpgradeCatalog {
    /// Empty catalog.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Builds the catalog from an already loaded [`ConfigDb`].
    pub fn from_config(configs: &ConfigDb) -> Self {
        let mut cat = Self::default();
        for (name, group) in configs.upgrade_groups() {
            cat.groups
                .insert(name.clone(), group.elements.clone());
        }
        for (name, def) in configs.upgrades() {
            let mut spec = UpgradeSpec {
                section: name.clone(),
                target: def.target.clone(),
                property: def.property.clone(),
                name_id: def.name_id.clone(),
                description_id: def.description_id.clone(),
                icon: def.icon.clone(),
                known: def.known.unwrap_or(false),
                scheme_index: def.scheme_index,
                effects: def.effects.clone(),
                has_script_hooks: def.precondition_functor.is_some()
                    || def.effect_functor.is_some()
                    || def.prereq_functor.is_some()
                    || def.precondition_parameter.is_some()
                    || def.effect_parameter.is_some()
                    || def.prereq_params.is_some(),
                ..UpgradeSpec::default()
            };
            if let Some(target) = def.target.as_deref() {
                match configs.upgrade_effects().get(target) {
                    Some(effect) => {
                        cat.stats.effects_resolved += 1;
                        spec.cost = i64::from(effect.cost.unwrap_or(0)).max(0);
                        spec.value = effect.value.unwrap_or(0.0);
                        for (key, raw) in &effect.stats {
                            if let Ok(value) = raw.trim().parse::<f32>() {
                                if value.is_finite() {
                                    spec.numeric_deltas.insert(key.clone(), value);
                                    continue;
                                }
                            }
                            spec.named_modifiers.push((key.clone(), raw.clone()));
                        }
                    }
                    None => push_warning(
                        &mut cat.warnings,
                        format!("[{name}]: effect section [{target}] not found"),
                    ),
                }
            }
            if !spec.numeric_deltas.is_empty() {
                cat.stats.nodes_with_deltas += 1;
            }
            cat.nodes.insert(name.clone(), spec);
        }
        for (name, info) in configs.upgrade_infos() {
            let entries: Vec<String> = info.entries.iter().map(|e| e.upgrade.clone()).collect();
            cat.stats.info_entries += entries.len();
            cat.infos.insert(name.clone(), entries);
        }
        cat.stats.nodes = cat.nodes.len();
        cat.stats.groups = cat.groups.len();
        cat.stats.infos = cat.infos.len();
        cat.stats.warnings = cat.warnings.len();
        cat
    }

    /// Upgrade node by section (case-insensitive).
    pub fn node(&self, section: &str) -> Option<&UpgradeSpec> {
        self.nodes.get(&section.trim().to_ascii_lowercase())
    }

    /// All upgrade nodes, sorted by section.
    pub fn nodes(&self) -> &BTreeMap<String, UpgradeSpec> {
        &self.nodes
    }

    /// Number of upgrade nodes.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the catalog has no upgrade nodes.
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Group elements (`elements = up_*`) by group section.
    pub fn group(&self, section: &str) -> Option<&[String]> {
        self.groups
            .get(&section.trim().to_ascii_lowercase())
            .map(Vec::as_slice)
    }

    /// All groups, sorted by section.
    pub fn groups(&self) -> &BTreeMap<String, Vec<String>> {
        &self.groups
    }

    /// Number of upgrade groups.
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    /// Technician availability table: the effect sections (`up_sect_*`) a
    /// technician can install, by table section name.
    pub fn info(&self, section: &str) -> Option<&[String]> {
        self.infos
            .get(&section.trim().to_ascii_lowercase())
            .map(Vec::as_slice)
    }

    /// All technician tables, sorted by section.
    pub fn infos(&self) -> &BTreeMap<String, Vec<String>> {
        &self.infos
    }

    /// Whether `node` belongs to one of `available_groups` (the node section
    /// is listed in a group's `elements`).
    pub fn node_in_groups(&self, node: &str, available_groups: &[String]) -> bool {
        let key = node.trim().to_ascii_lowercase();
        available_groups.iter().any(|group| {
            self.group(group)
                .map_or(false, |elements| elements.iter().any(|e| *e == key))
        })
    }

    /// Warnings collected while building the catalog.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Catalog counters.
    pub fn stats(&self) -> &UpgradeCatalogStats {
        &self.stats
    }
}

fn push_warning(warnings: &mut Vec<String>, message: String) {
    if warnings.len() < 64 {
        warnings.push(message);
    }
}
