//! Built-in userdata types exposed to scripts without LuaBind.
//!
//! `Vector` and `Entity` are plain Rust structs implementing [`mlua::UserData`]
//! (fields and methods are registered statically, the fast path), plus
//! [`ScriptObject`] adapters so the same values can cross the contract
//! boundary as `ScriptValue::Object` (`HostObject` is the generic bridge for
//! arbitrary host objects).

use std::fmt;
use std::ops::{Add, Mul, Neg, Sub};
use std::sync::{Arc, Mutex, MutexGuard};

use gwe_script::{ObjectRef, ScriptError, ScriptObject, ScriptResult, ScriptValue};
use mlua::{
    FromLua, Lua, MetaMethod, UserData, UserDataFields, UserDataMethods, Value, Variadic,
};

// ---------------------------------------------------------------------------
// Vector
// ---------------------------------------------------------------------------

/// 3D vector, script-visible as the `Vector` userdata type.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vector {
    /// X component.
    pub x: f32,
    /// Y component.
    pub y: f32,
    /// Z component.
    pub z: f32,
}

impl Vector {
    /// Zero vector.
    pub const ZERO: Vector = Vector {
        x: 0.0,
        y: 0.0,
        z: 0.0,
    };

    /// Creates a vector from components.
    pub const fn new(x: f32, y: f32, z: f32) -> Self {
        Self { x, y, z }
    }

    /// Dot product with another vector.
    pub fn dot(self, other: Vector) -> f32 {
        self.x * other.x + self.y * other.y + self.z * other.z
    }

    /// Cross product with another vector.
    pub fn cross(self, other: Vector) -> Vector {
        Vector::new(
            self.y * other.z - self.z * other.y,
            self.z * other.x - self.x * other.z,
            self.x * other.y - self.y * other.x,
        )
    }

    /// Euclidean length.
    pub fn length(self) -> f32 {
        self.dot(self).sqrt()
    }

    /// Squared length (no square root).
    pub fn squared_length(self) -> f32 {
        self.dot(self)
    }

    /// Unit vector in the same direction (`ZERO` for a zero-length vector).
    pub fn normalize(self) -> Vector {
        let len = self.length();
        if len > 1e-8 {
            self.scale(1.0 / len)
        } else {
            Vector::ZERO
        }
    }

    /// Scales the vector by a scalar.
    pub fn scale(self, factor: f32) -> Vector {
        Vector::new(self.x * factor, self.y * factor, self.z * factor)
    }

    /// Distance to another point.
    pub fn distance(self, other: Vector) -> f32 {
        (self - other).length()
    }
}

impl Add for Vector {
    type Output = Vector;

    fn add(self, other: Vector) -> Vector {
        Vector::new(self.x + other.x, self.y + other.y, self.z + other.z)
    }
}

impl Sub for Vector {
    type Output = Vector;

    fn sub(self, other: Vector) -> Vector {
        Vector::new(self.x - other.x, self.y - other.y, self.z - other.z)
    }
}

impl Neg for Vector {
    type Output = Vector;

    fn neg(self) -> Vector {
        Vector::new(-self.x, -self.y, -self.z)
    }
}

impl Mul<f32> for Vector {
    type Output = Vector;

    fn mul(self, factor: f32) -> Vector {
        self.scale(factor)
    }
}

impl fmt::Display for Vector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Vector({}, {}, {})", self.x, self.y, self.z)
    }
}

impl FromLua for Vector {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        match value {
            Value::UserData(ud) => Ok(*ud.borrow::<Vector>()?),
            other => Err(mlua::Error::FromLuaConversionError {
                from: other.type_name(),
                to: "Vector".into(),
                message: Some("expected a Vector userdata".into()),
            }),
        }
    }
}

