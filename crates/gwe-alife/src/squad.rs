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
//! `npc_in_squad` gives the squad size: either a single number (`n`) or an
//! ordered `min, max` pair (`min <= max`).
//!
//! # Plan 78/D3
//!
//! * `npc_in_squad` tokens are parsed **before** any filtering: a missing key
//!   is "no size range" ([`SquadDef::npc_in_squad`] is `None` and
//!   [`SquadDef::npc_in_squad_error`] is `None`), a malformed value is a
//!   diagnosable error (`npc_in_squad` is `None`, `npc_in_squad_error` holds
//!   the reason and a grouped warning is recorded). Values such as
//!   `3,error,9`, `9,1,7` and `-1` are rejected instead of being read as
//!   `3..9`, a `9..1` estimate or `None` + `1`.
//! * The base section `online_offline_group` is defined in
//!   `configs/misc/m_online_offline_group.ltx`, which `system.ltx` includes
//!   right before `squad_descr.ltx`; those parent definitions are collected
//!   separately ([`SQUAD_PARENT_DOCS`]) so templates no longer report a
//!   missing base section that exists in the proper document set.
//! * Repeated parse warnings are grouped ([`SquadWarningGroup`]) with an
//!   occurrence counter and a few examples instead of a flat list of one
//!   message per template.
//!
//! The templates are data for the offline squad model (factions, member
//! counts); the scripted spawn logic itself is not executed.

use std::collections::{BTreeMap, BTreeSet};

use gwe_assets::{AssetRoot, LtxDocument};

use crate::error::AlifeResult;

/// Virtual path of the root squad description document.
pub const SQUAD_DESCR_PATH: &str = "configs/misc/squad_descr.ltx";

/// Documents with the base sections the squad templates inherit from
/// (`system.ltx` includes `m_online_offline_group.ltx` right before
/// `squad_descr.ltx`). Missing helper documents are ignored.
pub const SQUAD_PARENT_DOCS: &[&str] = &["configs/misc/m_online_offline_group.ltx"];

/// Upper bound accepted for a squad size (`npc_in_squad`): the real GW
/// content stays within `1..=11`; larger values are treated as a data error.
pub const MAX_NPC_IN_SQUAD: u32 = 64;

/// How many example sections are kept per [`SquadWarningGroup`].
pub const MAX_WARNING_EXAMPLES: usize = 4;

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
    /// Squad size bounds (`npc_in_squad = n` or `min, max`); `None` when the
    /// key is absent **or** malformed (see [`SquadDef::npc_in_squad_error`]).
    pub npc_in_squad: Option<(u32, u32)>,
    /// Why `npc_in_squad` was rejected when the key is present with a
    /// malformed value (`None` when the key is absent or valid).
    pub npc_in_squad_error: Option<String>,
    /// `story_id` when present.
    pub story_id: Option<String>,
}

impl SquadDef {
    /// Whether the template's size data is usable: no malformed
    /// `npc_in_squad` (the key may still be absent).
    pub fn has_valid_size(&self) -> bool {
        self.npc_in_squad_error.is_none()
    }

    /// Best-effort member count of the template: the `npc` list length when
    /// present, otherwise the upper bound of `npc_in_squad`, otherwise the
    /// size of the `npc_random` pool, at least 1.
    ///
    /// Not a purchasing recipe: a template with
    /// [`SquadDef::npc_in_squad_error`] or without any roster must not be
    /// used to reserve money or slots (plan 78/D3).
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

/// Repeated parse warning: the message kind, its counter and a few examples.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquadWarningGroup {
    /// Normalised warning text (section names replaced by their kind).
    pub message: String,
    /// Number of occurrences.
    pub count: usize,
    /// Up to [`MAX_WARNING_EXAMPLES`] example sections / values.
    pub examples: Vec<String>,
}

