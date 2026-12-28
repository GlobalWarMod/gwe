//! Rust side of the Lua script store (`gwe.script.*`, `db.storage` mirror).
//!
//! Plan 50 §3.5 (hybrid C+D): the Lua record `db.storage[id]` stays a Lua table
//! owned by an object, while the index (`id -> record`, `id <-> entity`) and a
//! white-listed mirror of scalar fields live in Rust (`gwe-sim::script_store`).
//! The concrete store lives in `gwe-sim` (`ScriptStore`, `ScriptFields`,
//! `MirrorField`) and implements [`ScriptStoreHost`]; `gwe-lua-api` only knows
//! this object-safe trait, so there is no dependency cycle
//! (`gwe-sim` depends on `gwe-lua-api`, not the other way round).
//!
//! When no host store is attached ([`crate::LuaApiConfig::script_store`] is
//! `None`) the `gwe.script.*` natives are still safe: they answer `false`/`nil`
//! and the Lua `db.storage` record proxies keep working as plain Lua records
//! (no mirror). Nothing is allocated until the first `db.storage[id] = {}`.

use std::fmt;
use std::sync::Arc;

use gwe_script::{ScriptError, ScriptResult, ScriptValue};

/// A scalar value mirrored between a Lua record field and Rust.
///
/// Only scalars cross the Lua/Rust boundary: tables (`pstor`, `overrides`,
/// nested scheme state) and game objects stay in the Lua record table.
#[derive(Clone, Debug, PartialEq)]
pub enum ScriptScalar {
    /// Boolean (`true`/`false`).
    Bool(bool),
    /// Integer (`i64`, Lua whole number).
    Int(i64),
    /// Floating-point number (`f64`).
    Float(f64),
    /// String (UTF-8, Lua string).
    Str(String),
}

impl ScriptScalar {
    /// Converts a Lua value to a scalar; `None` for `nil`, tables, objects and
    /// functions.
    pub fn from_script_value(value: &ScriptValue) -> Option<Self> {
        match value {
            ScriptValue::Bool(flag) => Some(Self::Bool(*flag)),
            ScriptValue::Int(number) => Some(Self::Int(*number)),
            ScriptValue::Number(number) => Some(Self::Float(*number)),
            ScriptValue::Str(text) => Some(Self::Str(text.clone())),
            _ => None,
        }
    }

    /// Converts the scalar back to a Lua value.
    pub fn to_script_value(&self) -> ScriptValue {
        match self {
            Self::Bool(flag) => ScriptValue::Bool(*flag),
            Self::Int(number) => ScriptValue::Int(*number),
            Self::Float(number) => ScriptValue::Number(*number),
            Self::Str(text) => ScriptValue::Str(text.clone()),
        }
    }

    /// Truthiness as a native reader wants it: booleans as is, numbers as
    /// `!= 0`, non-empty strings as `true`.
    pub fn as_bool(&self) -> bool {
        match self {
            Self::Bool(flag) => *flag,
            Self::Int(number) => *number != 0,
            Self::Float(number) => *number != 0.0,
            Self::Str(text) => !text.is_empty(),
        }
    }

    /// Numeric view (`Bool` → `0.0`/`1.0`, strings parsed when possible).
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Bool(flag) => Some(if *flag { 1.0 } else { 0.0 }),
            Self::Int(number) => Some(*number as f64),
            Self::Float(number) => Some(*number),
            Self::Str(text) => text.trim().parse::<f64>().ok(),
        }
    }

    /// Integer view (`Float` truncated, `Bool` → `0`/`1`, strings parsed).
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Bool(flag) => Some(if *flag { 1 } else { 0 }),
            Self::Int(number) => Some(*number),
            Self::Float(number) if number.is_finite() => Some(*number as i64),
            Self::Str(text) => text.trim().parse::<i64>().ok(),
            _ => None,
        }
    }

    /// String view (`Str` as is, other scalars rendered with `to_string`).
    pub fn as_str_lossy(&self) -> String {
        match self {
            Self::Str(text) => text.clone(),
            Self::Bool(flag) => flag.to_string(),
            Self::Int(number) => number.to_string(),
            Self::Float(number) => number.to_string(),
        }
    }

    /// Lua source literal of the value (`nil` for non-finite floats).
    pub fn lua_literal(&self) -> String {
        match self {
            Self::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
            Self::Int(number) => number.to_string(),
            Self::Float(number) => {
                if number.is_finite() {
                    number.to_string()
                } else {
                    "nil".to_owned()
                }
            }
            Self::Str(text) => {
                let mut out = String::with_capacity(text.len() + 2);
                out.push('"');
                for ch in text.chars() {
                    match ch {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        other => out.push(other),
                    }
                }
                out.push('"');
                out
            }
        }
    }
}

