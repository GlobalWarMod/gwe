//! Script-visible values crossing the host/script boundary.

use std::fmt;
use std::sync::Arc;

use crate::error::{ScriptError, ScriptResult};

/// A host object exposed to scripts as a userdata value (`Vector`, `Entity`, ...).
///
/// Adapters wrap an [`ObjectRef`] into their native userdata representation
/// (`mlua::UserData` in `gwe-script-lua`); the host only implements this trait,
/// so no VM types leak into engine code. Because instances are shared through
/// `Arc`, mutation goes through interior mutability (`Mutex`, atomics, ...).
pub trait ScriptObject: Send + Sync + 'static {
    /// Script-visible type name, e.g. `"Vector"` or `"Entity"`.
    fn type_name(&self) -> &str;

    /// Reads a field/property by name; `None` when the field does not exist.
    fn get_field(&self, name: &str) -> Option<ScriptValue> {
        let _ = name;
        None
    }

    /// Writes a field/property by name; returns `true` when the field was written.
    fn set_field(&self, name: &str, value: &ScriptValue) -> bool {
        let _ = (name, value);
        false
    }

    /// Invokes a method by name.
    fn call_method(&self, name: &str, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
        let _ = args;
        Err(ScriptError::native(format!(
            "type `{}` has no method `{name}`",
            self.type_name()
        )))
    }

    /// Text form used by `tostring()`.
    fn to_display(&self) -> String {
        format!("{}@{:p}", self.type_name(), self as *const Self as *const ())
    }
}

/// Shared reference to a host object exposed to scripts.
pub type ObjectRef = Arc<dyn ScriptObject>;

/// A value crossing the host/script boundary.
///
/// Numbers that are whole are normalised to [`ScriptValue::Int`] by adapters
/// (LuaJIT stores all numbers as doubles, Lua 5.3+ has an integer subtype).
/// Tables are passed as key/value snapshots; functions and threads never
/// cross the boundary.
#[derive(Clone, Default)]
pub enum ScriptValue {
    /// `nil` / no value.
    #[default]
    Nil,
    /// Boolean.
    Bool(bool),
    /// Integer.
    Int(i64),
    /// Floating-point number.
    Number(f64),
    /// UTF-8 string.
    Str(String),
    /// Reference to a host object (userdata in Lua).
    Object(ObjectRef),
    /// Table snapshot (insertion order is preserved).
    Table(Vec<(ScriptValue, ScriptValue)>),
}

impl ScriptValue {
    /// `true` for [`ScriptValue::Nil`].
    pub fn is_nil(&self) -> bool {
        matches!(self, Self::Nil)
    }

    /// Short type name for diagnostics (`"nil"`, `"bool"`, `"int"`, `"number"`, `"string"`, `"object"`, `"table"`).
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Nil => "nil",
            Self::Bool(_) => "bool",
            Self::Int(_) | Self::Number(_) => "number",
            Self::Str(_) => "string",
            Self::Object(_) => "object",
            Self::Table(_) => "table",
        }
    }

    /// Reads a boolean; `None` for other variants.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Reads an integer; whole numbers stored as [`ScriptValue::Number`] are accepted.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            Self::Number(n) if n.is_finite() && n.fract() == 0.0 => Some(*n as i64),
            _ => None,
        }
    }

    /// Reads a number; [`ScriptValue::Int`] is widened to `f64`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Number(n) => Some(*n),
            _ => None,
        }
    }

    /// Reads a string slice; `None` for other variants.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    /// Reads a host object reference; `None` for other variants.
    pub fn as_object(&self) -> Option<&ObjectRef> {
        match self {
            Self::Object(o) => Some(o),
            _ => None,
        }
    }

    /// Reads a table snapshot; `None` for other variants.
    pub fn as_table(&self) -> Option<&[(ScriptValue, ScriptValue)]> {
        match self {
            Self::Table(entries) => Some(entries),
            _ => None,
        }
    }

    /// Looks up a key in a [`ScriptValue::Table`] snapshot by string key.
    pub fn table_get(&self, key: &str) -> Option<&ScriptValue> {
        let entries = self.as_table()?;
        entries
            .iter()
            .find(|(k, _)| matches!(k, Self::Str(s) if s == key))
            .map(|(_, v)| v)
    }
}

