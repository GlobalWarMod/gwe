//! `Value` projections and `Patchable` adapters of the attachment records.
//!
//! API-2a compatible: every record projects to a [`Value`] map that a
//! [`gwe_registry::PatchLayer`] can patch (`<registry>:<id>[.<field>]`), and
//! [`AttachmentDef`], [`MountTypeDef`] and [`WeaponSockets`] also implement
//! [`Patchable`] so [`gwe_registry::Registry::patch`] works directly. A patch
//! that changes the type of a field is rejected with a [`PatchError`] and the
//! record stays untouched (transactional `Registry::patch`).

use gwe_registry::{PatchError, PatchOp, PatchResult, Patchable, Value};

use crate::attachment::defs::{AttachmentDef, DefaultAddon, MountTypeDef, WeaponSockets};
use crate::attachment::types::*;

fn type_error(field: &'static str, value: &Value) -> PatchError {
    PatchError::NotAMap { op: field, found: value.type_name() }
}

fn list_error(field: &'static str, value: &Value) -> PatchError {
    PatchError::NotAList { op: field, found: value.type_name() }
}

fn opt_str(value: &Value) -> Option<String> {
    match value {
        Value::Str(s) => Some(s.clone()),
        _ => None,
    }
}

fn str_list(value: &Value) -> Result<Vec<String>, PatchError> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::List(items) => items
            .iter()
            .map(|item| match item {
                Value::Str(s) => Ok(s.clone()),
                other => Err(list_error("list", other)),
            })
            .collect(),
        other => Err(list_error("list", other)),
    }
}

fn opt_str_list(value: &Value) -> Result<Option<Vec<String>>, PatchError> {
    match value {
        Value::Null => Ok(None),
        other => Ok(Some(str_list(other)?)),
    }
}

fn str_list_value(items: &[String]) -> Value {
    Value::List(items.iter().cloned().map(Value::Str).collect())
}

fn opt_str_list_value(items: &Option<Vec<String>>) -> Value {
    match items {
        Some(list) => str_list_value(list),
        None => Value::Null,
    }
}

fn transform_value(t: &Transform) -> Value {
    let mut items: Vec<Value> = Vec::with_capacity(6);
    items.extend(t.pos.iter().map(|v| Value::Float(f64::from(*v))));
    items.extend(t.rot.iter().map(|v| Value::Float(f64::from(*v))));
    Value::List(items)
}

fn transform_from_value(field: &'static str, value: &Value) -> Result<Transform, PatchError> {
    let list = value.as_list().ok_or_else(|| list_error(field, value))?;
    if list.len() != 6 {
        return Err(list_error(field, value));
    }
    let mut nums = [0.0f32; 6];
    for (i, item) in list.iter().enumerate() {
        nums[i] = item.as_f64().ok_or_else(|| type_error(field, item))? as f32;
    }
    Ok(Transform::new([nums[0], nums[1], nums[2]], [nums[3], nums[4], nums[5]]))
}

fn opt_transform_value(t: &Option<Transform>) -> Value {
    match t {
        Some(t) => transform_value(t),
        None => Value::Null,
    }
}

fn opt_transform_from_value(field: &'static str, value: &Value) -> Result<Option<Transform>, PatchError> {
    match value {
        Value::Null => Ok(None),
        other => Ok(Some(transform_from_value(field, other)?)),
    }
}

fn bool_from_value(field: &'static str, value: &Value) -> Result<bool, PatchError> {
    value.as_bool().ok_or_else(|| type_error(field, value))
}

fn f32_from_value(field: &'static str, value: &Value) -> Result<f32, PatchError> {
    match value {
        Value::Float(v) => Ok(*v as f32),
        Value::Int(v) => Ok(*v as f32),
        other => Err(type_error(field, other)),
    }
}

fn i64_from_value(field: &'static str, value: &Value) -> Result<i64, PatchError> {
    value.as_i64().ok_or_else(|| type_error(field, value))
}

fn opt_i64_from_value(field: &'static str, value: &Value) -> Result<Option<i64>, PatchError> {
    match value {
        Value::Null => Ok(None),
        other => Ok(Some(i64_from_value(field, other)?)),
    }
}

fn slot_conflict_value(c: &SlotConflict) -> Value {
    Value::map([
        ("occupy_groups", opt_str_list_value(&c.occupy_groups)),
        ("conflict_groups", opt_str_list_value(&c.conflict_groups)),
        (
            "conflict_mode",
            match c.conflict_mode {
                Some(m) => Value::Str(m.as_str().to_owned()),
                None => Value::Null,
            },
        ),
    ])
}