impl UserData for Vector {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("x", |_, v| Ok(v.x));
        fields.add_field_method_set("x", |_, v, x: f32| {
            v.x = x;
            Ok(())
        });
        fields.add_field_method_get("y", |_, v| Ok(v.y));
        fields.add_field_method_set("y", |_, v, y: f32| {
            v.y = y;
            Ok(())
        });
        fields.add_field_method_get("z", |_, v| Ok(v.z));
        fields.add_field_method_set("z", |_, v, z: f32| {
            v.z = z;
            Ok(())
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // X-Ray's mutating setter returns the same userdata for chaining.
        methods.add_function("set", |lua, (this, args): (mlua::AnyUserData, Variadic<Value>)| {
            let value = match args.as_slice() {
                [other] => vector_from_lua(other)?,
                [x, y, z] => Vector::new(
                    f32::from_lua(x.clone(), lua)?,
                    f32::from_lua(y.clone(), lua)?,
                    f32::from_lua(z.clone(), lua)?,
                ),
                _ => return Err(mlua::Error::runtime("vector:set expects (vector) or (x,y,z)")),
            };
            *this.borrow_mut::<Vector>()? = value;
            Ok(this)
        });
        methods.add_method("length", |_, v, ()| Ok(v.length()));
        methods.add_method("squared_length", |_, v, ()| Ok(v.squared_length()));
        methods.add_method("normalize", |_, v, ()| Ok(v.normalize()));
        methods.add_method("scale", |_, v, factor: f32| Ok(v.scale(factor)));
        methods.add_method("dot", |_, v, o: Vector| Ok(v.dot(o)));
        methods.add_method("cross", |_, v, o: Vector| Ok(v.cross(o)));
        methods.add_method("distance", |_, v, o: Vector| Ok(v.distance(o)));
        methods.add_method("distance_to", |_, v, o: Vector| Ok(v.distance(o)));
        methods.add_method("distance_to_sqr", |_, v, o: Vector| Ok((*v - o).squared_length()));

        methods.add_meta_method(MetaMethod::Add, |_, v: &Vector, o: Vector| Ok(*v + o));
        methods.add_meta_method(MetaMethod::Sub, |_, v: &Vector, o: Vector| Ok(*v - o));
        methods.add_meta_method(MetaMethod::Mul, |_, v: &Vector, s: f32| Ok(*v * s));
        methods.add_meta_method(MetaMethod::Unm, |_, v: &Vector, ()| Ok(-*v));
        methods.add_meta_method(MetaMethod::Eq, |_, v: &Vector, o: Vector| Ok(*v == o));
        methods.add_meta_method(MetaMethod::ToString, |_, v, ()| {
            Ok(format!("Vector({}, {}, {})", v.x, v.y, v.z))
        });
    }
}

/// Immutable [`ScriptObject`] snapshot of a [`Vector`] (value semantics at the
/// contract boundary).
#[derive(Clone, Copy, Debug)]
pub struct VectorObject(pub Vector);

impl ScriptObject for VectorObject {
    fn type_name(&self) -> &str {
        "Vector"
    }

    fn get_field(&self, name: &str) -> Option<ScriptValue> {
        match name {
            "x" => Some(self.0.x.into()),
            "y" => Some(self.0.y.into()),
            "z" => Some(self.0.z.into()),
            _ => None,
        }
    }

    fn call_method(&self, name: &str, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
        match name {
            "length" | "len" => Ok(self.0.length().into()),
            "squared_length" => Ok(self.0.squared_length().into()),
            "normalize" => Ok(ScriptValue::Object(Arc::new(VectorObject(self.0.normalize())))),
            "scale" => Ok(ScriptValue::Object(Arc::new(VectorObject(
                self.0.scale(as_f32(args.first())?),
            )))),
            "dot" => Ok(self.0.dot(vector_arg(args.first())?).into()),
            "cross" => Ok(ScriptValue::Object(Arc::new(VectorObject(
                self.0.cross(vector_arg(args.first())?),
            )))),
            "distance" | "distance_to" => Ok(self.0.distance(vector_arg(args.first())?).into()),
            "distance_to_sqr" => Ok((self.0 - vector_arg(args.first())?).squared_length().into()),
            _ => Err(ScriptError::native(format!("Vector has no method `{name}`"))),
        }
    }

