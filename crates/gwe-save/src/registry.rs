//! Save section and save hook registries (plan 45 §4.13, §8.1; stage API-2b).
//!
//! The `GWESAVE\0` v1 container, the `Lua` section payload and the slot
//! manager are untouched; this module adds owner-tagged
//! [`gwe_registry::Registry`] tables describing which sections a save may
//! contain and which hooks run around save/load:
//!
//! * [`SaveRegistries::builtin`] registers the only section this crate owns —
//!   `Lua` ([`LUA_SECTION_NAME`], version [`LUA_SECTION_VERSION`], last in
//!   collect order per plan 45 §8.1) — and two hook descriptors that mirror
//!   the existing `gwe-lua-api::save::LuaSave` phases (`lua.on_save` in
//!   `pre_save`, `lua.on_load` in `post_load`). Application/world sections
//!   (`World/Sim`, `Player`, ...) belong to `gwe-app`/`gwe-world` and are not
//!   registered here.
//! * Section names are stored with their container spelling (`Lua`,
//!   `engine.rng`, `addon.<id>.<name>`); the registry key is the lower-cased
//!   name, so lookups are ASCII case-insensitive.
//! * Every record projects to a patchable [`Value`] map (`*_value`) for
//!   `PatchLayer` data patches with rollback.
//!
//! Writing sections into the container, applying migrations and running the
//! hooks from the application save loader are API-5.

use gwe_registry::{
    AddonId, Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef,
    RegisterOutcome, Value,
};

use crate::{
    LUA_SECTION_NAME, LUA_SECTION_VERSION, MAX_SECTION_BYTES, MAX_SECTION_NAME_BYTES,
    SECTION_FLAG_REQUIRED,
};

/// Builtin provider id of the save section/hook definitions.
pub const BUILTIN_PROVIDER: &str = "gwe-save";

/// Collect order of `engine.*` sections (first, plan 45 §8.1).
pub const ORDER_ENGINE: i32 = 0;
/// Collect order of `addon.*` sections (after `engine.*`, by addon rank).
pub const ORDER_ADDON: i32 = 1000;
/// Collect order of the `Lua` section (last, plan 45 §8.1).
pub const ORDER_LUA: i32 = 2000;

/// One declared section migration (`from` -> `to`, handled by `handler`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionMigration {
    /// Version the migration starts at (>= 1).
    pub from: u32,
    /// Version the migration produces (`from < to`).
    pub to: u32,
    /// Descriptor of the migration handler (`<id>.<name>` for addons).
    pub handler: String,
}

/// One save section descriptor: container name, payload version, required
/// flag, collect order, byte limit and migration chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SectionDef {
    /// Container section name with its exact spelling (`Lua`, `engine.rng`,
    /// `addon.<id>.<name>`).
    pub name: String,
    /// Payload format version written by the owner (`>= 1`).
    pub version: u32,
    /// `true` when the save cannot be applied without this section
    /// ([`SECTION_FLAG_REQUIRED`]).
    pub required: bool,
    /// Collect order (`ORDER_ENGINE` -> `ORDER_ADDON` -> `ORDER_LUA`).
    pub order: i32,
    /// Maximum payload bytes (≤ [`MAX_SECTION_BYTES`]).
    pub max_bytes: usize,
    /// Declared migrations, applied in ascending `from` order.
    pub migrations: Vec<SectionMigration>,
}

impl SectionDef {
    /// Section descriptor with the default order of `name`
    /// ([`default_order`]), `required = false`, no migrations and the
    /// container payload limit [`MAX_SECTION_BYTES`].
    pub fn new(name: impl Into<String>, version: u32) -> Self {
        let name = name.into();
        let order = default_order(&name);
        Self {
            name,
            version,
            required: false,
            order,
            max_bytes: MAX_SECTION_BYTES,
            migrations: Vec::new(),
        }
    }

