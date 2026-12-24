//! `gwe.items.*` — read-only item registry bindings.
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.items.list()` | array of item section names |
//! | `gwe.items.get(section)` | `{ section, name, weight, cost, kind, class, visual, weapon?, outfit? }` or `nil` |

use std::sync::Arc;

use gwe_items::{ItemDef, ItemRegistry};
use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;

use super::{array, native, table};

/// Shared read-only item registry (`Arc<ItemRegistry>`), created by the
/// application and handed to [`crate::LuaApiConfig::with_items`].
#[derive(Clone, Debug, Default)]
pub struct SharedItems {
    registry: Arc<ItemRegistry>,
}

impl SharedItems {
    /// Wraps a loaded registry.
    pub fn new(registry: ItemRegistry) -> Self {
        Self {
            registry: Arc::new(registry),
        }
    }

    /// Empty registry (`0` definitions).
    pub fn empty() -> Self {
        Self::default()
    }

    /// Underlying registry.
    pub fn registry(&self) -> &ItemRegistry {
        &self.registry
    }

    /// Whether the registry holds no definitions.
    pub fn is_empty(&self) -> bool {
        self.registry.is_empty()
    }

    /// Number of registered definitions.
    pub fn len(&self) -> usize {
        self.registry.len()
    }
}

fn opt_f32(value: Option<f32>) -> ScriptValue {
    match value {
        Some(v) => ScriptValue::Number(f64::from(v)),
        None => ScriptValue::Nil,
    }
}

fn opt_u32(value: Option<u32>) -> ScriptValue {
    match value {
        Some(v) => ScriptValue::Int(i64::from(v)),
        None => ScriptValue::Nil,
    }
}

fn def_table(def: &ItemDef) -> ScriptValue {
    let weapon = match &def.weapon {
        Some(w) => table(vec![
            ("hit_power", opt_f32(w.hit_power)),
            ("rpm", opt_f32(w.rpm)),
            ("mag_size", opt_u32(w.mag_size)),
            (
                "fire_modes",
                array(
                    w.fire_modes
                        .iter()
                        .map(|m| ScriptValue::Int(i64::from(*m)))
                        .collect(),
                ),
            ),
            (
                "ammo_class",
                array(
                    w.ammo_class
                        .iter()
                        .map(|a| ScriptValue::Str(a.clone()))
                        .collect(),
                ),
            ),
        ]),
        None => ScriptValue::Nil,
    };
    let outfit = match &def.outfit {
        Some(o) => table(vec![("max_weight", opt_f32(o.max_weight))]),
        None => ScriptValue::Nil,
    };
    table(vec![
        ("section", ScriptValue::Str(def.section.clone())),
        ("name", ScriptValue::Str(def.name_id.clone())),
        ("weight", ScriptValue::Number(f64::from(def.weight))),
        ("cost", ScriptValue::Int(def.cost)),
        ("kind", ScriptValue::Str(def.kind.as_str().to_owned())),
        ("class", ScriptValue::Str(def.class.clone())),
        (
            "visual",
            match &def.visual {
                Some(v) => ScriptValue::Str(v.clone()),
                None => ScriptValue::Nil,
            },
        ),
        ("weapon", weapon),
        ("outfit", outfit),
    ])
}

fn wrap<F>(host: &Arc<dyn ScriptHost>, name: &str, f: F) -> Result<(), LuaApiError>
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    let native: NativeFn = native(f);
    host.register_fn(name, native)?;
    Ok(())
}

pub(crate) fn register(
    host: &Arc<dyn ScriptHost>,
    items: &SharedItems,
) -> Result<(), LuaApiError> {
    let list_items = items.clone();
    wrap(host, "gwe.items.list", move |_args| {
        let sections = list_items
            .registry()
            .sections()
            .into_iter()
            .map(|s| ScriptValue::Str(s.to_owned()))
            .collect();
        Ok(array(sections))
    })?;

    let get_items = items.clone();
    wrap(host, "gwe.items.get", move |args| {
        let Some(ScriptValue::Str(section)) = args.first() else {
            return Err(ScriptError::native(
                "gwe.items.get: expected a string section",
            ));
        };
        match get_items.registry().get(section) {
            Some(def) => Ok(def_table(def)),
            None => Ok(ScriptValue::Nil),
        }
    })?;
    Ok(())
}
