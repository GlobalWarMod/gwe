//! AI registries (plan 45 §4.6, API-2b).
//!
//! [`crate::scheme`] keeps owning the logic model (`Scheme`, `Selector`,
//! `LogicDb`, `SchemeRuntime`); this module adds owner-tagged
//! [`gwe_registry::Registry`] tables for the extension points of the crate:
//!
//! | registry | record | built-in entries (source) |
//! |---|---|---|
//! | `ai.schemes` | [`SchemeDef`] | 8 [`Scheme`] families of [`Scheme::ALL`] with the sections/rules of [`LogicDb::builtin`] |
//! | `ai.selectors` | [`SelectorDef`] | 8 legacy [`crate::scheme::Selector`] variants ([`LEGACY_SELECTORS`]) |
//! | `ai.evaluators` | [`EvaluatorDef`] | the same 8 legacy evaluators (`legacy = true`) |
//! | `ai.binders` | [`BinderDef`] | — (X-Ray binders are not implemented in `gwe-ai`; addons/plugins register them) |
//! | `ai.perception` | [`PerceptionDef`] | 8 channels of [`crate::scheme::SelectorInput`] |
//! | `ai.memory` | [`MemoryDef`] | 2 retention windows: `damage` = [`DAMAGE_RECENT_TICKS`], `heard` = [`HEARD_RECENT_TICKS`] |
//!
//! * Built-ins go through `register_ordered` with `Ctx::builtin("gwe-ai")`
//!   (dogfooding §7.5).
//! * `*_value` projections turn records into patchable
//!   [`gwe_registry::Value`] maps.
//! * [`AiRegistries::validate`] checks evaluator → selector references and
//!   binder masks.
//!
//! The Lua side (`gwe.ai.register_selector`, `gwe.ai.register_evaluator`,
//! `gwe.logic.*`) is wired to these registries in API-2b (application/Lua
//! integration).

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::scheme::{LogicDb, Scheme, DAMAGE_RECENT_TICKS, HEARD_RECENT_TICKS};

/// Builtin provider id of the AI layer.
pub const BUILTIN_PROVIDER: &str = "gwe-ai";

/// Registry name of the behaviour schemes.
pub const REGISTRY_SCHEMES: &str = "ai.schemes";
/// Registry name of the typed selectors.
pub const REGISTRY_SELECTORS: &str = "ai.selectors";
/// Registry name of the legacy evaluators.
pub const REGISTRY_EVALUATORS: &str = "ai.evaluators";
/// Registry name of the object binders.
pub const REGISTRY_BINDERS: &str = "ai.binders";
/// Registry name of the perception channels.
pub const REGISTRY_PERCEPTION: &str = "ai.perception";
/// Registry name of the memory retention windows.
pub const REGISTRY_MEMORY: &str = "ai.memory";

/// Names of the legacy [`crate::scheme::Selector`] variants in declaration order (`always`,
/// `distance_le`, `distance_ge`, `hp_pct_below`, `damaged_recent`,
/// `heard_recent`, `enemy_seen`, `timer_elapsed`). Every one returns a
/// boolean.
pub const LEGACY_SELECTORS: [&str; 8] = [
    "always",
    "distance_le",
    "distance_ge",
    "hp_pct_below",
    "damaged_recent",
    "heard_recent",
    "enemy_seen",
    "timer_elapsed",
];

/// Channels of [`crate::scheme::SelectorInput`] in declaration order
/// (`name`, `kind`); `tick`/`hz` are numbers, `enemy_seen` is a boolean.
const PERCEPTION_CHANNELS: [(&str, SelectorResultKind); 8] = [
    ("tick", SelectorResultKind::Number),
    ("hz", SelectorResultKind::Number),
    ("hp_pct", SelectorResultKind::Number),
    ("dist_to_goal", SelectorResultKind::Number),
    ("section_tick", SelectorResultKind::Number),
    ("last_damage_tick", SelectorResultKind::Number),
    ("last_heard_tick", SelectorResultKind::Number),
    ("enemy_seen", SelectorResultKind::Bool),
];