fn slot_conflict_from_value(value: &Value) -> Result<SlotConflict, PatchError> {
    if !matches!(value, Value::Map(_)) {
        return Err(type_error("conflict", value));
    }
    let field = |name: &str| value.get(name).cloned().unwrap_or(Value::Null);
    let mode = match field("conflict_mode") {
        Value::Null => None,
        Value::Str(s) => Some(ConflictMode::parse(&s)),
        other => return Err(type_error("conflict_mode", &other)),
    };
    Ok(SlotConflict {
        occupy_groups: opt_str_list(&field("occupy_groups"))?,
        conflict_groups: opt_str_list(&field("conflict_groups"))?,
        conflict_mode: mode,
    })
}

/// Project one socket to a patchable [`Value`] map.
pub fn socket_value(socket: &SocketDef) -> Value {
    Value::map([
        ("id", Value::Str(socket.id.clone())),
        ("mount", Value::Str(socket.mount.clone())),
        ("hud", transform_value(&socket.hud)),
        ("world", opt_transform_value(&socket.world)),
        ("bone", socket.bone.clone().map(Value::Str).unwrap_or(Value::Null)),
        (
            "second_bone",
            match &socket.second_bone {
                Some(second) => Value::map([
                    ("bone", Value::Str(second.bone.clone())),
                    ("offset", transform_value(&second.offset)),
                ]),
                None => Value::Null,
            },
        ),
        ("whitelist", opt_str_list_value(&socket.whitelist)),
        ("required", Value::Bool(socket.required)),
        ("ui_label", socket.ui_label.clone().map(Value::Str).unwrap_or(Value::Null)),
        ("conflict", slot_conflict_value(&socket.conflict)),
    ])
}

/// Decode a socket from a [`Value`] map produced by [`socket_value`].
pub fn socket_from_value(value: &Value) -> Result<SocketDef, PatchError> {
    if !matches!(value, Value::Map(_)) {
        return Err(type_error("socket", value));
    }
    let field = |name: &str| value.get(name).cloned().unwrap_or(Value::Null);
    let id = opt_str(&field("id")).ok_or_else(|| type_error("id", &field("id")))?;
    let mount = opt_str(&field("mount")).unwrap_or_else(|| MOUNT_NONE.to_owned());
    let hud = match field("hud") {
        Value::Null => Transform::ZERO,
        other => transform_from_value("hud", &other)?,
    };
    let second_bone = match field("second_bone") {
        Value::Null => None,
        Value::Map(_) => {
            let map = field("second_bone");
            let bone = opt_str(&map.get("bone").cloned().unwrap_or(Value::Null)).unwrap_or_default();
            let offset = match map.get("offset").cloned().unwrap_or(Value::Null) {
                Value::Null => Transform::ZERO,
                other => transform_from_value("offset", &other)?,
            };
            Some(SecondBone { bone, offset })
        }
        other => return Err(type_error("second_bone", &other)),
    };
    Ok(SocketDef {
        id,
        mount,
        hud,
        world: opt_transform_from_value("world", &field("world"))?,
        bone: opt_str(&field("bone")),
        second_bone,
        whitelist: opt_str_list(&field("whitelist"))?,
        required: bool_from_value("required", &field("required"))?,
        ui_label: opt_str(&field("ui_label")),
        conflict: slot_conflict_from_value(&field("conflict"))?,
    })
}

/// Project an attachment definition to a patchable [`Value`] map: `section`,
/// `kind`, `mount`, `provides`, `weight`, `cost`, `has_ort`, `inverted`,
/// `mag_type`, `grip_type`, `mag_size`, `occupy_groups`, `conflict_groups`,
/// `conflict_mode`, `hide_bones`, `show_bones`, `sockets`.
pub fn attachment_value(def: &AttachmentDef) -> Value {
    Value::map([
        ("section", Value::Str(def.section.clone())),
        ("kind", Value::Str(def.kind.as_str().to_owned())),
        ("mount", Value::Str(def.mount.clone())),
        ("provides", str_list_value(&def.provides)),
        ("weight", Value::Float(f64::from(def.weight))),
        ("cost", Value::Int(def.cost)),
        ("has_ort", Value::Bool(def.has_ort)),
        ("inverted", Value::Bool(def.inverted)),
        ("mag_type", def.mag_type.clone().map(Value::Str).unwrap_or(Value::Null)),
        ("grip_type", def.grip_type.clone().map(Value::Str).unwrap_or(Value::Null)),
        (
            "mag_size",
            def.mag_size.map(|v| Value::Int(i64::from(v))).unwrap_or(Value::Null),
        ),
        ("occupy_groups", str_list_value(&def.occupy_groups)),
        ("conflict_groups", str_list_value(&def.conflict_groups)),
        ("conflict_mode", Value::Str(def.conflict_mode.as_str().to_owned())),
        ("hide_bones", str_list_value(&def.hide_bones)),
        ("show_bones", str_list_value(&def.show_bones)),
        ("sockets", Value::List(def.sockets.iter().map(socket_value).collect())),
    ])
}

