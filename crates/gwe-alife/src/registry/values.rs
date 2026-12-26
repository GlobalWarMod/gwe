//! Patchable [`gwe_registry::Value`] projections of the ALife registry
//! records (see [`crate::registry`]).

use gwe_registry::Value;

use super::{
    JobProviderDef, JobTypeDef, SpawnSectionDef, StoryObjectDef, TerrainPurposeDef,
};
use crate::game_graph::GameLevel;
use crate::smart::SmartTerrainDef;
use crate::squad::SquadDef;

/// Project a smart terrain definition to a patchable [`Value`] map (`name`,
/// `level`, `max_population`, `squad_id`, `respawn_idle`, `respawn_radius`,
/// `exclusive_count`, `sections`, `has_config`, `position`).
pub fn terrain_value(def: &SmartTerrainDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("level", Value::Str(def.level.clone())),
        ("max_population", Value::Int(i64::from(def.max_population))),
        (
            "squad_id",
            def.squad_id
                .map(|id| Value::Int(i64::from(id)))
                .unwrap_or(Value::Null),
        ),
        (
            "respawn_idle",
            def.respawn_idle
                .map(|idle| Value::Int(i64::from(idle)))
                .unwrap_or(Value::Null),
        ),
        (
            "respawn_radius",
            def.respawn_radius
                .map(|radius| Value::Float(f64::from(radius)))
                .unwrap_or(Value::Null),
        ),
        ("exclusive_count", Value::Int(def.exclusive_count as i64)),
        ("sections", Value::Int(def.sections as i64)),
        ("has_config", Value::Bool(def.has_config())),
        (
            "position",
            match def.position {
                Some(position) => Value::List(
                    position
                        .iter()
                        .map(|v| Value::Float(f64::from(*v)))
                        .collect(),
                ),
                None => Value::Null,
            },
        ),
    ])
}

/// Project a squad template to a patchable [`Value`] map (`section`,
/// `faction`, `npc_count`, `npc_random_count`, `typical_members`,
/// `npc_in_squad`, `story_id`).
pub fn squad_value(def: &SquadDef) -> Value {
    Value::map([
        ("section", Value::Str(def.section.clone())),
        ("faction", Value::Str(def.faction.clone())),
        ("npc_count", Value::Int(def.npc.len() as i64)),
        ("npc_random_count", Value::Int(def.npc_random.len() as i64)),
        (
            "typical_members",
            Value::Int(i64::from(def.typical_members())),
        ),
        (
            "npc_in_squad",
            match def.npc_in_squad {
                Some((min, max)) => Value::List(vec![
                    Value::Int(i64::from(min)),
                    Value::Int(i64::from(max)),
                ]),
                None => Value::Null,
            },
        ),
        (
            "story_id",
            def.story_id.clone().map(Value::Str).unwrap_or(Value::Null),
        ),
    ])
}

/// Project a job type to a patchable [`Value`] map (`name`, `index`,
/// `dwell_factor`).
pub fn job_value(def: &JobTypeDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("index", Value::Int(def.index as i64)),
        ("dwell_factor", Value::Float(f64::from(def.dwell_factor))),
    ])
}

/// Project a job provider to a patchable [`Value`] map (`name`, `purposes`,
/// `deterministic`, `source`).
pub fn job_provider_value(def: &JobProviderDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        (
            "purposes",
            Value::List(def.purposes.iter().cloned().map(Value::Str).collect()),
        ),
        ("deterministic", Value::Bool(def.deterministic)),
        ("source", Value::Str(def.source.clone())),
    ])
}

/// Project a story object to a patchable [`Value`] map (`story_id`, `section`,
/// `kind`).
pub fn story_object_value(def: &StoryObjectDef) -> Value {
    Value::map([
        ("story_id", Value::Str(def.story_id.clone())),
        ("section", Value::Str(def.section.clone())),
        ("kind", Value::Str(def.kind.name().to_string())),
    ])
}

/// Project a spawn section to a patchable [`Value`] map (`section`, `kind`).
pub fn spawn_section_value(def: &SpawnSectionDef) -> Value {
    Value::map([
        ("section", Value::Str(def.section.clone())),
        ("kind", Value::Str(def.kind.name().to_string())),
    ])
}

/// Project a terrain purpose to a patchable [`Value`] map (`name`, `index`).
pub fn purpose_value(def: &TerrainPurposeDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("index", Value::Int(def.index as i64)),
    ])
}

/// Project a game graph level to a patchable [`Value`] map (`id`, `name`,
/// `section`, `offset`).
pub fn level_value(level: &GameLevel) -> Value {
    Value::map([
        ("id", Value::Int(i64::from(level.id))),
        ("name", Value::Str(level.name.clone())),
        ("section", Value::Str(level.section.clone())),
        (
            "offset",
            Value::List(
                level
                    .offset
                    .iter()
                    .map(|v| Value::Float(f64::from(*v)))
                    .collect(),
            ),
        ),
    ])
}