impl PartialEq for ScriptValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Nil, Self::Nil) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Number(a), Self::Number(b)) => a == b,
            (Self::Int(a), Self::Number(b)) | (Self::Number(b), Self::Int(a)) => {
                (*a as f64) == *b
            }
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::Object(a), Self::Object(b)) => Arc::ptr_eq(a, b),
            (Self::Table(a), Self::Table(b)) => a == b,
            _ => false,
        }
    }
}

impl fmt::Debug for ScriptValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nil => f.write_str("Nil"),
            Self::Bool(b) => write!(f, "Bool({b})"),
            Self::Int(i) => write!(f, "Int({i})"),
            Self::Number(n) => write!(f, "Number({n})"),
            Self::Str(s) => write!(f, "Str({s:?})"),
            Self::Object(o) => write!(f, "Object({})", o.to_display()),
            Self::Table(entries) => f.debug_list().entries(entries.iter()).finish(),
        }
    }
}

impl From<bool> for ScriptValue {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<i64> for ScriptValue {
    fn from(v: i64) -> Self {
        Self::Int(v)
    }
}

impl From<i32> for ScriptValue {
    fn from(v: i32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<u32> for ScriptValue {
    fn from(v: u32) -> Self {
        Self::Int(i64::from(v))
    }
}

impl From<f64> for ScriptValue {
    fn from(v: f64) -> Self {
        Self::Number(v)
    }
}

impl From<f32> for ScriptValue {
    fn from(v: f32) -> Self {
        Self::Number(f64::from(v))
    }
}

impl From<&str> for ScriptValue {
    fn from(v: &str) -> Self {
        Self::Str(v.to_owned())
    }
}

impl From<String> for ScriptValue {
    fn from(v: String) -> Self {
        Self::Str(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_equality_crosses_variants() {
        assert_eq!(ScriptValue::Int(3), ScriptValue::Number(3.0));
        assert_ne!(ScriptValue::Int(3), ScriptValue::Number(3.5));
        assert_eq!(ScriptValue::Number(0.5).as_f64(), Some(0.5));
        assert_eq!(ScriptValue::Number(3.0).as_i64(), Some(3));
        assert_eq!(ScriptValue::Number(0.5).as_i64(), None);
    }

    #[test]
    fn table_lookup_by_string_key() {
        let table = ScriptValue::Table(vec![
            ("x".into(), ScriptValue::Int(1)),
            ("y".into(), ScriptValue::Number(2.5)),
        ]);
        assert_eq!(table.table_get("x"), Some(&ScriptValue::Int(1)));
        assert_eq!(table.table_get("y").and_then(ScriptValue::as_f64), Some(2.5));
        assert_eq!(table.table_get("z"), None);
    }

    struct Dummy(&'static str);

    impl ScriptObject for Dummy {
        fn type_name(&self) -> &str {
            self.0
        }
    }

    #[test]
    fn objects_compare_by_identity() {
        let a: ObjectRef = Arc::new(Dummy("Dummy"));
        let b: ObjectRef = Arc::new(Dummy("Dummy"));
        assert_eq!(ScriptValue::Object(a.clone()), ScriptValue::Object(a.clone()));
        assert_ne!(ScriptValue::Object(a.clone()), ScriptValue::Object(b));
        assert_eq!(
            ScriptValue::Object(a.clone()).as_object().map(|o| o.type_name()),
            Some("Dummy")
        );
        assert!(ScriptValue::Object(Arc::new(Dummy("Entity")))
            .as_object()
            .unwrap()
            .to_display()
            .starts_with("Entity@"));
    }
}