/// Copy the projected fields of `value` back into `def` (fields that are not
/// part of [`attachment_value`] are preserved).
pub fn apply_attachment_value(def: &mut AttachmentDef, value: &Value) -> Result<(), PatchError> {
    if !matches!(value, Value::Map(_)) {
        return Err(type_error("attachment", value));
    }
    let field = |name: &str| value.get(name).cloned().unwrap_or(Value::Null);
    if let Some(kind) = opt_str(&field("kind")) {
        def.kind = AddonKind::parse(&kind);
    }
    if let Some(mount) = opt_str(&field("mount")) {
        def.mount = mount.to_ascii_lowercase();
    }
    def.provides = str_list(&field("provides"))?;
    def.weight = f32_from_value("weight", &field("weight"))?;
    def.cost = i64_from_value("cost", &field("cost"))?;
    def.has_ort = bool_from_value("has_ort", &field("has_ort"))?;
    def.inverted = bool_from_value("inverted", &field("inverted"))?;
    def.mag_type = opt_str(&field("mag_type"));
    def.grip_type = opt_str(&field("grip_type"));
    def.mag_size = opt_i64_from_value("mag_size", &field("mag_size"))?.and_then(|v| u32::try_from(v).ok());
    def.occupy_groups = str_list(&field("occupy_groups"))?;
    def.conflict_groups = str_list(&field("conflict_groups"))?;
    if let Some(mode) = opt_str(&field("conflict_mode")) {
        def.conflict_mode = ConflictMode::parse(&mode);
    }
    def.hide_bones = str_list(&field("hide_bones"))?;
    def.show_bones = str_list(&field("show_bones"))?;
    match field("sockets") {
        Value::List(items) => {
            def.sockets = items
                .iter()
                .map(socket_from_value)
                .collect::<Result<Vec<_>, _>>()?;
        }
        other => return Err(list_error("sockets", &other)),
    }
    Ok(())
}

/// Project a mount type definition to a patchable [`Value`] map: `id`, `name`,
/// `accepts`, `legacy_code`.
pub fn mount_type_value(def: &MountTypeDef) -> Value {
    Value::map([
        ("id", Value::Str(def.id.clone())),
        ("name", Value::Str(def.name.clone())),
        ("accepts", str_list_value(&def.accepts)),
        (
            "legacy_code",
            def.legacy_code.map(|c| Value::Int(i64::from(c))).unwrap_or(Value::Null),
        ),
    ])
}

/// Copy the projected fields of `value` back into `def`.
pub fn apply_mount_type_value(def: &mut MountTypeDef, value: &Value) -> Result<(), PatchError> {
    if !matches!(value, Value::Map(_)) {
        return Err(type_error("mount", value));
    }
    let field = |name: &str| value.get(name).cloned().unwrap_or(Value::Null);
    if let Some(name) = opt_str(&field("name")) {
        def.name = name;
    }
    def.accepts = str_list(&field("accepts"))?;
    def.legacy_code = opt_i64_from_value("legacy_code", &field("legacy_code"))?.and_then(|v| u16::try_from(v).ok());
    Ok(())
}

fn default_addon_to_string(default: &DefaultAddon) -> String {
    if default.ort.is_right() {
        format!("{}={}|{}", default.key(), default.section, default.ort.as_str())
    } else {
        format!("{}={}", default.key(), default.section)
    }
}

/// Project a weapon socket table to a patchable [`Value`] map: `section`,
/// `use_attachment_system`, `sockets` (list of socket maps), `defaults`
/// (list of `key=section[|ort]` strings), `world_offset`.
pub fn weapon_sockets_value(ws: &WeaponSockets) -> Value {
    Value::map([
        ("section", Value::Str(ws.section.clone())),
        ("use_attachment_system", Value::Bool(ws.use_attachment_system)),
        ("sockets", Value::List(ws.sockets.iter().map(socket_value).collect())),
        (
            "defaults",
            Value::List(
                ws.defaults
                    .iter()
                    .map(|d| Value::Str(default_addon_to_string(d)))
                    .collect(),
            ),
        ),
        (
            "world_offset",
            match ws.world_offset {
                Some(v) => Value::List(v.iter().map(|f| Value::Float(f64::from(*f))).collect()),
                None => Value::Null,
            },
        ),
    ])
}

