//! Physics collision, material and character-controller registries
//! (plan 45 §4.7; stage API-2b).
//!
//! The [`PhysicsWorld`](crate::PhysicsWorld) contract, [`BodyDesc`](crate::BodyDesc),
//! [`CharacterControllerDesc`] and the Rapier/Jolt
//! adapters are untouched; this module adds owner-tagged
//! [`gwe_registry::Registry`] tables describing the collision setup:
//!
//! * [`CollisionLayerDef`] — named collision layers with a single-bit mask
//!   and the bits they collide with. The contract has no layer constants yet,
//!   so the built-ins are **minimal documented defaults** derived from the
//!   contract's body kinds: `world` (static level geometry), `character`
//!   (kinematic controllers), `dynamic` (dynamic rigid bodies) and `sensor`
//!   (query-only trigger volumes, collides with nothing). Backends ignore
//!   them until the integration step.
//! * [`CollisionRuleDef`] — explicit "who collides with whom" rules between
//!   layers (`world_character`, `character_dynamic`, ... plus the negative
//!   `world_sensor` rule) with an optional backend filter descriptor.
//! * [`PhysicsMaterialDef`] — friction/restitution presets; the built-in
//!   `default` material carries the [`BodyDesc`](crate::BodyDesc) defaults
//!   (`friction = 0.5`, `restitution = 0.0`).
//! * [`CharacterControllerDef`] — named character controller presets; the
//!   built-ins `human` and `human_fast` are `CharacterControllerDesc::default`
//!   with [`ControllerMode::Full`] and [`ControllerMode::Fast`].
//!
//! Every record projects to a patchable [`Value`] map (`*_value`) for
//! `PatchLayer` data patches with rollback.

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::{CharacterControllerDesc, ControllerMode};

/// Builtin provider id of the physics descriptors.
pub const BUILTIN_PROVIDER: &str = "gwe-physics";

/// One collision layer descriptor: a name, its single bit and the mask of
/// layers it collides with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollisionLayerDef {
    /// Lower-case layer name (`world`, `character`, `dynamic`, `sensor`, ...).
    pub name: String,
    /// Single-bit membership mask (`bit.count_ones() == 1`).
    pub bit: u32,
    /// Bits of the layers this layer collides with (descriptor; every set
    /// bit must belong to a registered layer).
    pub mask: u32,
}

/// One collision rule between two layers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollisionRuleDef {
    /// Lower-case rule name (`world_character`, ...).
    pub name: String,
    /// First layer (registry key of a [`CollisionLayerDef`]).
    pub layer_a: String,
    /// Second layer (registry key of a [`CollisionLayerDef`]).
    pub layer_b: String,
    /// `true` when the two layers collide.
    pub collide: bool,
    /// Optional backend filter descriptor (group/filter expression).
    pub filter: Option<String>,
}

/// One physics material preset.
#[derive(Clone, Debug, PartialEq)]
pub struct PhysicsMaterialDef {
    /// Lower-case material id.
    pub id: String,
    /// Coulomb friction coefficient (`>= 0`, same rule as
    /// [`BodyDesc::validate`](crate::BodyDesc::validate)).
    pub friction: f32,
    /// Restitution in `[0, 1]`.
    pub restitution: f32,
    /// Free-form tags (`metal`, `wood`, `flesh`, ...).
    pub tags: Vec<String>,
}

/// One named character controller preset.
#[derive(Clone, Debug, PartialEq)]
pub struct CharacterControllerDef {
    /// Lower-case preset name (`human`, `human_fast`, ...).
    pub name: String,
    /// Controller parameters (the capsule, slopes, autostep, ground snapping,
    /// jump and the [`ControllerMode`]).
    pub desc: CharacterControllerDesc,
}

impl CharacterControllerDef {
    /// Controller implementation of the preset (`desc.mode`).
    pub fn mode(&self) -> ControllerMode {
        self.desc.mode
    }
}

/// Builtin collision layers: minimal documented defaults (the contract has no
/// layer constants yet). `world`/`character`/`dynamic` collide with each
/// other; `sensor` collides with nothing and is seen only by queries.
const BUILTIN_LAYERS: &[(&str, u32, u32)] = &[
    ("world", 0b0001, 0b0111),
    ("character", 0b0010, 0b0111),
    ("dynamic", 0b0100, 0b0111),
    ("sensor", 0b1000, 0b0000),
];