/// Kind of the value a selector / evaluator / perception channel yields
/// (plan 45 §4.6: bool / number / enum).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SelectorResultKind {
    /// Boolean predicate.
    Bool,
    /// Numeric value (distance, health percentage, tick, ...).
    Number,
    /// Enum value (a named variant of a scheme or agent state).
    Enum,
}

impl SelectorResultKind {
    /// Stable lower-case name (`bool`, `number`, `enum`).
    pub fn name(self) -> &'static str {
        match self {
            SelectorResultKind::Bool => "bool",
            SelectorResultKind::Number => "number",
            SelectorResultKind::Enum => "enum",
        }
    }
}

/// Behaviour scheme family (plan 45 §4.6 `SchemeRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SchemeDef {
    /// Family name (`walker`, `camper`, `patrol`, `sleeper`, `combat`,
    /// `meet`, `follow`, `mob_home`).
    pub name: String,
    /// Default section of the family ([`Scheme::default_section`]).
    pub default_section: String,
    /// Lower-case sections of the family known to the logic table.
    pub sections: Vec<String>,
    /// Number of switch rules attached to those sections.
    pub rules: usize,
}

/// Typed selector descriptor (plan 45 §4.6 `SelectorRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectorDef {
    /// Selector name (lower-case).
    pub name: String,
    /// Kind of the value the selector returns.
    pub result: SelectorResultKind,
    /// True when the selector is a pure function of the per-tick input
    /// snapshot, so its value may be cached for the whole tick.
    pub cache_per_tick: bool,
    /// Legacy [`crate::scheme::Selector`] variant mirrored by this selector, if any.
    pub legacy: Option<String>,
}

/// Legacy evaluator descriptor (plan 45 §4.6 `EvaluatorRegistry`,
/// `gwe.ai.register_evaluator` compatibility).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvaluatorDef {
    /// Evaluator name (lower-case).
    pub name: String,
    /// Kind of the value the evaluator returns.
    pub result: SelectorResultKind,
    /// True when the evaluator is one of the built-in legacy
    /// [`crate::scheme::Selector`] variants.
    pub legacy: bool,
}

/// Callback kinds of an object binder (X-Ray `CSE_Abstract` binder methods).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinderCallback {
    /// Object spawned into the online bubble.
    Spawn,
    /// Per-tick update.
    Update,
    /// Offline (ALife) update.
    Offline,
    /// Object destroyed / removed from the bubble.
    Destroy,
    /// Object state saved.
    Save,
}

impl BinderCallback {
    /// Stable lower-case name (`spawn`, `update`, `offline`, `destroy`,
    /// `save`).
    pub fn name(self) -> &'static str {
        match self {
            BinderCallback::Spawn => "spawn",
            BinderCallback::Update => "update",
            BinderCallback::Offline => "offline",
            BinderCallback::Destroy => "destroy",
            BinderCallback::Save => "save",
        }
    }
}

/// Object binder descriptor: section / class mask → callback kinds (plan 45
/// §4.6 `BinderRegistry`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinderDef {
    /// Binder name (lower-case).
    pub name: String,
    /// Section or class mask the binder applies to (lower-case; `*` is a
    /// wildcard).
    pub mask: String,
    /// Callback kinds the binder handles.
    pub callbacks: Vec<BinderCallback>,
}

/// Perception channel descriptor (a field of
/// [`crate::scheme::SelectorInput`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerceptionDef {
    /// Channel name (lower-case, e.g. `hp_pct`).
    pub name: String,
    /// Kind of the channel value.
    pub kind: SelectorResultKind,
}

/// Memory retention window descriptor: how many ticks a stimulus counts as
/// recent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryDef {
    /// Stimulus name (lower-case, e.g. `damage`).
    pub name: String,
    /// Retention window in ticks.
    pub window_ticks: u64,
}

/// Entry counts (and removed-entry counts) per AI registry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AiRegistryCounts {
    /// Behaviour schemes.
    pub schemes: usize,
    /// Typed selectors.
    pub selectors: usize,
    /// Legacy evaluators.
    pub evaluators: usize,
    /// Object binders.
    pub binders: usize,
    /// Perception channels.
    pub perception: usize,
    /// Memory retention windows.
    pub memory: usize,
}

