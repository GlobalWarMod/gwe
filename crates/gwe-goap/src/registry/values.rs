//! Patchable [`gwe_registry::Value`] projections of the GOAP registry records
//! (see [`crate::registry`]).

use gwe_registry::Value;

use super::{GoapActionDef, GoapDomainDef, GoapEvaluatorDef, GoapGoalDef, GoapPlannerDef, WorldPropertyDef};

/// Project a domain descriptor to a patchable [`Value`] map (`name`,
/// `actions`, `goals`, `properties`, `source`).
pub fn domain_value(def: &GoapDomainDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("actions", Value::Int(def.actions as i64)),
        ("goals", Value::Int(def.goals as i64)),
        ("properties", Value::Int(def.properties as i64)),
        ("source", Value::Str(def.source.clone())),
    ])
}

/// Project an action descriptor to a patchable [`Value`] map (`name`,
/// `domain`, `id`, `cost`, `cost_kind`, `tags`, `preconditions`, `effects`).
pub fn action_value(def: &GoapActionDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("domain", Value::Str(def.domain.clone())),
        ("id", Value::Int(i64::from(def.id))),
        (
            "cost",
            def.cost
                .map(|c| Value::Float(f64::from(c)))
                .unwrap_or(Value::Null),
        ),
        ("cost_kind", Value::Str(cost_kind(def.cost.is_some()).to_string())),
        ("tags", Value::Int(i64::from(def.tags))),
        (
            "preconditions",
            Value::List(def.preconditions.iter().cloned().map(Value::Str).collect()),
        ),
        (
            "effects",
            Value::List(def.effects.iter().cloned().map(Value::Str).collect()),
        ),
    ])
}

/// Project a goal descriptor to a patchable [`Value`] map (`name`, `domain`,
/// `id`, `priority`, `priority_kind`, `interrupt`, `properties`).
pub fn goal_value(def: &GoapGoalDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("domain", Value::Str(def.domain.clone())),
        ("id", Value::Int(i64::from(def.id))),
        (
            "priority",
            def.priority
                .map(|p| Value::Float(f64::from(p)))
                .unwrap_or(Value::Null),
        ),
        (
            "priority_kind",
            Value::Str(cost_kind(def.priority.is_some()).to_string()),
        ),
        ("interrupt", Value::Bool(def.interrupt)),
        (
            "properties",
            Value::List(def.properties.iter().cloned().map(Value::Str).collect()),
        ),
    ])
}

/// Project an evaluator descriptor to a patchable [`Value`] map (`name`,
/// `domain`, `kind`).
pub fn evaluator_value(def: &GoapEvaluatorDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("domain", Value::Str(def.domain.clone())),
        ("kind", Value::Str(def.kind.name().to_string())),
    ])
}

/// Project a planner descriptor to a patchable [`Value`] map (`name`,
/// `max_expansions`, `max_depth`, `heuristic_weight`, `supports_batch`,
/// `time_sliced`).
pub fn planner_value(def: &GoapPlannerDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        (
            "max_expansions",
            Value::Int(i64::from(def.limits.max_expansions)),
        ),
        ("max_depth", Value::Int(i64::from(def.limits.max_depth))),
        (
            "heuristic_weight",
            Value::Float(f64::from(def.limits.heuristic_weight)),
        ),
        ("supports_batch", Value::Bool(def.supports_batch)),
        ("time_sliced", Value::Bool(def.time_sliced)),
    ])
}

/// Project a world property to a patchable [`Value`] map (`domain`, `name`,
/// `kind`, `index`).
pub fn property_value(def: &WorldPropertyDef) -> Value {
    Value::map([
        ("domain", Value::Str(def.domain.clone())),
        ("name", Value::Str(def.name.clone())),
        ("kind", Value::Str(def.kind.name().to_string())),
        ("index", Value::Int(i64::from(def.index))),
    ])
}

/// `static` / `dynamic` label of a cost or priority projection.
fn cost_kind(is_static: bool) -> &'static str {
    if is_static {
        "static"
    } else {
        "dynamic"
    }
}
