//! Mirror white list of the script store (`db.storage[id]` scalar fields).
//!
//! See [`super`] for the model: the keys follow the GW engine mirror
//! `xray-16/src/xrGame/addon_storage.cpp` plus the `db.actor` vitals and the
//! scalar record fields GW scripts actually write. Every entry carries its
//! expected [`MirrorKind`] and a default value ([`MirrorField::default_value`]).

use std::collections::BTreeMap;
use std::fmt;

use gwe_lua_api::ScriptScalar;

/// Expected type of a mirror field (used for [`MirrorField::default_value`]
/// and documentation; the store itself keeps whichever scalar was written).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MirrorKind {
    /// Boolean (`false` default).
    Bool,
    /// Integer (`0` default).
    Int,
    /// Floating-point number (`0.0` default, some vitals default to `1.0`).
    Float,
    /// String (`""` default).
    Str,
}

/// Default value of a mirror field before the first write.
#[derive(Clone, Copy, Debug, PartialEq)]
enum DefaultValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(&'static str),
}

/// One entry of the mirror white list.
#[derive(Clone, Copy, Debug)]
struct FieldSpec {
    key: &'static str,
    kind: MirrorKind,
    default: DefaultValue,
}

const fn bool_field(key: &'static str) -> FieldSpec {
    FieldSpec {
        key,
        kind: MirrorKind::Bool,
        default: DefaultValue::Bool(false),
    }
}

const fn int_field(key: &'static str) -> FieldSpec {
    FieldSpec {
        key,
        kind: MirrorKind::Int,
        default: DefaultValue::Int(0),
    }
}

const fn float_field(key: &'static str) -> FieldSpec {
    FieldSpec {
        key,
        kind: MirrorKind::Float,
        default: DefaultValue::Float(0.0),
    }
}

const fn str_field(key: &'static str) -> FieldSpec {
    FieldSpec {
        key,
        kind: MirrorKind::Str,
        default: DefaultValue::Str(""),
    }
}

const fn float_field_default(key: &'static str, default: f64) -> FieldSpec {
    FieldSpec {
        key,
        kind: MirrorKind::Float,
        default: DefaultValue::Float(default),
    }
}