impl AiRegistryCounts {
    /// Total number of records across every registry.
    pub fn total(&self) -> usize {
        self.schemes + self.selectors + self.evaluators + self.binders + self.perception + self.memory
    }
}

/// Inconsistency found by [`AiRegistries::validate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiRegistryIssue {
    /// A legacy evaluator has no typed selector with the same name.
    UnknownSelector {
        /// Evaluator name.
        evaluator: String,
    },
    /// A binder has an empty section/class mask.
    EmptyMask {
        /// Binder name.
        binder: String,
    },
}

/// Scheme descriptors of a logic table: one [`SchemeDef`] per [`Scheme`]
/// family in [`Scheme::ALL`] order, with the sections and rule count found in
/// `db`.
pub fn scheme_defs(db: &LogicDb) -> Vec<SchemeDef> {
    Scheme::ALL
        .iter()
        .map(|scheme| {
            let mut sections = Vec::new();
            let mut rules = 0usize;
            for section in db.sections() {
                if section.scheme == *scheme {
                    sections.push(section.name.to_ascii_lowercase());
                    rules += section.rules.len();
                }
            }
            SchemeDef {
                name: scheme.name().to_string(),
                default_section: scheme.default_section().to_string(),
                sections,
                rules,
            }
        })
        .collect()
}

/// Owner-tagged AI registries (plan 45 §4.6).
#[derive(Clone, Debug)]
pub struct AiRegistries {
    schemes: Registry<String, SchemeDef>,
    selectors: Registry<String, SelectorDef>,
    evaluators: Registry<String, EvaluatorDef>,
    binders: Registry<String, BinderDef>,
    perception: Registry<String, PerceptionDef>,
    memory: Registry<String, MemoryDef>,
}

impl Default for AiRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl AiRegistries {
    /// Empty registries (no built-in records).
    pub fn empty() -> Self {
        Self {
            schemes: Registry::new(REGISTRY_SCHEMES),
            selectors: Registry::new(REGISTRY_SELECTORS),
            evaluators: Registry::new(REGISTRY_EVALUATORS),
            binders: Registry::new(REGISTRY_BINDERS),
            perception: Registry::new(REGISTRY_PERCEPTION),
            memory: Registry::new(REGISTRY_MEMORY),
        }
    }

    /// Empty registries pre-populated with the built-in AI records
    /// ([`AiRegistries::register_builtins`]).
    pub fn with_builtins() -> Self {
        let mut out = Self::empty();
        out.register_builtins();
        out
    }