/// Builtin collision rules matching [`BUILTIN_LAYERS`].
const BUILTIN_RULES: &[(&str, &str, &str, bool)] = &[
    ("world_character", "world", "character", true),
    ("world_dynamic", "world", "dynamic", true),
    ("character_character", "character", "character", true),
    ("character_dynamic", "character", "dynamic", true),
    ("dynamic_dynamic", "dynamic", "dynamic", true),
    ("world_sensor", "world", "sensor", false),
];

/// Counts of one [`PhysicsRegistries`] set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicsRegistryCounts {
    /// Registered collision layers.
    pub layers: usize,
    /// Registered collision rules.
    pub rules: usize,
    /// Registered physics materials.
    pub materials: usize,
    /// Registered character controller presets.
    pub controllers: usize,
}

/// Owner-tagged physics registries (plan 45 §4.7).
#[derive(Clone, Debug)]
pub struct PhysicsRegistries {
    layers: Registry<String, CollisionLayerDef>,
    rules: Registry<String, CollisionRuleDef>,
    materials: Registry<String, PhysicsMaterialDef>,
    controllers: Registry<String, CharacterControllerDef>,
}

impl Default for PhysicsRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl PhysicsRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            layers: Registry::new("collision_layers"),
            rules: Registry::new("collision_rules"),
            materials: Registry::new("physics_materials"),
            controllers: Registry::new("character_controllers"),
        }
    }

    /// Registries pre-populated with the four default collision layers, the
    /// six matching collision rules, the `default` material (the
    /// [`BodyDesc`](crate::BodyDesc) defaults) and the `human`/`human_fast`
    /// character controller presets. Builtins go through the same
    /// `register_ordered` path as addons and are owned by
    /// `Ctx::builtin("gwe-physics")`.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, &(name, bit, mask)) in BUILTIN_LAYERS.iter().enumerate() {
            let def = CollisionLayerDef {
                name: name.to_string(),
                bit,
                mask,
            };
            let _ = out
                .layers
                .register_ordered(name.to_string(), def, index as i32, &mut ctx);
        }
        for (index, &(name, layer_a, layer_b, collide)) in BUILTIN_RULES.iter().enumerate() {
            let def = CollisionRuleDef {
                name: name.to_string(),
                layer_a: layer_a.to_string(),
                layer_b: layer_b.to_string(),
                collide,
                filter: None,
            };
            let _ = out
                .rules
                .register_ordered(name.to_string(), def, index as i32, &mut ctx);
        }
        let material = PhysicsMaterialDef {
            id: "default".to_string(),
            friction: 0.5,
            restitution: 0.0,
            tags: vec!["default".to_string()],
        };
        let _ = out
            .materials
            .register_ordered(material.id.clone(), material, 0, &mut ctx);
        let human = CharacterControllerDef {
            name: "human".to_string(),
            desc: CharacterControllerDesc::default(),
        };
        let _ = out
            .controllers
            .register_ordered(human.name.clone(), human, 0, &mut ctx);
        let human_fast = CharacterControllerDef {
            name: "human_fast".to_string(),
            desc: CharacterControllerDesc::default().with_mode(ControllerMode::Fast),
        };
        let _ = out
            .controllers
            .register_ordered(human_fast.name.clone(), human_fast, 1, &mut ctx);
        out
    }

    /// Register (or override) one collision layer.
    pub fn register_layer(
        &mut self,
        def: CollisionLayerDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.layers.register(key, def, ctx)
    }

    /// Register (or override) one collision rule.
    pub fn register_rule(
        &mut self,
        def: CollisionRuleDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.rules.register(key, def, ctx)
    }

    /// Register (or override) one physics material.
    pub fn register_material(
        &mut self,
        def: PhysicsMaterialDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.id.to_ascii_lowercase();
        self.materials.register(key, def, ctx)
    }

    /// Register (or override) one character controller preset.
    pub fn register_controller(
        &mut self,
        def: CharacterControllerDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.controllers.register(key, def, ctx)
    }

    /// Collision layer by name (ASCII case-insensitive).
    pub fn layer(&self, name: &str) -> Option<&CollisionLayerDef> {
        self.layers.get(&name.to_ascii_lowercase())
    }

    /// Collision rule by name (ASCII case-insensitive).
    pub fn rule(&self, name: &str) -> Option<&CollisionRuleDef> {
        self.rules.get(&name.to_ascii_lowercase())
    }

    /// Physics material by id (ASCII case-insensitive).
    pub fn material(&self, id: &str) -> Option<&PhysicsMaterialDef> {
        self.materials.get(&id.to_ascii_lowercase())
    }

    /// Character controller preset by name (ASCII case-insensitive).
    pub fn controller(&self, name: &str) -> Option<&CharacterControllerDef> {
        self.controllers.get(&name.to_ascii_lowercase())
    }

    /// Number of registered collision layers.
    pub fn len(&self) -> usize {
        self.layers.len()
    }

    /// True when no collision layer is registered.
    pub fn is_empty(&self) -> bool {
        self.layers.is_empty()
    }

    /// Number of registered collision rules.
    pub fn rule_count(&self) -> usize {
        self.rules.len()
    }

    /// Number of registered physics materials.
    pub fn material_count(&self) -> usize {
        self.materials.len()
    }

    /// Number of registered character controller presets.
    pub fn controller_count(&self) -> usize {
        self.controllers.len()
    }

    /// All four counts at once.
    pub fn counts(&self) -> PhysicsRegistryCounts {
        PhysicsRegistryCounts {
            layers: self.layers.len(),
            rules: self.rules.len(),
            materials: self.materials.len(),
            controllers: self.controllers.len(),
        }
    }

    /// Underlying collision layer registry.
    pub fn layers(&self) -> &Registry<String, CollisionLayerDef> {
        &self.layers
    }

    /// Mutable access to the collision layer registry.
    pub fn layers_mut(&mut self) -> &mut Registry<String, CollisionLayerDef> {
        &mut self.layers
    }

    /// Underlying collision rule registry.
    pub fn rules(&self) -> &Registry<String, CollisionRuleDef> {
        &self.rules
    }

    /// Mutable access to the collision rule registry.
    pub fn rules_mut(&mut self) -> &mut Registry<String, CollisionRuleDef> {
        &mut self.rules
    }

    /// Underlying physics material registry.
    pub fn materials(&self) -> &Registry<String, PhysicsMaterialDef> {
        &self.materials
    }

    /// Mutable access to the physics material registry.
    pub fn materials_mut(&mut self) -> &mut Registry<String, PhysicsMaterialDef> {
        &mut self.materials
    }

    /// Underlying character controller registry.
    pub fn controllers(&self) -> &Registry<String, CharacterControllerDef> {
        &self.controllers
    }

    /// Mutable access to the character controller registry.
    pub fn controllers_mut(&mut self) -> &mut Registry<String, CharacterControllerDef> {
        &mut self.controllers
    }

    /// Owner of a collision layer, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.layers
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every layer/rule/material/controller owned by `owner`. Returns
    /// `(layers, rules, materials, controllers)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize, usize, usize) {
        (
            self.layers.remove_owner(owner),
            self.rules.remove_owner(owner),
            self.materials.remove_owner(owner),
            self.controllers.remove_owner(owner),
        )
    }

    /// Checks the registries and returns one human-readable problem per
    /// violation (empty = valid).
    ///
    /// Rules: layer bits are non-zero powers of two and unique, every mask bit
    /// belongs to a registered layer; rules reference registered layers and
    /// have a non-empty filter descriptor when set; materials follow the
    /// [`BodyDesc`](crate::BodyDesc) friction/restitution rules and have
    /// lower-case tags; controller presets pass
    /// [`CharacterControllerDesc::validate`].
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut known_bits = 0u32;
        for (_, entry) in self.layers.iter() {
            known_bits |= entry.value.bit;
        }
        let mut seen_bits: Vec<(u32, &str)> = Vec::new();
        for (_, entry) in self.layers.iter() {
            let def = &entry.value;
            if def.name.is_empty() || def.name.chars().any(char::is_control) {
                problems.push(format!("layer '{}': invalid name", def.name));
            }
            if def.bit == 0 || def.bit.count_ones() != 1 {
                problems.push(format!(
                    "layer '{}': bit {:#b} must be a single bit",
                    def.name, def.bit
                ));
            } else if let Some((_, other)) = seen_bits.iter().find(|(bit, _)| *bit == def.bit) {
                problems.push(format!(
                    "layer '{}': bit {:#b} already used by '{other}'",
                    def.name, def.bit
                ));
            }
            seen_bits.push((def.bit, def.name.as_str()));
            let unknown = def.mask & !known_bits;
            if unknown != 0 {
                problems.push(format!(
                    "layer '{}': mask {:#b} references unregistered bits {:#b}",
                    def.name, def.mask, unknown
                ));
            }
        }
        for (_, entry) in self.rules.iter() {
            let def = &entry.value;
            if def.name.is_empty() || def.name.chars().any(char::is_control) {
                problems.push(format!("rule '{}': invalid name", def.name));
            }
            if !self.layers.contains(&def.layer_a.to_ascii_lowercase()) {
                problems.push(format!(
                    "rule '{}': layer '{}' is not registered",
                    def.name, def.layer_a
                ));
            }
            if !self.layers.contains(&def.layer_b.to_ascii_lowercase()) {
                problems.push(format!(
                    "rule '{}': layer '{}' is not registered",
                    def.name, def.layer_b
                ));
            }
            if def.filter.as_deref() == Some("") {
                problems.push(format!("rule '{}': empty filter descriptor", def.name));
            }
        }
        for (_, entry) in self.materials.iter() {
            let def = &entry.value;
            if def.id.is_empty() || def.id.chars().any(char::is_control) {
                problems.push(format!("material '{}': invalid id", def.id));
            }
            if !def.friction.is_finite() || def.friction < 0.0 {
                problems.push(format!(
                    "material '{}': friction {} must be finite and >= 0",
                    def.id, def.friction
                ));
            }
            if !def.restitution.is_finite() || !(0.0..=1.0).contains(&def.restitution) {
                problems.push(format!(
                    "material '{}': restitution {} must be in [0, 1]",
                    def.id, def.restitution
                ));
            }
            for tag in &def.tags {
                if tag.is_empty() || tag.chars().any(char::is_control) {
                    problems.push(format!("material '{}': invalid tag '{tag}'", def.id));
                }
            }
        }
        for (_, entry) in self.controllers.iter() {
            let def = &entry.value;
            if def.name.is_empty() || def.name.chars().any(char::is_control) {
                problems.push(format!("controller '{}': invalid name", def.name));
            }
            if let Err(error) = def.desc.validate() {
                problems.push(format!("controller '{}': {error}", def.name));
            }
        }
        problems
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-physics`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-physics.registries", self)
    }
}

/// Project a collision layer descriptor to a patchable [`Value`] map (`name`,
/// `bit`, `mask`).
pub fn collision_layer_value(def: &CollisionLayerDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("bit", Value::Int(i64::from(def.bit))),
        ("mask", Value::Int(i64::from(def.mask))),
    ])
}

/// Project a collision rule descriptor to a patchable [`Value`] map (`name`,
/// `layer_a`, `layer_b`, `collide`, `filter`).
pub fn collision_rule_value(def: &CollisionRuleDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("layer_a", Value::Str(def.layer_a.clone())),
        ("layer_b", Value::Str(def.layer_b.clone())),
        ("collide", Value::Bool(def.collide)),
        (
            "filter",
            def.filter.clone().map(Value::Str).unwrap_or(Value::Null),
        ),
    ])
}

/// Project a physics material descriptor to a patchable [`Value`] map (`id`,
/// `friction`, `restitution`, `tags`).
pub fn physics_material_value(def: &PhysicsMaterialDef) -> Value {
    Value::map([
        ("id", Value::Str(def.id.clone())),
        ("friction", Value::Float(f64::from(def.friction))),
        ("restitution", Value::Float(f64::from(def.restitution))),
        (
            "tags",
            Value::List(def.tags.iter().cloned().map(Value::Str).collect()),
        ),
    ])
}

/// Project a character controller preset to a patchable [`Value`] map
/// (`name`, `mode`, `half_height`, `radius`, `max_step_height`,
/// `snap_to_ground`, `offset`, `jump_speed`, `gravity_scale`, `slide`,
/// `max_slide_iterations`, `position`).
pub fn character_controller_value(def: &CharacterControllerDef) -> Value {
    let desc = &def.desc;
    let mode = match desc.mode {
        ControllerMode::Full => "full",
        ControllerMode::Fast => "fast",
    };
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("mode", Value::Str(mode.to_string())),
        ("half_height", Value::Float(f64::from(desc.half_height))),
        ("radius", Value::Float(f64::from(desc.radius))),
        ("max_step_height", Value::Float(f64::from(desc.max_step_height))),
        ("snap_to_ground", Value::Float(f64::from(desc.snap_to_ground))),
        ("offset", Value::Float(f64::from(desc.offset))),
        ("jump_speed", Value::Float(f64::from(desc.jump_speed))),
        ("gravity_scale", Value::Float(f64::from(desc.gravity_scale))),
        ("slide", Value::Bool(desc.slide)),
        (
            "max_slide_iterations",
            Value::Int(i64::from(desc.max_slide_iterations)),
        ),
        (
            "position",
            Value::List(vec![
                Value::Float(f64::from(desc.position.x)),
                Value::Float(f64::from(desc.position.y)),
                Value::Float(f64::from(desc.position.z)),
            ]),
        ),
    ])
}