    /// Container section flags ([`SECTION_FLAG_REQUIRED`] or `0`).
    pub fn flags(&self) -> u32 {
        if self.required {
            SECTION_FLAG_REQUIRED
        } else {
            0
        }
    }

    /// Registry key: the lower-cased section name.
    pub fn key(&self) -> String {
        self.name.to_ascii_lowercase()
    }

    /// `true` for an `addon.<id>.<name>` section.
    pub fn is_addon(&self) -> bool {
        self.name.to_ascii_lowercase().starts_with("addon.")
    }

    /// `true` for an `engine.<name>` section.
    pub fn is_engine(&self) -> bool {
        self.name.to_ascii_lowercase().starts_with("engine.")
    }
}

/// Default collect order of a section name: `engine.*` first, `Lua` last,
/// everything else (addon sections) in between.
pub fn default_order(name: &str) -> i32 {
    let lower = name.to_ascii_lowercase();
    if lower == LUA_SECTION_NAME.to_ascii_lowercase() {
        ORDER_LUA
    } else if lower.starts_with("engine.") {
        ORDER_ENGINE
    } else {
        ORDER_ADDON
    }
}

/// Checks a container section name against the container rules (non-empty,
/// at most [`MAX_SECTION_NAME_BYTES`] bytes, no control characters) plus the
/// reserved `base` name of plan 45 §8.1.
pub fn is_valid_section_name(name: &str) -> bool {
    if name.is_empty()
        || name.len() > MAX_SECTION_NAME_BYTES
        || name.chars().any(char::is_control)
    {
        return false;
    }
    !name.eq_ignore_ascii_case("base")
}

/// Checks the `addon.<id>.<name>` form of an addon section name (the `addon.`
/// prefix and the addon id must be lower-case, `AddonId` rules apply).
pub fn is_valid_addon_section_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("addon.") else {
        return false;
    };
    let Some((id, tail)) = rest.split_once('.') else {
        return false;
    };
    AddonId::is_valid(id) && !tail.is_empty() && !tail.chars().any(char::is_control)
}

/// Phase of a save hook (plan 45 §4.13, §8.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SaveHookPoint {
    /// Before the sections are collected (Lua `on_save` hooks run here).
    PreSave,
    /// After the save file was written.
    PostSave,
    /// Before the sections are decoded.
    PreLoad,
    /// After the world state was restored (Lua `on_load` hooks run here).
    PostLoad,
    /// Before a decoded section is applied.
    PreApply,
}

impl SaveHookPoint {
    /// Every hook point, in lifecycle order.
    pub const ALL: [SaveHookPoint; 5] = [
        SaveHookPoint::PreSave,
        SaveHookPoint::PostSave,
        SaveHookPoint::PreLoad,
        SaveHookPoint::PostLoad,
        SaveHookPoint::PreApply,
    ];

    /// Lower-case name for logs, schemas and patches.
    pub const fn name(self) -> &'static str {
        match self {
            SaveHookPoint::PreSave => "pre_save",
            SaveHookPoint::PostSave => "post_save",
            SaveHookPoint::PreLoad => "pre_load",
            SaveHookPoint::PostLoad => "post_load",
            SaveHookPoint::PreApply => "pre_apply",
        }
    }
}

/// One save hook descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaveHookDef {
    /// Hook name (`lua.on_save`, `addon.<id>.state`, ...).
    pub name: String,
    /// Lifecycle point of the hook.
    pub point: SaveHookPoint,
    /// Priority: the registry order, higher runs later (gwe-registry `Order`).
    pub priority: i32,
    /// Registry key of the section the hook belongs to, if any.
    pub section: Option<String>,
}

/// Builtin hook descriptors mirroring `gwe-lua-api::save::LuaSave`:
/// `collect_save_sections` runs in `pre_save`, `invoke_load_hooks` runs after
/// the world state was restored (`post_load`).
const BUILTIN_HOOKS: &[(&str, SaveHookPoint, i32, &str)] = &[
    ("lua.on_save", SaveHookPoint::PreSave, 0, "lua"),
    ("lua.on_load", SaveHookPoint::PostLoad, 0, "lua"),
];

