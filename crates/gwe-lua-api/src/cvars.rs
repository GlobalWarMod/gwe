//! Lua cvars layer (`gwe.cvars.*`, plan 40 §1).
//!
//! [`SharedCVars`] (`Arc<Mutex<CVars>>` from `gwe-core`) is the one live cvar
//! registry shared between the application's console / renderer and this Lua
//! layer: [`LuaApiConfig::cvars`](crate::LuaApiConfig::cvars) accepts the
//! host's handle (`with_cvars`), so `gwe.cvars.set("r_exposure", 1.5)` from a
//! mod changes the value the console, the renderer and the save file see.
//!
//! | Lua | Meaning |
//! |---|---|
//! | `gwe.cvars.get(name)` | value string, or `nil, err` for an unknown name |
//! | `gwe.cvars.set(name, value)` | `true`, or `nil, err` (unknown name / bad value) |
//! | `gwe.cvars.list([filter])` | array `{ name, value, default, kind, help, archive, cheat, runtime, hidden }` |
//! | `gwe.cvars.reset([name])` | reset one cvar or `"all"` (`nil` / `"all"` = every cvar) → `true` or `nil, err` |
//!
//! Native functions (`gwe.cvars._get` / `_set` / `_list` / `_reset`) return
//! plain tables; the prelude wraps them into the documented `nil, err` shapes.
//! Bad arguments never panic (a Lua error / `nil, err` is returned).

use std::sync::{Arc, MutexGuard};

use gwe_core::{CVars, SharedCVars};
use gwe_script::{NativeFn, ScriptError, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;

/// Public Lua surface of the `gwe.cvars.*` layer (evaluated once when the VM
/// opens, after the native `gwe.cvars._*` functions are registered).
pub(crate) const CVARS_PRELUDE: &str = r#"
gwe = gwe or {}
gwe.cvars = gwe.cvars or {}

local cvars = gwe.cvars

function cvars.get(name)
    if type(name) ~= "string" then
        return nil, "gwe.cvars.get: name must be a string"
    end
    local res = cvars._get(name)
    if type(res) == "table" and res.ok then
        return res.value
    end
    return nil, (type(res) == "table" and res.err) or ("unknown cvar '" .. name .. "'")
end

function cvars.set(name, value)
    if type(name) ~= "string" then
        return nil, "gwe.cvars.set: name must be a string"
    end
    if value == nil then
        return nil, "gwe.cvars.set: value is required"
    end
    local res = cvars._set(name, value)
    if type(res) == "table" and res.ok then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.cvars.set failed"
end

function cvars.list(filter)
    return cvars._list(filter)
end

function cvars.reset(name)
    if name == nil then
        name = "all"
    end
    if type(name) ~= "string" then
        return nil, "gwe.cvars.reset: name must be a string"
    end
    local res = cvars._reset(name)
    if type(res) == "table" and res.ok then
        return true
    end
    return nil, (type(res) == "table" and res.err) or "gwe.cvars.reset failed"
end
"#;

fn lock(cvars: &SharedCVars) -> MutexGuard<'_, CVars> {
    cvars.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn table(entries: Vec<(&str, ScriptValue)>) -> ScriptValue {
    ScriptValue::Table(
        entries
            .into_iter()
            .map(|(key, value)| (ScriptValue::Str(key.to_owned()), value))
            .collect(),
    )
}

fn failure(message: impl Into<String>) -> ScriptValue {
    table(vec![
        ("ok", ScriptValue::Bool(false)),
        ("err", ScriptValue::Str(message.into())),
    ])
}

/// Registers every `gwe.cvars.*` native function on the VM.
pub(crate) fn register_natives(
    host: &Arc<dyn ScriptHost>,
    cvars: &SharedCVars,
) -> Result<(), LuaApiError> {
    macro_rules! reg {
        ($name:literal, $func:ident) => {{
            let shared = cvars.clone();
            host.register_fn($name, native(move |args| $func(&shared, args)))?;
        }};
    }
    reg!("gwe.cvars._get", get);
    reg!("gwe.cvars._set", set);
    reg!("gwe.cvars._list", list);
    reg!("gwe.cvars._reset", reset);
    Ok(())
}

fn name_arg(args: &[ScriptValue], what: &str) -> ScriptResult<String> {
    args.first()
        .and_then(ScriptValue::as_str)
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ScriptError::native(format!("gwe.cvars.{what}: expected a cvar name")))
}

