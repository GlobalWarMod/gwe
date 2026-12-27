//! Owner-tagged class registry (plan 45 §4.2, API-2a).
//!
//! The crate's existing [`ClassRegistry`] API is untouched. This module adds
//! a [`gwe_registry::Registry`] view over the same data so addons can register
//! or override `CSE_*` classes with an explicit owner, order and conflict
//! policy, and so aliases (CLSID texts) resolve through the registry:
//!
//! * [`ClassRegistries::builtin`] registers all **69** built-in classes from
//!   [`ClassRegistry::builtin`] as `Owner::Builtin("gwe-classes")` entries in
//!   the original parents-first order, plus one alias entry per 8-char CLSID
//!   text (`W_KNIFE ` → `cse_alife_item_weapon`).
//! * A CLSID text shared by two classes (`O_ACTOR ` of
//!   `cse_alife_creature_actor` and `cse_actor_mp`) stays with the **first**
//!   class in registry order, exactly like [`ClassRegistry::by_clsid_text`]:
//!   the alias of a later built-in class never replaces the alias of the
//!   earlier one. The decision is reported by
//!   [`ClassRegistries::diagnostics`] and no registration result is dropped
//!   silently (review 95 C3).
//! * [`ClassRegistries::lookup`] resolves a canonical class name
//!   (case-insensitive); [`ClassRegistries::resolve_alias`] maps an alias to
//!   its canonical name.
//! * [`class_value`] projects a [`ClassDef`] to a patchable
//!   [`gwe_registry::Value`] for `PatchLayer` data patches.
//!
//! Wiring `gwe.classes.*` / the Lua class layer onto this registry is API-2b.

use std::fmt;

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::{ClassDef, ClassRegistry};

/// Builtin provider id of the `CSE_*` class table.
pub const BUILTIN_PROVIDER: &str = "gwe-classes";

/// Diagnostic recorded while building the built-in registry tables: a
/// registration outcome is never dropped silently (review 95 C3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuiltinDiagnostic {
    /// The registry rejected the entry; the table keeps whatever it had.
    Rejected(RegistryError),
    /// Two built-in classes claim the same CLSID text: the first class in
    /// registry order (`kept`) owns the alias — the same winner as
    /// [`ClassRegistry::by_clsid_text`] — and the other (`ignored`) does not.
    SharedAlias {
        /// Normalized alias key (trimmed, lowercase).
        alias: String,
        /// Class that owns the alias.
        kept: String,
        /// Class that lists the same text but does not own the alias.
        ignored: String,
    },
}

impl fmt::Display for BuiltinDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BuiltinDiagnostic::Rejected(error) => write!(f, "{error}"),
            BuiltinDiagnostic::SharedAlias {
                alias,
                kept,
                ignored,
            } => write!(
                f,
                "class alias '{alias}' is shared by '{kept}' and '{ignored}'; '{kept}' keeps it (registry order)"
            ),
        }
    }
}

/// Owner-tagged class registry with alias lookup (plan 45 §4.2).
#[derive(Clone, Debug)]
pub struct ClassRegistries {
    /// Canonical classes keyed by lowercase Lua class name (`cse_*`).
    classes: Registry<String, ClassDef>,
    /// Alias (`W_KNIFE `, lowercased/trimmed) → canonical class name.
    aliases: Registry<String, String>,
    /// Registrations/diagnostics of the built-in tables (never dropped).
    diagnostics: Vec<BuiltinDiagnostic>,
}

impl Default for ClassRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl ClassRegistries {
    /// Empty registry (no classes, no aliases).
    pub fn empty() -> Self {
        Self {
            classes: Registry::new("classes"),
            aliases: Registry::new("class_aliases"),
            diagnostics: Vec::new(),
        }
    }

    /// Registry pre-populated with the built-in `CSE_*` classes and their
    /// CLSID aliases.
    pub fn builtin() -> Self {
        Self::from_class_registry(ClassRegistry::builtin())
    }