/// White-listed mirror fields in a stable order (the order is the snapshot
/// order and the `gwe.script.field_keys()` order).
const FIELDS: &[FieldSpec] = &[
    // `db.actor` vitals (X-Ray actor properties; `health`/`power` map to
    // `gwe.actor` hp/stamina as well).
    float_field_default("health", 1.0),
    float_field("radiation"),
    float_field("bleeding"),
    float_field_default("power", 1.0),
    float_field_default("satiety", 1.0),
    float_field_default("psy_health", 1.0),
    // Entry fields of `db.storage[id]` (GW addon_storage.cpp + GW script fields).
    str_field("active_scheme"),
    str_field("active_section"),
    str_field("section_logic"),
    str_field("gulag_name"),
    int_field("stype"),
    int_field("activation_time"),
    int_field("enemy_id"),
    bool_field("danger_flag"),
    bool_field("heli_enemy_flag"),
    int_field("death_by_id"),
    str_field("script_combat_type"),
    str_field("__update_lane"),
    int_field("victim_surrender"),
    int_field("corpse_already_selected"),
    int_field("wounded_already_selected"),
    bool_field("rx_dont_shoot"),
    str_field("plugin_note"),
    bool_field("panicked"),
    bool_field("heli_dead"),
    int_field("state_target"),
    int_field("state_mgr_skip_until"),
    bool_field("monster_kick"),
    bool_field("monster_enemy_release"),
    str_field("monster_follow_mode"),
    float_field("monster_follow_x"),
    float_field("monster_follow_y"),
    float_field("monster_follow_z"),
    int_field("monster_follow_lvid"),
    int_field("monster_follow_gvid"),
    int_field("monster_follow_squad"),
    str_field("ini_filename"),
    bool_field("show_health"),
    bool_field("need_sleep"),
    int_field("check_sleep"),
    int_field("surge_timer"),
    int_field("hitted_by"),
    int_field("old_aim_time"),
    int_field("registred_camp"),
    str_field("debug_state"),
    // Scheme subtable fields (`db.storage[id].sub.field`).
    bool_field("meet.meet_set"),
    bool_field("meet.gtfo"),
    float_field("meet.dtimer"),
    bool_field("meet.commander_threat"),
    bool_field("meet.commander_threat_active"),
    float_field("meet.contact_distance"),
    str_field("meet.use"),
    int_field("meet.__last_update"),
    int_field("danger.danger_time"),
    float_field("danger.inertion"),
    int_field("danger.type"),
    bool_field("danger.danger_result"),
    bool_field("danger.script_danger_result"),
    int_field("danger.__danger_eval_expire"),
    int_field("danger.__script_danger_eval_expire"),
    int_field("danger.last_danger_type"),
    int_field("danger.last_danger_time"),
    int_field("danger.last_danger_object_id"),
    int_field("danger.last_eval_time"),
    bool_field("danger.last_eval_result"),
    bool_field("danger.last_script_candidate"),
    int_field("danger.last_script_danger_type"),
    int_field("danger.last_script_danger_time"),
    int_field("danger.last_script_danger_object_id"),
    int_field("danger.last_script_eval_time"),
    bool_field("danger.last_script_eval_result"),
    int_field("help_wounded.selected_id"),
    bool_field("help_wounded.help_wounded_enabled"),
    bool_field("help_wounded.scan_enabled"),
    int_field("gather_items.selected_id"),
    bool_field("gather_items.items_enabled"),
    bool_field("gather_items.cstackprevent"),
    int_field("corpse_detection.selected_corpse_id"),
    bool_field("corpse_detection.analse_mode"),
    bool_field("corpse_detection.enabled"),
    bool_field("corpse_detection.cstackprevent"),
    int_field("kill_wounded.selected_id"),
    bool_field("kill_wounded.scan_enabled"),
    int_field("kill_wounded.vertex_id"),
    int_field("kill_wounded.timer"),
    int_field("turn_on_campfire.selected_id"),
    float_field("overrides.min_post_combat_time"),
    float_field("overrides.max_post_combat_time"),
    str_field("smartcover.cover_name"),
    str_field("smartcover.loophole_name"),
    bool_field("combat.enabled"),
    str_field("combat.script_combat_type"),
    str_field("wounded.wound_state"),
    str_field("wounded.wound_fight"),
    bool_field("wounded.wounded_set"),
    bool_field("wounded.not_for_help"),
    str_field("wounded.enable_talk"),
    float_field("wounded.__hp_gate"),
    float_field("wounded.__psy_gate"),
    bool_field("rx_ff.__result"),
    int_field("rx_ff.__enemy_id"),
    float_field("post_combat_wait.timer"),
    bool_field("post_combat_wait.anim_active"),
    int_field("abuse.abused_until"),
    float_field("camper.radius"),
    bool_field("camper.locked"),
    bool_field("patrol.patrol_commander"),
    bool_field("animpoint.am_i_reached"),
    float_field("animpoint.reach_distance"),
    float_field("animpoint.point_x"),
    float_field("animpoint.point_y"),
    float_field("animpoint.point_z"),
    str_field("animpoint.current_action"),
    int_field("animpoint.point_gen"),
    bool_field("animpoint.started"),
    int_field("facer.target_id"),
    int_field("facer.check_time"),
    int_field("facer.abtime"),
    int_field("fight_from_cover.fight_from_point"),
    int_field("script_danger.danger_time"),
    float_field("script_danger.danger_inertion"),
    int_field("script_danger.who_id"),
    float_field("script_danger.pos_x"),
    float_field("script_danger.pos_y"),
    float_field("script_danger.pos_z"),
];

/// A white-listed mirror field (index into the [`MirrorField`] table).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MirrorField(u16);

impl MirrorField {
    /// Number of white-listed mirror fields.
    pub const COUNT: usize = FIELDS.len();

    /// All fields in their stable order.
    pub fn all() -> impl Iterator<Item = MirrorField> {
        (0..FIELDS.len()).map(|index| MirrorField(index as u16))
    }