    fn to_display(&self) -> String {
        format!("Vector({}, {}, {})", self.0.x, self.0.y, self.0.z)
    }
}

/// Reads a number argument as `f32`.
fn as_f32(value: Option<&ScriptValue>) -> ScriptResult<f32> {
    value
        .and_then(ScriptValue::as_f64)
        .map(|v| v as f32)
        .ok_or_else(|| ScriptError::native("expected a number argument"))
}

/// Reads a vector argument: either a `Vector` object (fields `x`/`y`/`z`) or
/// a table `{x=..., y=..., z=...}`.
pub fn vector_arg(value: Option<&ScriptValue>) -> ScriptResult<Vector> {
    let value = value.ok_or_else(|| ScriptError::native("expected a Vector argument"))?;
    let component = |name: &str| -> ScriptResult<f32> {
        let raw = match value {
            ScriptValue::Object(obj) => obj.get_field(name),
            ScriptValue::Table(_) => value.table_get(name).cloned(),
            _ => None,
        };
        raw.and_then(|v| v.as_f64())
            .map(|v| v as f32)
            .ok_or_else(|| ScriptError::native(format!("expected a Vector (missing `{name}`)")))
    };
    Ok(Vector::new(component("x")?, component("y")?, component("z")?))
}

// ---------------------------------------------------------------------------
// Entity
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct EntityState {
    id: u32,
    name: String,
    position: Vector,
}

/// Game entity handle, script-visible as the `Entity` userdata type.
///
/// Clones share state through an `Arc<Mutex<_>>`, so an `Entity` passed to a
/// native function and the Lua userdata observe the same fields.
#[derive(Clone, Debug)]
pub struct Entity {
    inner: Arc<Mutex<EntityState>>,
}

impl Entity {
    /// Creates a new entity handle.
    pub fn new(id: u32, name: impl Into<String>, position: Vector) -> Self {
        Self {
            inner: Arc::new(Mutex::new(EntityState {
                id,
                name: name.into(),
                position,
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, EntityState> {
        self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Entity id.
    pub fn id(&self) -> u32 {
        self.lock().id
    }

    /// Entity name.
    pub fn name(&self) -> String {
        self.lock().name.clone()
    }

    /// Renames the entity.
    pub fn set_name(&self, name: impl Into<String>) {
        self.lock().name = name.into();
    }

    /// Position copy.
    pub fn position(&self) -> Vector {
        self.lock().position
    }

    /// Sets the position.
    pub fn set_position(&self, position: Vector) {
        self.lock().position = position;
    }

    /// Adds `delta` to the position; returns the new position.
    pub fn translate(&self, delta: Vector) -> Vector {
        let mut state = self.lock();
        state.position = state.position + delta;
        state.position
    }

    /// Distance between this entity and another one.
    pub fn distance_to(&self, other: &Entity) -> f32 {
        self.position().distance(other.position())
    }
}

impl FromLua for Entity {
    fn from_lua(value: Value, _: &Lua) -> mlua::Result<Self> {
        match value {
            Value::UserData(ud) => Ok(ud.borrow::<Entity>()?.clone()),
            other => Err(mlua::Error::FromLuaConversionError {
                from: other.type_name(),
                to: "Entity".into(),
                message: Some("expected an Entity userdata".into()),
            }),
        }
    }
}

impl UserData for Entity {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, e: &Entity| Ok(i64::from(e.id())));
        fields.add_field_method_get("name", |_, e: &Entity| Ok(e.name()));
        fields.add_field_method_set("name", |_, e: &mut Entity, name: String| {
            e.set_name(name);
            Ok(())
        });
        fields.add_field_method_get("position", |_, e: &Entity| Ok(e.position()));
        fields.add_field_method_set("position", |_, e: &mut Entity, position: Vector| {
            e.set_position(position);
            Ok(())
        });
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("get_id", |_, e, ()| Ok(i64::from(e.id())));
        methods.add_method("get_name", |_, e, ()| Ok(e.name()));
        methods.add_method("set_name", |_, e, name: String| {
            e.set_name(name);
            Ok(())
        });
        methods.add_method("get_position", |_, e, ()| Ok(e.position()));
        methods.add_method("set_position", |_, e, position: Vector| {
            e.set_position(position);
            Ok(())
        });
        methods.add_method("translate", |_, e, (dx, dy, dz): (f32, f32, f32)| {
            Ok(e.translate(Vector::new(dx, dy, dz)))
        });
        methods.add_method("distance_to", |_, e, other: Entity| Ok(e.distance_to(&other)));
        methods.add_meta_method(MetaMethod::ToString, |_, e, ()| {
            Ok(format!("Entity#{} ({} @ {})", e.id(), e.name(), e.position()))
        });
    }
}

/// [`ScriptObject`] adapter over an [`Entity`] handle (shares the same state).
#[derive(Clone, Debug)]
pub struct EntityObject(pub Entity);

impl ScriptObject for EntityObject {
    fn type_name(&self) -> &str {
        "Entity"
    }

    fn get_field(&self, name: &str) -> Option<ScriptValue> {
        match name {
            "id" => Some(i64::from(self.0.id()).into()),
            "name" => Some(self.0.name().into()),
            "position" => Some(ScriptValue::Object(Arc::new(VectorObject(self.0.position())))),
            _ => None,
        }
    }

    fn set_field(&self, name: &str, value: &ScriptValue) -> bool {
        match name {
            "name" => match value.as_str() {
                Some(s) => {
                    self.0.set_name(s);
                    true
                }
                None => false,
            },
            "position" => match vector_arg(Some(value)) {
                Ok(v) => {
                    self.0.set_position(v);
                    true
                }
                Err(_) => false,
            },
            _ => false,
        }
    }

    fn call_method(&self, name: &str, args: &[ScriptValue]) -> ScriptResult<ScriptValue> {
        match name {
            "get_id" => Ok(i64::from(self.0.id()).into()),
            "get_name" => Ok(self.0.name().into()),
            "set_name" => {
                let name = args
                    .first()
                    .and_then(ScriptValue::as_str)
                    .ok_or_else(|| ScriptError::native("Entity.set_name expects a string"))?;
                self.0.set_name(name);
                Ok(ScriptValue::Nil)
            }
            "get_position" => Ok(ScriptValue::Object(Arc::new(VectorObject(self.0.position())))),
            "set_position" => {
                self.0.set_position(vector_arg(args.first())?);
                Ok(ScriptValue::Nil)
            }
            "translate" => {
                let dx = as_f32(args.first())?;
                let dy = as_f32(args.get(1))?;
                let dz = as_f32(args.get(2))?;
                let position = self.0.translate(Vector::new(dx, dy, dz));
                Ok(ScriptValue::Object(Arc::new(VectorObject(position))))
            }
            "distance_to" => {
                let other = args.first().and_then(ScriptValue::as_object);
                let other_pos = match other {
                    Some(obj) if obj.type_name() == "Entity" => {
                        vector_arg(obj.get_field("position").as_ref())?
                    }
                    Some(obj) if obj.type_name() == "Vector" => vector_arg(Some(&ScriptValue::Object(obj.clone())))?,
                    _ => return Err(ScriptError::native("Entity.distance_to expects an Entity")),
                };
                Ok(self.0.position().distance(other_pos).into())
            }
            _ => Err(ScriptError::native(format!("Entity has no method `{name}`"))),
        }
    }

    fn to_display(&self) -> String {
        format!("Entity#{} ({})", self.0.id(), self.0.name())
    }
}

// ---------------------------------------------------------------------------
// Generic host object bridge
// ---------------------------------------------------------------------------

/// Generic userdata wrapper for any `gwe_script::ScriptObject` reference:
/// fields are read/written through `get_field`/`set_field`, members that are
/// not fields resolve to methods invoking `call_method`.
pub struct HostObject(pub ObjectRef);

impl fmt::Debug for HostObject {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HostObject({})", self.0.to_display())
    }
}

/// `true` when `value` is a `HostObject` userdata wrapping the same object.
fn is_same_host_object(value: &Value, object: &ObjectRef) -> bool {
    match value {
        Value::UserData(ud) => ud
            .borrow::<HostObject>()
            .map(|other| Arc::ptr_eq(&other.0, object))
            .unwrap_or(false),
        _ => false,
    }
}

impl UserData for HostObject {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, this, key: Value| {
            let name = match key {
                Value::String(s) => s.to_str()?.to_owned(),
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "{} fields are addressed by string, got {}",
                        this.0.type_name(),
                        other.type_name()
                    )))
                }
            };
            if let Some(field) = this.0.get_field(&name) {
                return crate::convert::to_lua(lua, field);
            }
            let object = this.0.clone();
            let method = name.clone();
            let function = lua.create_function(move |lua, args: Variadic<Value>| {
                if !matches!(object.type_name(), "GweSaveWriter" | "GweSaveReader") {
                    crate::vm::check_hook_access(lua)?;
                }
                // `obj:method(args)` passes the receiver as the first argument;
                // strip it when it is this very object so both call styles work.
                let skip_self = args
                    .first()
                    .is_some_and(|arg| is_same_host_object(arg, &object));
                let mut script_args = Vec::with_capacity(args.len());
                for arg in args.iter().skip(usize::from(skip_self)) {
                    script_args.push(crate::convert::from_lua(arg)?);
                }
                let result = object
                    .call_method(&method, &script_args)
                    .map_err(crate::convert::to_lua_err)?;
                crate::convert::to_lua(lua, result)
            })?;
            Ok(Value::Function(function))
        });
        methods.add_meta_method(MetaMethod::NewIndex, |lua, this, (key, value): (Value, Value)| {
            crate::vm::check_hook_access(lua)?;
            let name = match key {
                Value::String(s) => s.to_str()?.to_owned(),
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "{} fields are addressed by string, got {}",
                        this.0.type_name(),
                        other.type_name()
                    )))
                }
            };
            let script_value = crate::convert::from_lua(&value)?;
            if this.0.set_field(&name, &script_value) {
                Ok(())
            } else {
                Err(mlua::Error::runtime(format!(
                    "cannot assign `{name}` on {}",
                    this.0.type_name()
                )))
            }
        });
        methods.add_meta_method(MetaMethod::ToString, |_, this, ()| Ok(this.0.to_display()));
    }
}

