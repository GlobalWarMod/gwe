//! World property tables of the built-in GOAP domains (see
//! [`crate::registry`]).

use super::WorldPropertyKind;

/// Property table entry: `(name, kind, index)` of a domain constant.
pub type PropertyEntry = (&'static str, WorldPropertyKind, u32);

/// Facts and numeric variables of the `npc` domain (`sim::npc::F_*`/`N_*`).
pub(super) const NPC_PROPERTIES: [PropertyEntry; 11] = [
    ("has_point", WorldPropertyKind::Fact, 0),
    ("at_point", WorldPropertyKind::Fact, 1),
    ("low_hp", WorldPropertyKind::Fact, 2),
    ("alert", WorldPropertyKind::Fact, 3),
    ("in_combat", WorldPropertyKind::Fact, 4),
    ("enemy_dead", WorldPropertyKind::Fact, 5),
    ("out_of_range", WorldPropertyKind::Fact, 6),
    ("hp", WorldPropertyKind::Number, 0),
    ("dist", WorldPropertyKind::Number, 1),
    ("ammo", WorldPropertyKind::Number, 2),
    ("enemy_hp", WorldPropertyKind::Number, 3),
];

/// Facts and numeric variables of the `synthetic` domain
/// (`demo::synthetic::F_*`/`N_*`).
pub(super) const SYNTHETIC_PROPERTIES: [PropertyEntry; 22] = [
    ("start", WorldPropertyKind::Fact, 0),
    ("corridor", WorldPropertyKind::Fact, 1),
    ("lab", WorldPropertyKind::Fact, 2),
    ("armory", WorldPropertyKind::Fact, 3),
    ("exit", WorldPropertyKind::Fact, 4),
    ("door_open", WorldPropertyKind::Fact, 5),
    ("has_key", WorldPropertyKind::Fact, 6),
    ("has_keycard", WorldPropertyKind::Fact, 7),
    ("has_tool", WorldPropertyKind::Fact, 8),
    ("armor_taken", WorldPropertyKind::Fact, 9),
    ("armor_on", WorldPropertyKind::Fact, 10),
    ("ammo_taken", WorldPropertyKind::Fact, 11),
    ("medkit_taken", WorldPropertyKind::Fact, 12),
    ("generator_on", WorldPropertyKind::Fact, 13),
    ("lights_on", WorldPropertyKind::Fact, 14),
    ("terminal_hacked", WorldPropertyKind::Fact, 15),
    ("gun_loaded", WorldPropertyKind::Fact, 16),
    ("exit_gate_open", WorldPropertyKind::Fact, 17),
    ("hp", WorldPropertyKind::Number, 0),
    ("ammo", WorldPropertyKind::Number, 1),
    ("energy", WorldPropertyKind::Number, 2),
    ("medkits", WorldPropertyKind::Number, 3),
];

/// Facts and numeric variables of the `stalker` domain
/// (`demo::stalker::F_*`/`N_*`).
pub(super) const STALKER_PROPERTIES: [PropertyEntry; 10] = [
    ("has_target", WorldPropertyKind::Fact, 0),
    ("in_combat", WorldPropertyKind::Fact, 1),
    ("in_cover", WorldPropertyKind::Fact, 2),
    ("enemy_dead", WorldPropertyKind::Fact, 3),
    ("at_point", WorldPropertyKind::Fact, 4),
    ("patrol_done", WorldPropertyKind::Fact, 5),
    ("hp", WorldPropertyKind::Number, 0),
    ("ammo", WorldPropertyKind::Number, 1),
    ("enemy_hp", WorldPropertyKind::Number, 2),
    ("medkits", WorldPropertyKind::Number, 3),
];

/// Registry key of a record of a domain: `<domain>.<name>`.
pub(super) fn property_key(domain: &str, name: &str) -> String {
    format!("{domain}.{name}")
}

/// Name of a property from the table, falling back to `fact_<i>`/`num_<i>` for
/// indices without a documented constant.
pub(super) fn property_name(table: &[PropertyEntry], kind: WorldPropertyKind, index: u32) -> String {
    table
        .iter()
        .find(|(_, k, i)| *k == kind && *i == index)
        .map(|(name, _, _)| (*name).to_string())
        .unwrap_or_else(|| match kind {
            WorldPropertyKind::Fact => format!("fact_{index}"),
            WorldPropertyKind::Number => format!("num_{index}"),
        })
}