    /// Register every class of `source` and its CLSID-text aliases as builtin
    /// entries (dogfooding: builtins go through the same `register_ordered`
    /// path as addons). A shared CLSID text stays with the first class in
    /// registry order; every rejected or superseded registration is recorded
    /// in [`Self::diagnostics`].
    pub fn from_class_registry(source: &ClassRegistry) -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (index, def) in source.all().iter().enumerate() {
            let key = def.name.to_ascii_lowercase();
            if let Err(error) =
                out.classes
                    .register_ordered(key.clone(), *def, index as i32, &mut ctx)
            {
                out.diagnostics.push(BuiltinDiagnostic::Rejected(error));
            }
            for alias in source.clsid_texts(&key) {
                let alias_key = normalize_alias(alias);
                if alias_key.is_empty() {
                    continue;
                }
                // `O_ACTOR ` belongs to `cse_alife_creature_actor` and
                // `cse_actor_mp`; both are the same builtin owner, so a second
                // `register` would silently replace the first class (the
                // divergence review 95 C3 found). Keep the first class — the
                // `ClassRegistry::by_clsid_text` winner — and record the loser.
                if let Some(existing) = out.aliases.get(&alias_key) {
                    if existing != &key {
                        out.diagnostics.push(BuiltinDiagnostic::SharedAlias {
                            alias: alias_key,
                            kept: existing.clone(),
                            ignored: key.clone(),
                        });
                    }
                    continue;
                }
                if let Err(error) = out.aliases.register(alias_key, key.clone(), &mut ctx) {
                    out.diagnostics.push(BuiltinDiagnostic::Rejected(error));
                }
            }
        }
        out
    }

    /// Diagnostics collected while building the tables: rejected registrations
    /// and shared CLSID aliases. The bundled table reports the `O_ACTOR `
    /// text shared by `cse_alife_creature_actor` and `cse_actor_mp`.
    pub fn diagnostics(&self) -> &[BuiltinDiagnostic] {
        &self.diagnostics
    }

    /// Register (or override) one class definition in the context scope.
    pub fn register(
        &mut self,
        def: ClassDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.classes.register(key, def, ctx)
    }

    /// Register (or override) an alias (`alias` → `class_name`) in the context
    /// scope.
    pub fn register_alias(
        &mut self,
        alias: &str,
        class_name: &str,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        self.aliases
            .register(normalize_alias(alias), class_name.to_ascii_lowercase(), ctx)
    }

    /// Class by canonical name (ASCII case-insensitive).
    pub fn lookup(&self, name: &str) -> Option<&ClassDef> {
        self.classes.get(&name.to_ascii_lowercase())
    }

    /// Resolve an alias (CLSID text) to its canonical class name.
    pub fn resolve_alias(&self, alias: &str) -> Option<&str> {
        self.aliases
            .get(&normalize_alias(alias))
            .map(String::as_str)
    }

    /// Class referenced by an alias, if any.
    pub fn lookup_alias(&self, alias: &str) -> Option<&ClassDef> {
        let name = self.resolve_alias(alias)?;
        self.lookup(name)
    }

    /// True when `name` is registered as a canonical class.
    pub fn contains(&self, name: &str) -> bool {
        self.classes.contains(&name.to_ascii_lowercase())
    }

    /// Number of registered classes.
    pub fn len(&self) -> usize {
        self.classes.len()
    }

    /// True when no class is registered.
    pub fn is_empty(&self) -> bool {
        self.classes.is_empty()
    }

    /// Number of registered aliases.
    pub fn alias_count(&self) -> usize {
        self.aliases.len()
    }

    /// Underlying class registry.
    pub fn classes(&self) -> &Registry<String, ClassDef> {
        &self.classes
    }

    /// Mutable access to the class registry.
    pub fn classes_mut(&mut self) -> &mut Registry<String, ClassDef> {
        &mut self.classes
    }

    /// Underlying alias registry.
    pub fn aliases(&self) -> &Registry<String, String> {
        &self.aliases
    }

    /// Mutable access to the alias registry.
    pub fn aliases_mut(&mut self) -> &mut Registry<String, String> {
        &mut self.aliases
    }

    /// Owner of a class entry, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.classes
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every class/alias owned by `owner`. Returns `(classes, aliases)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize) {
        (self.classes.remove_owner(owner), self.aliases.remove_owner(owner))
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-classes`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-classes.classes", self)
    }
}

fn normalize_alias(alias: &str) -> String {
    alias.trim().to_ascii_lowercase()
}