    /// Register the built-in AI records: the [`Scheme::ALL`] families of
    /// [`LogicDb::builtin`], the legacy [`crate::scheme::Selector`] variants as typed
    /// selectors and as legacy evaluators, the [`crate::scheme::SelectorInput`]
    /// channels and the `damage`/`heard` memory windows. Returns the number of
    /// registered records.
    pub fn register_builtins(&mut self) -> usize {
        let db = LogicDb::builtin();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        for (index, def) in scheme_defs(&db).into_iter().enumerate() {
            if self
                .schemes
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        for (index, name) in LEGACY_SELECTORS.iter().enumerate() {
            let def = SelectorDef {
                name: (*name).to_string(),
                result: SelectorResultKind::Bool,
                cache_per_tick: true,
                legacy: Some((*name).to_string()),
            };
            if self
                .selectors
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
            let evaluator = EvaluatorDef {
                name: (*name).to_string(),
                result: SelectorResultKind::Bool,
                legacy: true,
            };
            if self
                .evaluators
                .register_ordered(evaluator.name.clone(), evaluator, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        for (index, (name, kind)) in PERCEPTION_CHANNELS.iter().enumerate() {
            let def = PerceptionDef {
                name: (*name).to_string(),
                kind: *kind,
            };
            if self
                .perception
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        for (index, (name, window_ticks)) in [
            ("damage", DAMAGE_RECENT_TICKS),
            ("heard", HEARD_RECENT_TICKS),
        ]
        .into_iter()
        .enumerate()
        {
            let def = MemoryDef {
                name: name.to_string(),
                window_ticks,
            };
            if self
                .memory
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Register (or override) one scheme; the key is the lower-cased family
    /// name.
    pub fn register_scheme(
        &mut self,
        def: SchemeDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.schemes.register(key, def, ctx)
    }

    /// Register (or override) one typed selector; the key is the lower-cased
    /// selector name.
    pub fn register_selector(
        &mut self,
        def: SelectorDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.selectors.register(key, def, ctx)
    }

    /// Register (or override) one legacy evaluator; the key is the lower-cased
    /// evaluator name.
    pub fn register_evaluator(
        &mut self,
        def: EvaluatorDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.evaluators.register(key, def, ctx)
    }

    /// Register (or override) one binder; the key is the lower-cased binder
    /// name.
    pub fn register_binder(
        &mut self,
        def: BinderDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.binders.register(key, def, ctx)
    }

    /// Register (or override) one perception channel; the key is the
    /// lower-cased channel name.
    pub fn register_perception(
        &mut self,
        def: PerceptionDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.perception.register(key, def, ctx)
    }

    /// Register (or override) one memory window; the key is the lower-cased
    /// stimulus name.
    pub fn register_memory(
        &mut self,
        def: MemoryDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.memory.register(key, def, ctx)
    }

    /// Scheme by family name (ASCII case-insensitive).
    pub fn scheme(&self, name: &str) -> Option<&SchemeDef> {
        self.schemes.get(&name.to_ascii_lowercase())
    }

    /// Typed selector by name (ASCII case-insensitive).
    pub fn selector(&self, name: &str) -> Option<&SelectorDef> {
        self.selectors.get(&name.to_ascii_lowercase())
    }

    /// Legacy evaluator by name (ASCII case-insensitive).
    pub fn evaluator(&self, name: &str) -> Option<&EvaluatorDef> {
        self.evaluators.get(&name.to_ascii_lowercase())
    }

    /// Binder by name (ASCII case-insensitive).
    pub fn binder(&self, name: &str) -> Option<&BinderDef> {
        self.binders.get(&name.to_ascii_lowercase())
    }

    /// Perception channel by name (ASCII case-insensitive).
    pub fn perception_channel(&self, name: &str) -> Option<&PerceptionDef> {
        self.perception.get(&name.to_ascii_lowercase())
    }

    /// Memory window by stimulus name (ASCII case-insensitive).
    pub fn memory_window(&self, name: &str) -> Option<&MemoryDef> {
        self.memory.get(&name.to_ascii_lowercase())
    }

    /// Scheme registry.
    pub fn schemes(&self) -> &Registry<String, SchemeDef> {
        &self.schemes
    }

    /// Mutable access to the scheme registry.
    pub fn schemes_mut(&mut self) -> &mut Registry<String, SchemeDef> {
        &mut self.schemes
    }

    /// Selector registry.
    pub fn selectors(&self) -> &Registry<String, SelectorDef> {
        &self.selectors
    }

    /// Mutable access to the selector registry.
    pub fn selectors_mut(&mut self) -> &mut Registry<String, SelectorDef> {
        &mut self.selectors
    }

    /// Legacy evaluator registry.
    pub fn evaluators(&self) -> &Registry<String, EvaluatorDef> {
        &self.evaluators
    }

    /// Mutable access to the evaluator registry.
    pub fn evaluators_mut(&mut self) -> &mut Registry<String, EvaluatorDef> {
        &mut self.evaluators
    }

    /// Binder registry.
    pub fn binders(&self) -> &Registry<String, BinderDef> {
        &self.binders
    }

    /// Mutable access to the binder registry.
    pub fn binders_mut(&mut self) -> &mut Registry<String, BinderDef> {
        &mut self.binders
    }

    /// Perception channel registry.
    pub fn perception(&self) -> &Registry<String, PerceptionDef> {
        &self.perception
    }

    /// Mutable access to the perception channel registry.
    pub fn perception_mut(&mut self) -> &mut Registry<String, PerceptionDef> {
        &mut self.perception
    }

    /// Memory window registry.
    pub fn memory(&self) -> &Registry<String, MemoryDef> {
        &self.memory
    }

    /// Mutable access to the memory window registry.
    pub fn memory_mut(&mut self) -> &mut Registry<String, MemoryDef> {
        &mut self.memory
    }

    /// Entry counts per registry.
    pub fn counts(&self) -> AiRegistryCounts {
        AiRegistryCounts {
            schemes: self.schemes.len(),
            selectors: self.selectors.len(),
            evaluators: self.evaluators.len(),
            binders: self.binders.len(),
            perception: self.perception.len(),
            memory: self.memory.len(),
        }
    }

    /// Remove every record owned by `owner` (addon scope cleanup). Returns the
    /// number of removed records per registry.
    pub fn remove_owner(&mut self, owner: &Owner) -> AiRegistryCounts {
        AiRegistryCounts {
            schemes: self.schemes.remove_owner(owner),
            selectors: self.selectors.remove_owner(owner),
            evaluators: self.evaluators.remove_owner(owner),
            binders: self.binders.remove_owner(owner),
            perception: self.perception.remove_owner(owner),
            memory: self.memory.remove_owner(owner),
        }
    }

    /// Check the cross-registry references: every evaluator must have a typed
    /// selector with the same name and every binder needs a non-empty mask.
    pub fn validate(&self) -> Result<(), Vec<AiRegistryIssue>> {
        let mut issues = Vec::new();
        for (_, entry) in self.evaluators.iter() {
            if !self.selectors.contains(&entry.value.name) {
                issues.push(AiRegistryIssue::UnknownSelector {
                    evaluator: entry.value.name.clone(),
                });
            }
        }
        for (_, entry) in self.binders.iter() {
            if entry.value.mask.trim().is_empty() {
                issues.push(AiRegistryIssue::EmptyMask {
                    binder: entry.value.name.clone(),
                });
            }
        }
        if issues.is_empty() {
            Ok(())
        } else {
            Err(issues)
        }
    }

    /// Move the registries into a shared [`RegistryHub`] under
    /// `gwe-ai.registries`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-ai.registries", self)
    }
}

/// Project a scheme family to a patchable [`Value`] map (`name`,
/// `default_section`, `sections`, `rules`).
pub fn scheme_value(def: &SchemeDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("default_section", Value::Str(def.default_section.clone())),
        ("sections", Value::List(def.sections.iter().cloned().map(Value::Str).collect())),
        ("rules", Value::Int(def.rules as i64)),
    ])
}

/// Project a typed selector to a patchable [`Value`] map (`name`, `result`,
/// `cache_per_tick`, `legacy`).
pub fn selector_value(def: &SelectorDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("result", Value::Str(def.result.name().to_string())),
        ("cache_per_tick", Value::Bool(def.cache_per_tick)),
        ("legacy", def.legacy.clone().map(Value::Str).unwrap_or(Value::Null)),
    ])
}

/// Project a legacy evaluator to a patchable [`Value`] map (`name`, `result`,
/// `legacy`).
pub fn evaluator_value(def: &EvaluatorDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("result", Value::Str(def.result.name().to_string())),
        ("legacy", Value::Bool(def.legacy)),
    ])
}

/// Project a binder to a patchable [`Value`] map (`name`, `mask`,
/// `callbacks`).
pub fn binder_value(def: &BinderDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("mask", Value::Str(def.mask.clone())),
        (
            "callbacks",
            Value::List(
                def.callbacks
                    .iter()
                    .map(|callback| Value::Str(callback.name().to_string()))
                    .collect(),
            ),
        ),
    ])
}

/// Project a perception channel to a patchable [`Value`] map (`name`, `kind`).
pub fn perception_value(def: &PerceptionDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("kind", Value::Str(def.kind.name().to_string())),
    ])
}

/// Project a memory window to a patchable [`Value`] map (`name`,
/// `window_ticks`).
pub fn memory_value(def: &MemoryDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("window_ticks", Value::Int(def.window_ticks as i64)),
    ])
}
