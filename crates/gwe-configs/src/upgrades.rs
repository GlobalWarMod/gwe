//! Item upgrade view (`configs/misc/outfit_upgrades/**` and the weapon
//! upgrade files pulled in by `weapons/weapon_upgrades.ltx`, plus mechanic
//! availability tables in `configs/misc/upgrade_infos/**`).
//!
//! Real upgrade format (identical for outfits and weapons):
//!
//! * `[up_gr_*]` — upgrade **group**: `elements = up_<node>[, ...]`; outfit /
//!   weapon sections list the groups they support in `upgrades = up_gr_...`;
//! * `[up_*]` (neither `up_gr_` nor `up_sect_`) — upgrade **node**:
//!   `scheme_index`, `known`, `effects = up_gr_*` (the group that becomes
//!   available), `section = up_sect_*` (the stat effect applied on install),
//!   `property`, `precondition_*`, `effect_*`, `prereq_*` functors and
//!   `name`/`description`/`icon` localization ids;
//! * `[up_sect_*]` — **effect**: `cost`, `value` (percentage) and the stat
//!   deltas (`fire_wound_protection`, `inv_weight`, `cam_dispersion`, ...);
//! * `misc/upgrade_infos/<tech>_upgr.ltx` — one section per technician whose
//!   keys are the `up_sect_*` sections the technician can install and whose
//!   values are the X-Ray script conditions (`{+tier} true, false %=...%`).

use std::collections::BTreeMap;

use crate::raw::{
    lookup, lookup_owned, parse_bool, parse_f32, parse_i32, parse_list, resolve_items, SectionMap,
};

/// One upgrade node (`[up_*]`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpgradeDef {
    /// Section name (lower-case), e.g. `up_firsta_stalker_outfit`.
    pub section: String,
    /// `section` key: the `up_sect_*` effect applied when the upgrade is
    /// installed.
    pub target: Option<String>,
    /// `effects` key: `up_gr_*` groups unlocked by this upgrade.
    pub effects: Vec<String>,
    /// `scheme_index` (`column, row` in the upgrade tree UI).
    pub scheme_index: Option<(i32, i32)>,
    /// `known` flag (whether the upgrade is visible from the start).
    pub known: Option<bool>,
    /// `property` classification (`prop_armor`, `prop_reliability`, ...).
    pub property: Option<String>,
    /// `name` localization id.
    pub name_id: Option<String>,
    /// `description` localization id.
    pub description_id: Option<String>,
    /// `icon` UI texture id.
    pub icon: Option<String>,
    /// `precondition_functor` script function.
    pub precondition_functor: Option<String>,
    /// `precondition_parameter` script parameter.
    pub precondition_parameter: Option<String>,
    /// `effect_functor` script function.
    pub effect_functor: Option<String>,
    /// `effect_parameter` script parameter.
    pub effect_parameter: Option<String>,
    /// `prereq_functor` script function.
    pub prereq_functor: Option<String>,
    /// `prereq_tooltip_functor` script function.
    pub prereq_tooltip_functor: Option<String>,
    /// `prereq_params` script parameter.
    pub prereq_params: Option<String>,
}

/// One upgrade group (`[up_gr_*]`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpgradeGroupDef {
    /// Section name (lower-case).
    pub section: String,
    /// `elements` list: upgrade node sections in the group.
    pub elements: Vec<String>,
}

/// One upgrade effect section (`[up_sect_*]`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpgradeEffectDef {
    /// Section name (lower-case).
    pub section: String,
    /// `cost` in roubles.
    pub cost: Option<i32>,
    /// `value` percentage (can be negative).
    pub value: Option<f32>,
    /// Remaining `key = value` stat deltas, sorted by key.
    pub stats: Vec<(String, String)>,
}

/// One entry of a technician availability table.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpgradeAvailability {
    /// `up_sect_*` upgrade effect section name.
    pub upgrade: String,
    /// Raw script condition (`{+tier} true, false %=upgrade_hint(...)%`).
    pub condition: String,
}

/// Technician availability table (`misc/upgrade_infos/*.ltx`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UpgradeInfoDef {
    /// Section name (lower-case), e.g. `jup_b217_stalker_tech_upgr`.
    pub section: String,
    /// Path of the file relative to `configs/`.
    pub file: String,
    /// Available upgrades with their conditions.
    pub entries: Vec<UpgradeAvailability>,
}