impl SquadWarningGroup {
    /// One-line summary: `message xCOUNT (examples: a, b, c)`.
    pub fn summary(&self) -> String {
        if self.examples.is_empty() {
            format!("{} x{}", self.message, self.count)
        } else {
            format!(
                "{} x{} (examples: {})",
                self.message,
                self.count,
                self.examples.join(", ")
            )
        }
    }
}

/// Loaded squad templates.
#[derive(Debug, Clone, Default)]
pub struct SquadDefs {
    /// Templates in document order.
    pub defs: Vec<SquadDef>,
    /// Distinct faction names in ascending order.
    pub factions: Vec<String>,
    /// Grouped parse warnings as one-line summaries (see
    /// [`SquadDefs::warning_groups`] for the structured form).
    pub warnings: Vec<String>,
    /// Grouped parse warnings with counters and examples.
    pub warning_groups: Vec<SquadWarningGroup>,
    /// Base section names available from [`SQUAD_PARENT_DOCS`] (e.g.
    /// `online_offline_group`).
    pub parent_bases: Vec<String>,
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

    /// Templates whose `npc_in_squad` was rejected.
    pub fn invalid_size_templates(&self) -> impl Iterator<Item = &SquadDef> {
        self.defs
            .iter()
            .filter(|d| d.npc_in_squad_error.is_some())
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

/// Parses an `npc_in_squad` value: one size (`n`) or an ordered pair
/// (`min, max`, `min <= max`), each within `1..=`[`MAX_NPC_IN_SQUAD`].
///
/// All comma-separated tokens are examined (nothing is filtered out):
/// * `3, error, 9` — 3 tokens;
/// * `9, 1, 7` — 3 tokens;
/// * `-1` — out of `1..=64`;
/// * `9, 1` — `min` above `max`.
pub fn parse_npc_in_squad(raw: &str) -> Result<(u32, u32), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty value".to_owned());
    }
    let tokens: Vec<&str> = trimmed.split(',').map(str::trim).collect();
    if tokens.len() > 2 {
        return Err(format!(
            "expected one size or a min,max pair, got {} tokens",
            tokens.len()
        ));
    }
    fn size(tok: &str, role: &str) -> Result<u32, String> {
        if tok.is_empty() {
            return Err(format!("empty {role} token"));
        }
        let value: i64 = tok
            .parse()
            .map_err(|_| format!("non-integer {role} token '{tok}'"))?;
        if value < 1 || value > i64::from(MAX_NPC_IN_SQUAD) {
            return Err(format!(
                "{role} {value} is outside 1..={MAX_NPC_IN_SQUAD}"
            ));
        }
        Ok(value as u32)
    }
    match tokens.as_slice() {
        [one] => {
            let n = size(one, "size")?;
            Ok((n, n))
        }
        [min, max] => {
            let lo = size(min, "min")?;
            let hi = size(max, "max")?;
            if lo > hi {
                return Err(format!("min {lo} exceeds max {hi}"));
            }
            Ok((lo, hi))
        }
        _ => unreachable!("token count checked above"),
    }
}

/// Splits the parser's `section [<s>]: unknown base section [<b>]` warning.
fn unknown_base_of(warning: &str) -> Option<(&str, &str)> {
    let rest = warning.strip_prefix("section [")?;
    let marker = "]: unknown base section [";
    let end = rest.find(marker)?;
    let section = &rest[..end];
    let base = rest[end + marker.len()..].strip_suffix(']')?;
    Some((section, base))
}

/// Splits the parser's `duplicate section [<s>] (merged)` warning.
fn duplicate_section_of(warning: &str) -> Option<&str> {
    warning
        .strip_prefix("duplicate section [")?
        .strip_suffix("] (merged)")
}

struct WarningAcc {
    groups: BTreeMap<String, SquadWarningGroup>,
}

impl WarningAcc {
    fn new() -> Self {
        Self {
            groups: BTreeMap::new(),
        }
    }