/// Counts of one [`SaveRegistries`] set.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SaveRegistryCounts {
    /// Registered section descriptors.
    pub sections: usize,
    /// Registered save hooks.
    pub hooks: usize,
}

/// Owner-tagged save section and hook registries (plan 45 §4.13).
#[derive(Clone, Debug)]
pub struct SaveRegistries {
    sections: Registry<String, SectionDef>,
    hooks: Registry<String, SaveHookDef>,
}

impl Default for SaveRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl SaveRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            sections: Registry::new("save_sections"),
            hooks: Registry::new("save_hooks"),
        }
    }

    /// Registries pre-populated with the `Lua` section and the two `lua.*`
    /// hook descriptors. Builtins go through the same `register_ordered` path
    /// as addons and are owned by `Ctx::builtin("gwe-save")`.
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let lua = SectionDef {
            name: LUA_SECTION_NAME.to_string(),
            version: LUA_SECTION_VERSION,
            required: false,
            order: ORDER_LUA,
            max_bytes: MAX_SECTION_BYTES,
            migrations: Vec::new(),
        };
        let _ = out.sections.register_ordered(
            lua.key(),
            lua,
            ORDER_LUA,
            &mut ctx,
        );
        for (index, (name, point, priority, section)) in BUILTIN_HOOKS.iter().enumerate() {
            let def = SaveHookDef {
                name: (*name).to_string(),
                point: *point,
                priority: *priority,
                section: Some((*section).to_string()),
            };
            let _ = out
                .hooks
                .register_ordered(def.name.clone(), def, index as i32, &mut ctx);
        }
        out
    }

    /// Register (or override) one section descriptor. The key is the
    /// lower-cased section name and the order is [`SectionDef::order`].
    pub fn register_section(
        &mut self,
        def: SectionDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.key();
        let order = def.order;
        self.sections.register_ordered(key, def, order, ctx)
    }

    /// Register (or override) one save hook. The key is the lower-cased hook
    /// name and the order is [`SaveHookDef::priority`].
    pub fn register_hook(
        &mut self,
        def: SaveHookDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        let order = def.priority;
        self.hooks.register_ordered(key, def, order, ctx)
    }

    /// Section descriptor by name (ASCII case-insensitive).
    pub fn section(&self, name: &str) -> Option<&SectionDef> {
        self.sections.get(&name.to_ascii_lowercase())
    }

    /// Save hook by name (ASCII case-insensitive).
    pub fn hook(&self, name: &str) -> Option<&SaveHookDef> {
        self.hooks.get(&name.to_ascii_lowercase())
    }

    /// Number of registered section descriptors.
    pub fn len(&self) -> usize {
        self.sections.len()
    }

    /// True when no section descriptor is registered.
    pub fn is_empty(&self) -> bool {
        self.sections.is_empty()
    }

    /// Number of registered save hooks.
    pub fn hook_count(&self) -> usize {
        self.hooks.len()
    }

    /// Both counts at once.
    pub fn counts(&self) -> SaveRegistryCounts {
        SaveRegistryCounts {
            sections: self.sections.len(),
            hooks: self.hooks.len(),
        }
    }

    /// Underlying section registry.
    pub fn sections(&self) -> &Registry<String, SectionDef> {
        &self.sections
    }

    /// Mutable access to the section registry.
    pub fn sections_mut(&mut self) -> &mut Registry<String, SectionDef> {
        &mut self.sections
    }

    /// Underlying hook registry.
    pub fn hooks(&self) -> &Registry<String, SaveHookDef> {
        &self.hooks
    }

    /// Mutable access to the hook registry.
    pub fn hooks_mut(&mut self) -> &mut Registry<String, SaveHookDef> {
        &mut self.hooks
    }

    /// Owner of a section descriptor, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.sections
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every section and hook owned by `owner`. Returns
    /// `(sections, hooks)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize) {
        (
            self.sections.remove_owner(owner),
            self.hooks.remove_owner(owner),
        )
    }

    /// Checks the registries against the save rules and returns one
    /// human-readable problem per violation (empty = valid).
    ///
    /// Rules: section names pass [`is_valid_section_name`], `addon.*`
    /// sections use the `addon.<id>.<name>` form, `version >= 1`, `max_bytes`
    /// within `1..=MAX_SECTION_BYTES`, migrations go forward and stay within
    /// the section version; hooks reference a registered section and have a
    /// non-empty name.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (_, entry) in self.sections.iter() {
            let def = &entry.value;
            if !is_valid_section_name(&def.name) {
                problems.push(format!(
                    "section '{}': invalid name (1..={MAX_SECTION_NAME_BYTES} bytes, no control characters, not 'base')",
                    def.name
                ));
            }
            if def.is_addon() && !is_valid_addon_section_name(&def.name) {
                problems.push(format!(
                    "section '{}': addon sections must be named addon.<id>.<name>",
                    def.name
                ));
            }
            if def.version == 0 {
                problems.push(format!("section '{}': version must be >= 1", def.name));
            }
            if def.max_bytes == 0 || def.max_bytes > MAX_SECTION_BYTES {
                problems.push(format!(
                    "section '{}': max_bytes {} outside 1..={MAX_SECTION_BYTES}",
                    def.name, def.max_bytes
                ));
            }
            for migration in &def.migrations {
                if migration.from == 0 || migration.from >= migration.to {
                    problems.push(format!(
                        "section '{}': migration {} -> {} must satisfy 1 <= from < to",
                        def.name, migration.from, migration.to
                    ));
                }
                if migration.to > def.version {
                    problems.push(format!(
                        "section '{}': migration to version {} exceeds section version {}",
                        def.name, migration.to, def.version
                    ));
                }
                if migration.handler.is_empty() {
                    problems.push(format!(
                        "section '{}': migration {} -> {} has no handler",
                        def.name, migration.from, migration.to
                    ));
                }
            }
        }
        for (_, entry) in self.hooks.iter() {
            let def = &entry.value;
            if def.name.is_empty() || def.name.chars().any(char::is_control) {
                problems.push(format!("hook '{}': invalid name", def.name));
            }
            if let Some(section) = &def.section {
                if !self.sections.contains(section) {
                    problems.push(format!(
                        "hook '{}': section '{section}' is not registered",
                        def.name
                    ));
                }
            }
        }
        problems
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-save`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-save.registries", self)
    }
}

/// Project a section descriptor to a patchable [`Value`] map (`name`,
/// `version`, `required`, `flags`, `order`, `max_bytes`, `migrations`).
pub fn section_value(def: &SectionDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("version", Value::Int(i64::from(def.version))),
        ("required", Value::Bool(def.required)),
        ("flags", Value::Int(i64::from(def.flags()))),
        ("order", Value::Int(i64::from(def.order))),
        ("max_bytes", Value::Int(def.max_bytes as i64)),
        (
            "migrations",
            Value::List(
                def.migrations
                    .iter()
                    .map(|m| {
                        Value::map([
                            ("from", Value::Int(i64::from(m.from))),
                            ("to", Value::Int(i64::from(m.to))),
                            ("handler", Value::Str(m.handler.clone())),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

/// Project a save hook descriptor to a patchable [`Value`] map (`name`,
/// `point`, `priority`, `section`).
pub fn save_hook_value(def: &SaveHookDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        ("point", Value::Str(def.point.name().to_string())),
        ("priority", Value::Int(i64::from(def.priority))),
        (
            "section",
            def.section.clone().map(Value::Str).unwrap_or(Value::Null),
        ),
    ])
}