/// Copy the projected fields of `value` back into `ws`.
pub fn apply_weapon_sockets_value(ws: &mut WeaponSockets, value: &Value) -> Result<(), PatchError> {
    if !matches!(value, Value::Map(_)) {
        return Err(type_error("weapon", value));
    }
    let field = |name: &str| value.get(name).cloned().unwrap_or(Value::Null);
    ws.use_attachment_system = bool_from_value("use_attachment_system", &field("use_attachment_system"))?;
    match field("sockets") {
        Value::List(items) => {
            ws.sockets = items
                .iter()
                .map(socket_from_value)
                .collect::<Result<Vec<_>, _>>()?;
        }
        other => return Err(list_error("sockets", &other)),
    }
    match field("defaults") {
        Value::List(items) => {
            let mut defaults = Vec::with_capacity(items.len());
            for item in &items {
                let text = item.as_str().ok_or_else(|| type_error("defaults", item))?;
                let (key, val) = text
                    .split_once('=')
                    .ok_or_else(|| PatchError::InvalidTarget(text.to_owned()))?;
                let parsed = DefaultAddon::parse_key(key, val)
                    .map_err(|_| PatchError::InvalidTarget(text.to_owned()))?;
                defaults.push(parsed);
            }
            ws.defaults = defaults;
        }
        other => return Err(list_error("defaults", &other)),
    }
    ws.world_offset = match field("world_offset") {
        Value::Null => None,
        Value::List(items) if items.len() == 4 => {
            let mut nums = [0.0f32; 4];
            for (i, item) in items.iter().enumerate() {
                nums[i] = f32_from_value("world_offset", item)?;
            }
            Some(nums)
        }
        other => return Err(list_error("world_offset", &other)),
    };
    Ok(())
}

impl Patchable for AttachmentDef {
    fn apply_patch(&mut self, field: Option<&str>, op: &PatchOp) -> Result<PatchResult, PatchError> {
        let mut value = attachment_value(self);
        let result = gwe_registry::apply_op(&mut value, field, op)?;
        if result == PatchResult::Removed {
            return Ok(result);
        }
        apply_attachment_value(self, &value)?;
        Ok(result)
    }
}

impl Patchable for MountTypeDef {
    fn apply_patch(&mut self, field: Option<&str>, op: &PatchOp) -> Result<PatchResult, PatchError> {
        let mut value = mount_type_value(self);
        let result = gwe_registry::apply_op(&mut value, field, op)?;
        if result == PatchResult::Removed {
            return Ok(result);
        }
        apply_mount_type_value(self, &value)?;
        Ok(result)
    }
}

impl Patchable for WeaponSockets {
    fn apply_patch(&mut self, field: Option<&str>, op: &PatchOp) -> Result<PatchResult, PatchError> {
        let mut value = weapon_sockets_value(self);
        let result = gwe_registry::apply_op(&mut value, field, op)?;
        if result == PatchResult::Removed {
            return Ok(result);
        }
        apply_weapon_sockets_value(self, &value)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_roundtrips_through_value() {
        let mut socket = SocketDef::new("slot_1", MOUNT_PICATINNY)
            .with_hud(Transform::new([1.0, 2.0, 3.0], [0.0, 0.0, 1.5]));
        socket.bone = Some("addon_1".into());
        socket.required = true;
        socket.whitelist = Some(vec!["atch_a".into()]);
        socket.conflict.conflict_mode = Some(ConflictMode::Deny);
        let value = socket_value(&socket);
        let back = socket_from_value(&value).unwrap();
        assert_eq!(back, socket);
    }

    #[test]
    fn attachment_value_roundtrip_keeps_non_projected_fields() {
        let mut def = AttachmentDef::new("atch_x");
        def.mount = MOUNT_PICATINNY.into();
        def.weight = 0.25;
        def.cost = 100;
        def.scope = Some(ScopeParams::with_aim_bones());
        let mut value = attachment_value(&def);
        let result = gwe_registry::apply_op(&mut value, Some("cost"), &PatchOp::Set(Value::Int(500))).unwrap();
        assert_eq!(result, PatchResult::Modified);
        apply_attachment_value(&mut def, &value).unwrap();
        assert_eq!(def.cost, 500);
        assert!(def.scope.is_some(), "scope is not part of the projection");
        assert_eq!(def.weight, 0.25);
    }
}