/// Host implementation of the script store (the `gwe-sim::script_store::ScriptStore`
/// wrapper implements it). All methods take `&self`: the host owns the
/// interior mutability.
///
/// Every method is safe to call without any acquired record: `set_field` on an
/// unknown key or `get_field` on a missing record answer `false`/`None`, never
/// panic.
pub trait ScriptStoreHost: Send + Sync + fmt::Debug {
    /// Creates the record of `id` if it is missing; returns `true` when a new
    /// record was created (the generation of the record is refreshed on
    /// release/acquire).
    fn acquire(&self, id: u32) -> bool;
    /// Removes the record of `id` (with its mirror fields); returns `true` when
    /// a record existed.
    fn release(&self, id: u32) -> bool;
    /// Whether the record of `id` exists.
    fn has(&self, id: u32) -> bool;
    /// Record ids in ascending order (deterministic iteration).
    fn ids(&self) -> Vec<u32>;
    /// Number of records.
    fn count(&self) -> usize;
    /// Opaque handle of the record (`generation << 32 | id`) or `None`.
    fn handle(&self, id: u32) -> Option<u64>;
    /// Opaque proxy token. The production store also includes a restore
    /// epoch. A decimal string crosses LuaJIT without rounding a 64-bit id.
    fn proxy_token(&self, id: u32) -> Option<u64> {
        self.handle(id)
    }
    /// Hosts with concurrent writers must check and write under one lock.
    fn proxy_set(&self, id: u32, token: u64, key: &str, value: Option<ScriptScalar>) -> bool {
        self.proxy_token(id) == Some(token) && self.set_field(id, key, value)
    }
    /// Releases the record only if the proxy is still current.
    fn proxy_release(&self, id: u32, token: u64) -> bool {
        self.proxy_token(id) == Some(token) && self.release(id)
    }
    /// Host rollback action for a module registration transaction.
    fn checkpoint(&self) -> Option<Box<dyn FnOnce() + Send>> {
        None
    }
    /// Sets a white-listed mirror field; `None` clears it. Returns `false` for
    /// a key outside the white list (the record is not created then).
    fn set_field(&self, id: u32, key: &str, value: Option<ScriptScalar>) -> bool;
    /// Reads a mirror field (`None` when unset, unknown or the record is
    /// missing).
    fn get_field(&self, id: u32, key: &str) -> Option<ScriptScalar>;
    /// White-listed mirror keys (`"field"` or `"sub.field"`), in a stable order.
    fn field_keys(&self) -> Vec<&'static str>;
    /// Drops every record; returns how many were removed.
    fn clear(&self) -> usize;
    /// Entity bound to the record (`id -> entity`), if any.
    fn entity(&self, id: u32) -> Option<u64>;
    /// Releases the record bound to `entity` (`net_destroy` / entity removal);
    /// returns the removed object id.
    fn release_entity(&self, entity: u64) -> Option<u32>;
}

/// Shared handle of a [`ScriptStoreHost`] handed to [`crate::LuaApiConfig::with_script_store`].
pub type ScriptStoreRef = Arc<dyn ScriptStoreHost>;

