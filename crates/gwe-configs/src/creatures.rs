//! Creature (actor / stalker / mutant) configuration view.
//!
//! Real configs (`configs/creatures/m_*.ltx`, `actor.ltx`, ...) use X-Ray
//! object classes in `class` (`SM_BOARW`, `SM_STALKER`-like `AI_STL_S`,
//! `S_ACTOR`, `AI_TRD_S`, ...), the model in `visual`, the script binding in
//! `script_binding` and the simulator rank in `spec_rank`.
//! Spawn variants (`creatures/spawn_sections_*.ltx`) and faction relations
//! (`creatures/relations/*.ltx`) are not creature definitions and are skipped
//! as candidates (they stay available through the raw section index).

use std::collections::BTreeMap;

use crate::raw::{lookup_owned, SectionMap};

/// One creature definition (a section from a `creatures/` template file that
/// resolves to an object `class`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CreatureDef {
    /// Section name (lower-case).
    pub section: String,
    /// Resolved `class` token (`SM_BOARW`, `AI_STL_S`, `S_ACTOR`, ...).
    pub class: String,
    /// Resolved `visual` model path, as written in the config.
    pub visual: Option<String>,
    /// Resolved script binding (`script_binding`, fallback `script`).
    pub script: Option<String>,
    /// Value of the `spec_rank` key (`weak`, `normal`, `strong`, ...), the only
    /// `spec_*` key used by the creature configs.
    pub spec: Option<String>,
    /// Resolved `community` key (faction, for NPC definitions).
    pub community: Option<String>,
    /// Resolved `immunities_sect` / protection section reference, when present.
    pub immunities_sect: Option<String>,
    /// Resolved `$spawn` editor spawn name, when present.
    pub spawn: Option<String>,
}

/// Builds creature definitions from `candidates` (section names found in the
/// `creatures/` template files). Sections without a resolved `class` are
/// skipped (auxiliary sections such as `*_vision_free`, `*_damage`, ...).
pub(crate) fn build_creatures(
    sections: &SectionMap,
    candidates: &[String],
) -> BTreeMap<String, CreatureDef> {
    let mut out = BTreeMap::new();
    for name in candidates {
        if out.contains_key(name) {
            continue;
        }
        let Some(class) = lookup_owned(sections, name, "class") else {
            continue;
        };
        let script = lookup_owned(sections, name, "script_binding")
            .or_else(|| lookup_owned(sections, name, "script"));
        let def = CreatureDef {
            section: name.clone(),
            class,
            visual: lookup_owned(sections, name, "visual"),
            script,
            spec: lookup_owned(sections, name, "spec_rank"),
            community: lookup_owned(sections, name, "community"),
            immunities_sect: lookup_owned(sections, name, "immunities_sect"),
            spawn: lookup_owned(sections, name, "$spawn"),
        };
        out.insert(name.clone(), def);
    }
    out
}