fn parse_pair_i32(raw: &str) -> Option<(i32, i32)> {
    let mut parts = raw.split(',');
    let first = parse_i32(parts.next()?)?;
    let second = parts.next().and_then(parse_i32).unwrap_or(0);
    Some((first, second))
}

/// Builds upgrade nodes, groups and effects from the global section map
/// (covers both outfit and weapon upgrades).
pub(crate) fn build_upgrades(
    sections: &SectionMap,
) -> (
    BTreeMap<String, UpgradeDef>,
    BTreeMap<String, UpgradeGroupDef>,
    BTreeMap<String, UpgradeEffectDef>,
) {
    let mut nodes = BTreeMap::new();
    let mut groups = BTreeMap::new();
    let mut effects = BTreeMap::new();
    for name in sections.keys() {
        if name.starts_with("up_gr_") {
            let elements = lookup(sections, name, "elements")
                .map(parse_list)
                .unwrap_or_default();
            groups.insert(
                name.clone(),
                UpgradeGroupDef {
                    section: name.clone(),
                    elements,
                },
            );
        } else if name.starts_with("up_sect_") {
            let resolved = resolve_items(sections, name);
            let mut stats = Vec::new();
            for (k, v) in resolved {
                if k == "cost" || k == "value" {
                    continue;
                }
                let value = crate::raw::clean_value(&v);
                if value.is_empty() {
                    continue;
                }
                stats.push((k, value.to_owned()));
            }
            effects.insert(
                name.clone(),
                UpgradeEffectDef {
                    section: name.clone(),
                    cost: lookup(sections, name, "cost").and_then(parse_i32),
                    value: lookup(sections, name, "value").and_then(parse_f32),
                    stats,
                },
            );
        } else if name.starts_with("up_") {
            let scheme_index = lookup(sections, name, "scheme_index").and_then(parse_pair_i32);
            let effects_list = lookup(sections, name, "effects")
                .map(parse_list)
                .unwrap_or_default();
            nodes.insert(
                name.clone(),
                UpgradeDef {
                    section: name.clone(),
                    target: lookup_owned(sections, name, "section"),
                    effects: effects_list,
                    scheme_index,
                    known: lookup(sections, name, "known").and_then(parse_bool),
                    property: lookup_owned(sections, name, "property"),
                    name_id: lookup_owned(sections, name, "name"),
                    description_id: lookup_owned(sections, name, "description"),
                    icon: lookup_owned(sections, name, "icon"),
                    precondition_functor: lookup_owned(sections, name, "precondition_functor"),
                    precondition_parameter: lookup_owned(sections, name, "precondition_parameter"),
                    effect_functor: lookup_owned(sections, name, "effect_functor"),
                    effect_parameter: lookup_owned(sections, name, "effect_parameter"),
                    prereq_functor: lookup_owned(sections, name, "prereq_functor"),
                    prereq_tooltip_functor: lookup_owned(sections, name, "prereq_tooltip_functor"),
                    prereq_params: lookup_owned(sections, name, "prereq_params"),
                },
            );
        }
    }
    (nodes, groups, effects)
}

/// Builds technician availability tables from the section names found in
/// `misc/upgrade_infos/`.
pub(crate) fn build_upgrade_infos(
    sections: &SectionMap,
    names: &[(String, String)],
) -> BTreeMap<String, UpgradeInfoDef> {
    let mut out = BTreeMap::new();
    for (name, file) in names {
        if out.contains_key(name) {
            continue;
        }
        let resolved = resolve_items(sections, name);
        let entries = resolved
            .into_iter()
            .filter_map(|(key, value)| {
                if !key.starts_with("up_sect_") {
                    return None;
                }
                let condition = crate::raw::clean_value(&value);
                if condition.is_empty() {
                    return None;
                }
                Some(UpgradeAvailability {
                    upgrade: key,
                    condition: condition.to_owned(),
                })
            })
            .collect();
        out.insert(
            name.clone(),
            UpgradeInfoDef {
                section: name.clone(),
                file: file.clone(),
                entries,
            },
        );
    }
    out
}