    /// Field key (`"enemy_id"`, `"meet.gtfo"`, ...).
    pub fn key(self) -> &'static str {
        FIELDS[self.0 as usize].key
    }

    /// Expected kind of the field.
    pub fn kind(self) -> MirrorKind {
        FIELDS[self.0 as usize].kind
    }

    /// Default value of the field (for a typed native read of an unset field).
    pub fn default_value(self) -> ScriptScalar {
        match FIELDS[self.0 as usize].default {
            DefaultValue::Bool(value) => ScriptScalar::Bool(value),
            DefaultValue::Int(value) => ScriptScalar::Int(value),
            DefaultValue::Float(value) => ScriptScalar::Float(value),
            DefaultValue::Str(value) => ScriptScalar::Str(value.to_owned()),
        }
    }

    /// Parses a key (`"enemy_id"`, `"meet.gtfo"`); `None` for a key outside
    /// the white list.
    pub fn parse(key: &str) -> Option<MirrorField> {
        FIELDS
            .iter()
            .position(|spec| spec.key == key)
            .map(|index| MirrorField(index as u16))
    }

    /// Stable index of the field in the white list.
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for MirrorField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

/// All white-listed keys in their stable order.
pub fn mirror_keys() -> Vec<&'static str> {
    FIELDS.iter().map(|spec| spec.key).collect()
}

/// Scalar mirror of one script record: only white-listed fields are stored.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScriptFields {
    values: BTreeMap<MirrorField, ScriptScalar>,
}

impl ScriptFields {
    /// Empty mirror (no fields written).
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether no field is set.
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Number of set fields.
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Stored value of `field` (`None` when unset).
    pub fn get(&self, field: MirrorField) -> Option<&ScriptScalar> {
        self.values.get(&field)
    }

    /// Stored value or the documented default of the field.
    pub fn get_or_default(&self, field: MirrorField) -> ScriptScalar {
        self.values
            .get(&field)
            .cloned()
            .unwrap_or_else(|| field.default_value())
    }

    /// Sets (`Some`) or clears (`None`) a field; returns `false` when the
    /// value's type does not match the field kind (numbers are accepted for
    /// both integer and float fields, booleans for boolean fields, strings for
    /// string fields).
    pub fn set(&mut self, field: MirrorField, value: Option<ScriptScalar>) -> bool {
        match value {
            None => {
                self.values.remove(&field);
                true
            }
            Some(scalar) => {
                let compatible = match field.kind() {
                    MirrorKind::Bool => matches!(scalar, ScriptScalar::Bool(_)),
                    MirrorKind::Int => matches!(scalar, ScriptScalar::Int(_) | ScriptScalar::Float(_)),
                    MirrorKind::Float => {
                        matches!(scalar, ScriptScalar::Float(_) | ScriptScalar::Int(_))
                    }
                    MirrorKind::Str => matches!(scalar, ScriptScalar::Str(_)),
                };
                if matches!(field.key(), "health" | "power" | "bleeding" | "radiation" | "satiety" | "psy_health") {
                    let value = match scalar {
                        ScriptScalar::Int(n) => n as f64,
                        ScriptScalar::Float(n) => n,
                        _ => return false,
                    };
                    if !(0.0..=1.0).contains(&value) { return false; }
                }
                if !compatible {
                    return false;
                }
                self.values.insert(field, scalar);
                true
            }
        }
    }

    /// Sets (`Some`) or clears (`None`) a field by key; `false` for an unknown
    /// key or an incompatible scalar type.
    pub fn set_by_key(&mut self, key: &str, value: Option<ScriptScalar>) -> bool {
        match MirrorField::parse(key) {
            Some(field) => self.set(field, value),
            None => false,
        }
    }

    /// Value of `key` (`None` when unset or outside the white list).
    pub fn get_by_key(&self, key: &str) -> Option<ScriptScalar> {
        let field = MirrorField::parse(key)?;
        self.values.get(&field).cloned()
    }

    /// Iterates the set fields in the white-list order.
    pub fn iter(&self) -> impl Iterator<Item = (MirrorField, &ScriptScalar)> {
        self.values.iter().map(|(field, value)| (*field, value))
    }

    /// Clears every field.
    pub fn clear(&mut self) {
        self.values.clear();
    }
}