    fn add(&mut self, message: String, example: Option<String>) {
        let group = self.groups.entry(message.clone()).or_insert_with(|| {
            SquadWarningGroup {
                message,
                count: 0,
                examples: Vec::new(),
            }
        });
        group.count += 1;
        if let Some(example) = example {
            if !group.examples.contains(&example) && group.examples.len() < MAX_WARNING_EXAMPLES
            {
                group.examples.push(example);
            }
        }
    }

    fn finish(self) -> Vec<SquadWarningGroup> {
        self.groups.into_values().collect()
    }
}

/// Load `configs/misc/squad_descr.ltx` with all its includes from the asset
/// root.
pub fn load_squad_defs(root: &AssetRoot) -> AlifeResult<SquadDefs> {
    let doc = LtxDocument::load(root, SQUAD_DESCR_PATH)?;

    // Base sections from the proper companion documents (`online_offline_group`
    // lives in `m_online_offline_group.ltx`).
    let mut parent_bases: BTreeSet<String> = BTreeSet::new();
    for path in SQUAD_PARENT_DOCS {
        if let Ok(parent) = LtxDocument::load(root, path) {
            for section in parent.sections() {
                parent_bases.insert(section.name.clone());
            }
        }
    }

    let mut warnings = WarningAcc::new();
    for warning in doc.warnings() {
        if let Some((section, base)) = unknown_base_of(warning) {
            if parent_bases.contains(base) {
                // Available in the proper parent documents: not a warning.
                continue;
            }
            warnings.add(
                format!("section [?]: unknown base section [{base}]"),
                Some(section.to_owned()),
            );
        } else if let Some(section) = duplicate_section_of(warning) {
            warnings.add(
                "duplicate section (merged)".to_owned(),
                Some(section.to_owned()),
            );
        } else {
            warnings.add(warning.clone(), None);
        }
    }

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
        let npc_random = section
            .get("npc_random")
            .map(split_list)
            .unwrap_or_default();
        let (npc_in_squad, npc_in_squad_error) = match section.get("npc_in_squad") {
            None => (None, None),
            Some(raw) => match parse_npc_in_squad(raw) {
                Ok(range) => (Some(range), None),
                Err(reason) => {
                    warnings.add(
                        format!("npc_in_squad: {reason}"),
                        Some(format!("{}=\"{}\"", section.name, raw.trim())),
                    );
                    (None, Some(reason))
                }
            },
        };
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
            npc_in_squad_error,
            story_id,
        });
    }
    let warning_groups = warnings.finish();
    let summaries = warning_groups.iter().map(|g| g.summary()).collect();
    Ok(SquadDefs {
        defs,
        factions: factions.into_iter().collect(),
        warnings: summaries,
        warning_groups,
        parent_bases: parent_bases.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::parse_npc_in_squad;

    #[test]
    fn npc_in_squad_accepts_single_size_and_ordered_pair() {
        assert_eq!(parse_npc_in_squad("3"), Ok((3, 3)));
        assert_eq!(parse_npc_in_squad(" 3, 5 "), Ok((3, 5)));
        assert_eq!(parse_npc_in_squad("1,1"), Ok((1, 1)));
        assert_eq!(parse_npc_in_squad("64"), Ok((64, 64)));
    }

    #[test]
    fn npc_in_squad_rejects_malformed_tokens_before_filtering() {
        assert!(parse_npc_in_squad("3,error,9").is_err());
        assert!(parse_npc_in_squad("9,1,7").is_err());
        assert!(parse_npc_in_squad("-1").is_err());
        assert!(parse_npc_in_squad("9,1").is_err());
        assert!(parse_npc_in_squad("0").is_err());
        assert!(parse_npc_in_squad("65").is_err());
        assert!(parse_npc_in_squad("1.5").is_err());
        assert!(parse_npc_in_squad("").is_err());
        assert!(parse_npc_in_squad("1,").is_err());
        assert!(parse_npc_in_squad("a").is_err());
    }
}
