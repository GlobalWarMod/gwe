//! Zone / anomaly configuration view (`configs/zones/*.ltx`).
//!
//! Real zone sections carry an X-Ray zone class in `class` (`ZS_MBALD`,
//! `ZS_BFUZZ`, `ZS_RADIO`, `Z_CFIRE`, ...), the trigger radius in
//! `effective_radius`, the anomaly kind in `ef_anomaly_type`, the hit weapon
//! type in `ef_weapon_type`, the hit kind in `hit_type`, an optional `visual`
//! and the script hook in `script_binding`. Abstract base sections such as
//! `[zone_base]` have no `class` and are skipped.

use std::collections::BTreeMap;

use crate::raw::{lookup, lookup_owned, parse_f32, parse_u32, SectionMap};

/// One zone definition.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ZoneDef {
    /// Section name (lower-case).
    pub section: String,
    /// Resolved zone class token (`ZS_MBALD`, `ZS_BFUZZ`, ...).
    pub class: String,
    /// `effective_radius` (fallback `radius`), in metres.
    pub radius: Option<f32>,
    /// Resolved `visual` (zone scene / particles), when present.
    pub visual: Option<String>,
    /// Resolved `script_binding` (fallback `script`).
    pub script: Option<String>,
    /// `ef_anomaly_type` (anomaly evaluator type id).
    pub anomaly_type: Option<u32>,
    /// `ef_weapon_type` (damage evaluator type id).
    pub weapon_type: Option<u32>,
    /// `hit_type` (e.g. `explosion`), when present.
    pub hit_type: Option<String>,
}

/// Builds zone definitions from the section names found in `zones/**`.
pub(crate) fn build_zones(
    sections: &SectionMap,
    candidates: &[String],
) -> BTreeMap<String, ZoneDef> {
    let mut out = BTreeMap::new();
    for name in candidates {
        if out.contains_key(name) {
            continue;
        }
        let Some(class) = lookup_owned(sections, name, "class") else {
            continue;
        };
        let radius = lookup(sections, name, "effective_radius")
            .and_then(parse_f32)
            .or_else(|| lookup(sections, name, "radius").and_then(parse_f32));
        let script = lookup_owned(sections, name, "script_binding")
            .or_else(|| lookup_owned(sections, name, "script"));
        let def = ZoneDef {
            section: name.clone(),
            class,
            radius,
            visual: lookup_owned(sections, name, "visual"),
            script,
            anomaly_type: lookup(sections, name, "ef_anomaly_type").and_then(parse_u32),
            weapon_type: lookup(sections, name, "ef_weapon_type").and_then(parse_u32),
            hit_type: lookup_owned(sections, name, "hit_type"),
        };
        out.insert(name.clone(), def);
    }
    out
}