/// Parses the `(id, key)` arguments of the `gwe.script.field_*` natives.
pub(crate) fn parse_id_key(args: &[ScriptValue], what: &str) -> ScriptResult<(u32, String)> {
    let id = match args.first() {
        Some(ScriptValue::Int(number)) if *number >= 0 && *number <= i64::from(u32::MAX) => {
            *number as u32
        }
        Some(ScriptValue::Number(number))
            if number.is_finite()
                && *number >= 0.0
                && *number <= f64::from(u32::MAX)
                && number.fract() == 0.0 =>
        {
            *number as u32
        }
        _ => {
            return Err(ScriptError::native(format!(
                "gwe.script.{what}: expected a non-negative integer object id"
            )))
        }
    };
    let key = match args.get(1) {
        Some(ScriptValue::Str(text)) => text.clone(),
        _ => {
            return Err(ScriptError::native(format!(
                "gwe.script.{what}: expected a string field key"
            )))
        }
    };
    Ok((id, key))
}

/// Parses the `id` argument of the `gwe.script.store_*` natives.
pub(crate) fn parse_id(args: &[ScriptValue], what: &str) -> ScriptResult<u32> {
    match args.first() {
        Some(ScriptValue::Int(number)) if *number >= 0 && *number <= i64::from(u32::MAX) => {
            Ok(*number as u32)
        }
        Some(ScriptValue::Number(number))
            if number.is_finite()
                && *number >= 0.0
                && *number <= f64::from(u32::MAX)
                && number.fract() == 0.0 =>
        {
            Ok(*number as u32)
        }
        _ => Err(ScriptError::native(format!(
            "gwe.script.{what}: expected a non-negative integer object id"
        ))),
    }
}

/// Parses the `entity` argument (`u64`) of `gwe.script.store_release_entity`.
pub(crate) fn parse_u64(args: &[ScriptValue], what: &str) -> ScriptResult<u64> {
    match args.first() {
        Some(ScriptValue::Int(number)) if *number >= 0 => Ok(*number as u64),
        Some(ScriptValue::Number(number))
            if number.is_finite() && *number >= 0.0 && number.fract() == 0.0 =>
        {
            Ok(*number as u64)
        }
        _ => Err(ScriptError::native(format!(
            "gwe.script.{what}: expected a non-negative integer entity id"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_roundtrips_through_script_values() {
        let values = [
            ScriptValue::Bool(true),
            ScriptValue::Int(-7),
            ScriptValue::Number(2.5),
            ScriptValue::Str("abc".to_owned()),
        ];
        for value in values {
            let scalar = ScriptScalar::from_script_value(&value).expect("scalar");
            assert_eq!(scalar.to_script_value(), value);
        }
        assert!(ScriptScalar::from_script_value(&ScriptValue::Nil).is_none());
        assert!(ScriptScalar::from_script_value(&ScriptValue::Table(Vec::new())).is_none());
    }

    #[test]
    fn scalar_conversions_are_total() {
        assert!(ScriptScalar::Bool(true).as_bool());
        assert!(!ScriptScalar::Int(0).as_bool());
        assert!(ScriptScalar::Float(0.5).as_bool());
        assert_eq!(ScriptScalar::Bool(true).as_f64(), Some(1.0));
        assert_eq!(ScriptScalar::Str(" 42 ".to_owned()).as_i64(), Some(42));
        assert_eq!(ScriptScalar::Float(2.9).as_i64(), Some(2));
        assert_eq!(ScriptScalar::Int(5).as_str_lossy(), "5");
        assert_eq!(ScriptScalar::Str("a\"b".to_owned()).lua_literal(), "\"a\\\"b\"");
        assert_eq!(ScriptScalar::Float(f64::NAN).lua_literal(), "nil");
    }

    #[test]
    fn argument_parsers_are_safe() {
        assert_eq!(parse_id(&[ScriptValue::Int(7)], "x").expect("id"), 7);
        assert!(parse_id(&[ScriptValue::Str("7".to_owned())], "x").is_err());
        assert!(parse_id(&[], "x").is_err());
        let (id, key) = parse_id_key(
            &[ScriptValue::Number(3.0), ScriptValue::Str("meet.gtfo".to_owned())],
            "field_set",
        )
        .expect("id/key");
        assert_eq!((id, key.as_str()), (3, "meet.gtfo"));
        assert!(parse_u64(&[ScriptValue::Int(-1)], "x").is_err());
        assert_eq!(parse_u64(&[ScriptValue::Int(9)], "x").expect("u64"), 9);
    }
}