/// Project a class definition to a patchable [`Value`] map (`name`, `parent`,
/// `clsid`, `script_class`, `category`).
pub fn class_value(def: &ClassDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.to_string())),
        (
            "parent",
            match def.parent {
                Some(parent) => Value::Str(parent.to_string()),
                None => Value::Null,
            },
        ),
        (
            "clsid",
            match def.clsid {
                Some(clsid) => Value::Int(i64::from(clsid)),
                None => Value::Null,
            },
        ),
        (
            "script_class",
            match def.script_class {
                Some(script) => Value::Str(script.to_string()),
                None => Value::Null,
            },
        ),
        ("category", Value::Str(def.category.as_str().to_string())),
    ])
}

#[cfg(test)]
mod tests {
    use gwe_registry::{
        AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, Scope, Value,
    };

    use super::*;
    use crate::{clsid_from_text, ClassRegistry};

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtins_cover_the_69_cse_classes_in_parents_first_order() {
        let builtin = ClassRegistry::builtin();
        let reg = ClassRegistries::builtin();
        assert_eq!(builtin.len(), 69);
        assert_eq!(reg.len(), builtin.len());
        assert_eq!(reg.len(), 69);
        let names: Vec<&str> = reg.classes().iter().map(|(k, _)| k.as_str()).collect();
        let expected: Vec<String> = builtin
            .all()
            .iter()
            .map(|d| d.name.to_ascii_lowercase())
            .collect();
        assert_eq!(names, expected);
        assert!(reg.contains("cse_abstract"));
        assert!(reg.contains("CSE_Alife_Item_Weapon"));
        assert!(reg.lookup("cse_abstract").is_some());
        assert!(reg.lookup("nope").is_none());
        let weapon = reg.lookup("cse_alife_item_weapon").unwrap();
        assert_eq!(weapon.parent, Some("cse_alife_item"));
        assert_eq!(weapon.script_class, Some("se_weapon"));
        assert_eq!(
            reg.owner_of("cse_alife_item_weapon"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.classes().conflicts().is_empty());
        assert!(reg.alias_count() > 20, "aliases: {}", reg.alias_count());
    }

    #[test]
    fn aliases_resolve_to_the_canonical_class() {
        let reg = ClassRegistries::builtin();
        assert_eq!(
            reg.resolve_alias("W_KNIFE "),
            Some("cse_alife_item_weapon")
        );
        assert_eq!(
            reg.resolve_alias("w_knife"),
            Some("cse_alife_item_weapon")
        );
        assert_eq!(
            reg.lookup_alias("W_KNIFE ").map(|d| d.name),
            Some("cse_alife_item_weapon")
        );
        assert!(reg.resolve_alias("ZZ_ZZZZZ").is_none());
    }

    #[test]
    fn shared_actor_clsid_alias_keeps_the_first_class_and_is_reported() {
        let base = ClassRegistry::builtin();
        let reg = ClassRegistries::builtin();
        // `O_ACTOR ` is listed by `cse_alife_creature_actor` (registered first)
        // and `cse_actor_mp`; both lookups agree with `ClassRegistry`.
        let expected = base.by_clsid_text("O_ACTOR ").map(|def| def.name);
        assert_eq!(expected, Some("cse_alife_creature_actor"));
        assert_eq!(reg.resolve_alias("O_ACTOR "), expected);
        assert_eq!(reg.resolve_alias("O_ACTOR"), expected);
        assert_eq!(reg.resolve_alias("o_actor"), expected);
        assert_eq!(reg.lookup_alias("O_ACTOR").map(|d| d.name), expected);
        assert_eq!(
            reg.lookup_alias("O_ACTOR").and_then(|def| def.clsid),
            base.by_clsid(clsid_from_text("O_ACTOR ")).and_then(|def| def.clsid),
            "alias and CLSID hash pick the same class"
        );
        // The shared alias is not silent: it is recorded as a diagnostic, and
        // no other built-in registration was rejected.
        assert_eq!(
            reg.diagnostics(),
            &[BuiltinDiagnostic::SharedAlias {
                alias: "o_actor".to_owned(),
                kept: "cse_alife_creature_actor".to_owned(),
                ignored: "cse_actor_mp".to_owned(),
            }]
        );
        // Every alias of every built-in class resolves to an existing class
        // (no dangling aliases) and the first winner is consistent.
        for def in base.all() {
            for text in base.clsid_texts(def.name) {
                let resolved = reg.resolve_alias(text);
                assert!(
                    resolved.and_then(|name| reg.lookup(name)).is_some(),
                    "alias `{text}` of {} has no target",
                    def.name
                );
                let from_base = base.by_clsid_text(text).map(|d| d.name);
                assert_eq!(
                    resolved,
                    from_base,
                    "alias `{text}` of {} resolves differently from by_clsid_text",
                    def.name
                );
            }
        }
    }

    #[test]
    fn addon_class_alias_add_and_remove_via_scope() {
        let mut reg = ClassRegistries::builtin();
        let before = reg.len();
        let mut ctx = Ctx::addon(addon());
        let def = ClassDef {
            name: "cse_gw_test_item",
            parent: Some("cse_alife_item"),
            clsid: None,
            script_class: Some("se_gw_test_item"),
            category: reg.lookup("cse_alife_item").unwrap().category,
        };
        assert_eq!(
            reg.register(def, &mut ctx).unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), before + 1);
        assert_eq!(
            reg.register_alias("GW_TEST", "cse_gw_test_item", &mut ctx)
                .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.lookup_alias("gw_test").map(|d| d.name), Some("cse_gw_test_item"));
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), (1, 1));
        assert_eq!(reg.len(), before);
        assert!(reg.resolve_alias("GW_TEST").is_none());
        assert!(reg.lookup("cse_alife_item_weapon").is_some());
    }

    #[test]
    fn conflict_policies_on_override_and_deny() {
        let mut reg = ClassRegistries::builtin();
        let original = *reg.lookup("cse_alife_item_weapon").unwrap();
        let mut ctx = Ctx::addon(addon());
        let mut changed = original;
        changed.script_class = Some("se_custom_weapon");
        // Default policy: replace + record conflict.
        assert_eq!(
            reg.register(changed, &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(
            reg.lookup("cse_alife_item_weapon").unwrap().script_class,
            Some("se_custom_weapon")
        );
        assert_eq!(reg.classes().conflicts().len(), 1);
        assert_eq!(
            reg.owner_of("cse_alife_item_weapon"),
            Some(&Owner::addon(addon()))
        );
        // Same owner replaces without a new conflict.
        assert_eq!(
            reg.register(original, &mut ctx).unwrap(),
            RegisterOutcome::ReplacedSameOwner
        );
        assert_eq!(reg.classes().conflicts().len(), 1);
        // Deny policy rejects a foreign duplicate.
        reg.classes_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(original, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
    }

    #[test]
    fn patch_layer_applies_and_rolls_back_a_class_record() {
        let reg = ClassRegistries::builtin();
        let def = reg.lookup("cse_alife_item_weapon").unwrap();
        let mut value = class_value(def);
        assert_eq!(
            value.get("script_class").and_then(Value::as_str),
            Some("se_weapon")
        );
        let mut layer = PatchLayer::new();
        let mut ctx = Ctx::addon(addon());
        layer.push_with_ctx(
            PatchTarget::field("classes", "cse_alife_item_weapon", "script_class"),
            PatchOp::Set(Value::Str("se_my_weapon".into())),
            &mut ctx,
        );
        let report = layer
            .apply_record("classes", "cse_alife_item_weapon", &mut value, &|_| true)
            .unwrap();
        assert_eq!(report.applied, 1);
        assert_eq!(
            value.get("script_class").and_then(Value::as_str),
            Some("se_my_weapon")
        );
        let before = value.clone();
        let mut bad = PatchLayer::new();
        bad.push_with_ctx(
            PatchTarget::field("classes", "cse_alife_item_weapon", "script_class"),
            PatchOp::Set(Value::Str("x".into())),
            &mut ctx,
        );
        bad.push_with_ctx(
            PatchTarget::field("classes", "cse_alife_item_weapon", "script_class"),
            PatchOp::Append(Value::Str("y".into())),
            &mut ctx,
        );
        assert!(bad
            .apply_record("classes", "cse_alife_item_weapon", &mut value, &|_| true)
            .is_err());
        assert_eq!(value, before, "rollback");
    }

    #[test]
    fn class_registries_are_send_sync_and_fit_the_hub() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ClassRegistries>();
        let hub = RegistryHub::new();
        let handle = ClassRegistries::builtin().into_hub(&hub).unwrap();
        assert_eq!(handle.name(), "gwe-classes.classes");
        assert_eq!(handle.read().len(), 69);
        assert!(hub.contains::<ClassRegistries>());
    }
}