/// Value argument: strings pass through, scalars are stringified (`1.5`,
/// `true` → `"1"`).
fn value_arg(args: &[ScriptValue]) -> ScriptResult<String> {
    match args.get(1) {
        Some(ScriptValue::Str(text)) => Ok(text.clone()),
        Some(ScriptValue::Int(value)) => Ok(value.to_string()),
        Some(ScriptValue::Number(value)) => Ok(value.to_string()),
        Some(ScriptValue::Bool(value)) => Ok(if *value { "1" } else { "0" }.to_owned()),
        Some(other) => Err(ScriptError::native(format!(
            "gwe.cvars.set: value must be a string or a number, got {}",
            other.type_name()
        ))),
        None => Err(ScriptError::native("gwe.cvars.set: value is required")),
    }
}

fn get(cvars: &SharedCVars, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = name_arg(args, "get")?;
    let registry = lock(cvars);
    match registry.get(&name) {
        Some(value) => Ok(table(vec![
            ("ok", ScriptValue::Bool(true)),
            ("value", ScriptValue::Str(value.to_owned())),
        ])),
        None => Ok(failure(format!("unknown cvar '{name}'"))),
    }
}

fn set(cvars: &SharedCVars, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = name_arg(args, "set")?;
    let value = value_arg(args)?;
    let mut registry = lock(cvars);
    match registry.set(&name, &value) {
        Ok(outcome) => {
            let current = registry.get(&name).unwrap_or("").to_owned();
            Ok(table(vec![
                ("ok", ScriptValue::Bool(true)),
                ("changed", ScriptValue::Bool(outcome.changed)),
                ("value", ScriptValue::Str(current)),
            ]))
        }
        Err(error) => Ok(failure(error.to_string())),
    }
}

fn list(cvars: &SharedCVars, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let filter = args.first().and_then(ScriptValue::as_str);
    let registry = lock(cvars);
    let rows = registry.list(filter);
    let items = rows
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            (
                ScriptValue::Int(index as i64 + 1),
                table(vec![
                    ("name", ScriptValue::Str(row.name)),
                    ("value", ScriptValue::Str(row.value)),
                    ("default", ScriptValue::Str(row.default)),
                    ("kind", ScriptValue::Str(row.kind)),
                    ("help", ScriptValue::Str(row.help)),
                    ("archive", ScriptValue::Bool(row.flags.archive)),
                    ("cheat", ScriptValue::Bool(row.flags.cheat)),
                    ("runtime", ScriptValue::Bool(row.flags.runtime)),
                    ("hidden", ScriptValue::Bool(row.flags.hidden)),
                ]),
            )
        })
        .collect();
    Ok(ScriptValue::Table(items))
}

fn reset(cvars: &SharedCVars, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
    let name = match args.first() {
        None | Some(ScriptValue::Nil) => "all".to_owned(),
        Some(ScriptValue::Str(text)) => text.trim().to_owned(),
        Some(other) => {
            return Err(ScriptError::native(format!(
                "gwe.cvars.reset: name must be a string, got {}",
                other.type_name()
            )))
        }
    };
    let mut registry = lock(cvars);
    if name == "all" {
        let changed = registry.reset_all();
        Ok(table(vec![
            ("ok", ScriptValue::Bool(true)),
            ("changed", ScriptValue::Int(changed as i64)),
        ]))
    } else {
        match registry.reset(&name) {
            Ok(outcome) => Ok(table(vec![
                ("ok", ScriptValue::Bool(true)),
                ("changed", ScriptValue::Bool(outcome.changed)),
            ])),
            Err(error) => Ok(failure(error.to_string())),
        }
    }
}
