//! Conversions between `gwe_script::ScriptValue` and mlua values, plus error
//! mapping in both directions.

use std::fmt;
use std::sync::Arc;

use gwe_script::{ScriptError, ScriptValue};
use mlua::{Lua, Value};

use crate::types::{Entity, EntityObject, HostObject, Vector, VectorObject};

/// Maximum table nesting accepted when a table crosses the boundary.
const MAX_TABLE_DEPTH: usize = 8;
/// Maximum number of entries accepted in one table snapshot.
const MAX_TABLE_ENTRIES: usize = 1024;

/// Marker embedded into the error raised by the per-call budget hook.
pub(crate) const BUDGET_MARKER: &str = "gwe-script: budget exceeded";

/// Carries a [`ScriptError`] through `mlua::Error::ExternalError` so a native
/// callback failure keeps its exact contract-level kind.
pub(crate) struct WrappedScriptError(pub ScriptError);

impl fmt::Display for WrappedScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl fmt::Debug for WrappedScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WrappedScriptError({:?})", self.0)
    }
}

impl std::error::Error for WrappedScriptError {}

/// Turns a contract error into a Lua error (for native callbacks).
pub(crate) fn to_lua_err(error: ScriptError) -> mlua::Error {
    mlua::Error::external(WrappedScriptError(error))
}

/// Converts a contract value into a Lua value.
pub(crate) fn to_lua(lua: &Lua, value: ScriptValue) -> mlua::Result<Value> {
    Ok(match value {
        ScriptValue::Nil => Value::Nil,
        ScriptValue::Bool(b) => Value::Boolean(b),
        ScriptValue::Int(i) => Value::Integer(i),
        ScriptValue::Number(n) => Value::Number(n),
        ScriptValue::Str(s) => Value::String(lua.create_string(&s)?),
        ScriptValue::Object(object) => Value::UserData(lua.create_userdata(HostObject(object))?),
        ScriptValue::Table(entries) => {
            let table = lua.create_table_with_capacity(0, entries.len())?;
            for (key, item) in entries {
                let key = to_lua(lua, key)?;
                let item = to_lua(lua, item)?;
                table.set(key, item)?;
            }
            Value::Table(table)
        }
    })
}

/// Converts a Lua value into a contract value.
///
/// Whole numbers are normalised to [`ScriptValue::Int`]. Functions and threads
/// cannot cross the boundary and produce a native error.
pub(crate) fn from_lua(value: &Value) -> mlua::Result<ScriptValue> {
    from_lua_inner(value, 0)
}

fn from_lua_inner(value: &Value, depth: usize) -> mlua::Result<ScriptValue> {
    Ok(match value {
        Value::Nil => ScriptValue::Nil,
        Value::Boolean(b) => ScriptValue::Bool(*b),
        Value::Integer(i) => ScriptValue::Int(*i),
        Value::Number(n) => {
            // LuaJIT stores every number as a double: normalise whole values to Int.
            if n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0 {
                ScriptValue::Int(*n as i64)
            } else {
                ScriptValue::Number(*n)
            }
        }
        Value::String(s) => ScriptValue::Str(s.to_str()?.to_owned()),
        Value::UserData(ud) => {
            if let Ok(object) = ud.borrow::<HostObject>() {
                ScriptValue::Object(object.0.clone())
            } else if let Ok(vector) = ud.borrow::<Vector>() {
                ScriptValue::Object(Arc::new(VectorObject(*vector)))
            } else if let Ok(entity) = ud.borrow::<Entity>() {
                ScriptValue::Object(Arc::new(EntityObject(entity.clone())))
            } else {
                return Err(to_lua_err(ScriptError::native(
                    "unsupported userdata type cannot cross the script boundary",
                )));
            }
        }
        Value::Table(table) => {
            if depth >= MAX_TABLE_DEPTH {
                return Err(to_lua_err(ScriptError::native(
                    "table nesting is too deep for a script value",
                )));
            }
            let mut entries = Vec::new();
            for pair in table.pairs::<Value, Value>() {
                let (key, item) = pair?;
                if entries.len() >= MAX_TABLE_ENTRIES {
                    return Err(to_lua_err(ScriptError::native(
                        "table has too many entries to cross the script boundary",
                    )));
                }
                entries.push((from_lua_inner(&key, depth + 1)?, from_lua_inner(&item, depth + 1)?));
            }
            ScriptValue::Table(entries)
        }
        Value::Function(_) => {
            return Err(to_lua_err(ScriptError::native(
                "functions cannot cross the script boundary",
            )))
        }
        Value::Thread(_) => {
            return Err(to_lua_err(ScriptError::native(
                "threads cannot cross the script boundary",
            )))
        }
        other => {
            return Err(to_lua_err(ScriptError::native(format!(
                "values of type `{}` cannot cross the script boundary",
                other.type_name()
            ))))
        }
    })
}

/// Finds a [`ScriptError`] wrapped inside an mlua error chain.
fn find_script_error(error: &mlua::Error) -> Option<ScriptError> {
    match error {
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
            find_script_error(cause)
        }
        mlua::Error::ExternalError(arc) => arc
            .downcast_ref::<WrappedScriptError>()
            .map(|wrapped| wrapped.0.clone()),
        _ => None,
    }
}

/// Maps an mlua error to a contract error.
///
/// `chunk` names the entry point (module name, `"eval"`, `"call:<path>"`, ...)
/// for compile diagnostics.
pub(crate) fn map_lua_error(chunk: &str, error: mlua::Error) -> ScriptError {
    if let Some(inner) = find_script_error(&error) {
        return inner;
    }
    if let mlua::Error::SyntaxError { message, .. } = &error {
        return ScriptError::Compile {
            chunk: chunk.to_owned(),
            message: message.clone(),
        };
    }
    let text = error.to_string();
    if text.contains(BUDGET_MARKER) {
        return ScriptError::BudgetExceeded("per-call budget exhausted".to_owned());
    }
    let (message, traceback) = split_traceback(text);
    ScriptError::Runtime { message, traceback }
}

/// Splits an mlua error text into the message and the VM traceback part.
fn split_traceback(text: String) -> (String, Option<String>) {
    match text.find("stack traceback:") {
        Some(index) => {
            let line_start = text[..index].rfind('\n').map(|i| i + 1).unwrap_or(0);
            let message = text[..line_start]
                .trim()
                .trim_start_matches('>')
                .trim()
                .to_owned();
            let traceback = text[line_start..]
                .trim()
                .trim_start_matches('>')
                .trim()
                .to_owned();
            (message, Some(traceback))
        }
        None => (text.trim().to_owned(), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceback_is_split_from_message() {
        let (message, traceback) = split_traceback(
            "eval:1: boom\nstack traceback:\n\t[C]: in function 'error'\n\teval:1: in main chunk"
                .to_owned(),
        );
        assert_eq!(message, "eval:1: boom");
        let traceback = traceback.unwrap();
        assert!(traceback.starts_with("stack traceback:"));
        assert!(traceback.contains("in function 'error'"));
    }

    #[test]
    fn plain_message_has_no_traceback() {
        let (message, traceback) = split_traceback("something failed".to_owned());
        assert_eq!(message, "something failed");
        assert!(traceback.is_none());
    }
}