/// Extracts `Vector` components from a Lua value that is either a `Vector`
/// userdata or a table with `x`/`y`/`z` numbers.
pub(crate) fn vector_from_lua(value: &Value) -> mlua::Result<Vector> {
    match value {
        Value::UserData(ud) => {
            if let Ok(v) = ud.borrow::<Vector>() {
                return Ok(*v);
            }
            Err(mlua::Error::runtime("expected a Vector userdata"))
        }
        Value::Table(t) => {
            let x: f32 = t.get("x")?;
            let y: f32 = t.get("y")?;
            let z: f32 = t.get("z")?;
            Ok(Vector::new(x, y, z))
        }
        other => Err(mlua::Error::runtime(format!(
            "expected a Vector or a table {{x, y, z}}, got {}",
            other.type_name()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_math() {
        let a = Vector::new(3.0, 4.0, 0.0);
        assert!((a.length() - 5.0).abs() < 1e-6);
        assert!((a.normalize().length() - 1.0).abs() < 1e-6);
        assert_eq!(Vector::ZERO.normalize(), Vector::ZERO);
        assert_eq!(a + Vector::new(1.0, 1.0, 1.0), Vector::new(4.0, 5.0, 1.0));
        assert!((Vector::new(1.0, 0.0, 0.0).cross(Vector::new(0.0, 1.0, 0.0)) - Vector::new(0.0, 0.0, 1.0)).length() < 1e-6);
    }

    #[test]
    fn entity_shares_state_between_clones() {
        let e = Entity::new(7, "stalker", Vector::new(1.0, 2.0, 3.0));
        let clone = e.clone();
        clone.set_name("bandit");
        assert_eq!(e.name(), "bandit");
        let pos = e.translate(Vector::new(0.0, 1.0, 0.0));
        assert_eq!(clone.position(), pos);
        assert!((pos.distance(Vector::new(1.0, 2.0, 3.0)) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn entity_object_exposes_fields() {
        let e = Entity::new(3, "npc", Vector::new(1.0, 0.0, 0.0));
        let obj = EntityObject(e.clone());
        assert_eq!(obj.get_field("id"), Some(ScriptValue::Int(3)));
        assert_eq!(obj.get_field("name"), Some(ScriptValue::Str("npc".into())));
        assert!(obj.set_field("name", &ScriptValue::Str("merc".into())));
        assert_eq!(e.name(), "merc");
        obj.call_method("translate", &[0.0.into(), 2.0.into(), 0.0.into()]).unwrap();
        assert_eq!(e.position(), Vector::new(1.0, 2.0, 0.0));
    }
}
