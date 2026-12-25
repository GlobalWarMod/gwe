//! CVar registry (plan 45 §4.11, API-2a): owner-tagged cvar definitions and
//! change hooks layered on [`gwe_registry::Registry`].
//!
//! The existing [`CVars`] API is untouched; this module is an additive view:
//!
//! * [`CVarRegistry`] holds every cvar definition as a `Registry<String,
//!   CVarDef>` entry keyed by the cvar name, with the owning provider
//!   (`Owner::Builtin("gwe-core")` for [`register_engine_cvars`], `Owner::Addon`
//!   for addon registrations). Builtins are registered through the same
//!   `register_ordered` call as addons (dogfooding, plan 45 §7.5), keeping the
//!   [`CVars::names`] order as the registry order.
//! * Change hooks: [`CVarRegistry::on_change`] records a per-cvar callback
//!   owned by the caller's scope; [`CVarRegistry::notify_change`] invokes the
//!   hooks in registration order. Hooks are removed by id or by owner
//!   ([`CVarRegistry::remove_owner`]).
//! * Data patches: [`cvar_value`] projects a definition to a
//!   [`gwe_registry::Value`] so a `PatchLayer` (or runtime `registry_patch`)
//!   can apply and roll back changes to a cvar record.
//!
//! Wiring `CVars::set` into [`CVarRegistry::notify_change`] and the console
//! `registry_list` / `registry_owner` commands is API-2b (`gwe-app`).

use std::fmt;
use std::sync::Arc;

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::cvars::{register_engine_cvars, CVarDef, CVars};

/// Builtin provider id of the engine cvar definitions.
pub const BUILTIN_PROVIDER: &str = "gwe-core";

/// Hook callback invoked when a cvar value changes: `(name, old, new)`.
type ChangeHookFn = Arc<dyn Fn(&str, &str, &str) + Send + Sync + 'static>;

/// One registered change hook.
#[derive(Clone)]
pub struct ChangeHook {
    /// Hook handle (`u64`), returned by [`CVarRegistry::on_change`].
    pub id: u64,
    /// Cvar name the hook watches (empty = every cvar).
    pub name: String,
    /// Owner from the registration scope.
    pub owner: Owner,
    /// Callback `(name, old, new)`.
    pub callback: ChangeHookFn,
}

impl fmt::Debug for ChangeHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChangeHook")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("owner", &self.owner)
            .finish()
    }
}

/// Registry of cvar definitions with owners and change hooks (plan 45 §4.11).
pub struct CVarRegistry {
    defs: Registry<String, CVarDef>,
    hooks: Vec<ChangeHook>,
    next_hook: u64,
}

impl Default for CVarRegistry {
    fn default() -> Self {
        Self::empty()
    }
}

impl fmt::Debug for CVarRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CVarRegistry")
            .field("defs", &self.defs.len())
            .field("hooks", &self.hooks.len())
            .field("version", &self.defs.version())
            .finish()
    }
}

impl CVarRegistry {
    /// Empty registry with no definitions and no hooks.
    pub fn empty() -> Self {
        Self {
            defs: Registry::new("cvars"),
            hooks: Vec::new(),
            next_hook: 0,
        }
    }

    /// Registry pre-populated with the built-in engine cvars
    /// ([`register_engine_cvars`]) owned by [`BUILTIN_PROVIDER`].
    pub fn with_engine_cvars() -> Self {
        let mut cvars = CVars::new();
        register_engine_cvars(&mut cvars);
        let mut reg = Self::empty();
        reg.register_builtins(&cvars);
        reg
    }

    /// Register every definition of `cvars` as a builtin entry (dogfooding:
    /// builtins go through the same `register_ordered` path as addons).
    /// Returns the number of registered definitions.
    pub fn register_builtins(&mut self, cvars: &CVars) -> usize {
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut count = 0usize;
        for (index, name) in cvars.names().into_iter().enumerate() {
            let Some(def) = cvars.def(name) else {
                continue;
            };
            let key = name.to_ascii_lowercase();
            if self
                .defs
                .register_ordered(key, def.clone(), index as i32, &mut ctx)
                .is_ok()
            {
                count += 1;
            }
        }
        count
    }

    /// Register (or override) one definition in the context scope. The key is
    /// the lower-cased cvar name.
    pub fn register(
        &mut self,
        def: CVarDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.defs.register(key, def, ctx)
    }

    /// Definition by name (ASCII case-insensitive).
    pub fn lookup(&self, name: &str) -> Option<&CVarDef> {
        self.defs.get(&name.to_ascii_lowercase())
    }

    /// Owner of a registered cvar definition.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.defs
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Registered cvar names in registry order (builtins keep the
    /// [`CVars::names`] order).
    pub fn names(&self) -> Vec<&str> {
        self.defs.iter().map(|(key, _)| key.as_str()).collect()
    }

    /// Number of registered definitions.
    pub fn len(&self) -> usize {
        self.defs.len()
    }

    /// True when no definition is registered.
    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }

    /// Underlying typed registry (for `registry_list` diagnostics, patch
    /// layers and snapshots).
    pub fn defs(&self) -> &Registry<String, CVarDef> {
        &self.defs
    }

    /// Mutable access to the underlying registry.
    pub fn defs_mut(&mut self) -> &mut Registry<String, CVarDef> {
        &mut self.defs
    }

    /// Register a change hook for `name` (empty = every cvar) in the context
    /// scope. Returns the hook id.
    pub fn on_change(
        &mut self,
        name: &str,
        ctx: &mut Ctx,
        callback: impl Fn(&str, &str, &str) + Send + Sync + 'static,
    ) -> u64 {
        self.next_hook += 1;
        let id = self.next_hook;
        self.hooks.push(ChangeHook {
            id,
            name: name.to_ascii_lowercase(),
            owner: ctx.owner().clone(),
            callback: Arc::new(callback),
        });
        id
    }

    /// Remove one change hook by id.
    pub fn remove_hook(&mut self, id: u64) -> bool {
        let before = self.hooks.len();
        self.hooks.retain(|hook| hook.id != id);
        self.hooks.len() != before
    }

    /// Number of registered change hooks.
    pub fn hook_count(&self) -> usize {
        self.hooks.len()
    }

    /// Registered change hooks in registration order.
    pub fn hooks(&self) -> &[ChangeHook] {
        &self.hooks
    }

    /// Invoke every change hook watching `name` (or all cvars) with
    /// `(name, old, new)`.
    pub fn notify_change(&self, name: &str, old: &str, new: &str) {
        let key = name.to_ascii_lowercase();
        for hook in &self.hooks {
            if hook.name.is_empty() || hook.name == key {
                (hook.callback)(name, old, new);
            }
        }
    }

    /// Remove every definition and hook owned by `owner` (addon scope
    /// cleanup). Returns `(definitions, hooks)` removed.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize) {
        let defs = self.defs.remove_owner(owner);
        let hooks_before = self.hooks.len();
        self.hooks.retain(|hook| &hook.owner != owner);
        let hooks = hooks_before - self.hooks.len();
        (defs, hooks)
    }

    /// Move the registry into a shared [`RegistryHub`] under `gwe-core.cvars`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-core.cvars", self)
    }
}

/// Project a cvar definition to a patchable [`Value`] map (`name`, `default`,
/// `kind`, `help`, `archive`, `hidden`).
pub fn cvar_value(def: &CVarDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.to_string())),
        ("default", Value::Str(def.default.to_string())),
        ("kind", Value::Str(def.kind.describe())),
        ("help", Value::Str(def.help.to_string())),
        ("archive", Value::Bool(def.flags.archive)),
        ("hidden", Value::Bool(def.flags.hidden)),
    ])
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use gwe_registry::{
        AddonId, ConflictPolicy, Ctx, Owner, Patch, PatchLayer, PatchOp, PatchTarget, Registry,
        Scope, Value,
    };

    use super::*;
    use crate::cvars::{CVarDef, CVarFlags, CVarKind};

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtin_definitions_match_cvars_and_keep_order() {
        let mut cvars = CVars::new();
        register_engine_cvars(&mut cvars);
        let reg = CVarRegistry::with_engine_cvars();
        assert_eq!(reg.len(), cvars.len());
        assert!(reg.len() >= 80, "engine cvars: {}", reg.len());
        assert_eq!(reg.defs().len(), cvars.len());
        assert_eq!(reg.names(), cvars.names());
        let exposure = reg.lookup("r_exposure").expect("r_exposure");
        assert_eq!(exposure.default, "1.0");
        assert_eq!(reg.lookup("R_EXPOSURE").map(|d| d.name), Some("r_exposure"));
        assert_eq!(
            reg.owner_of("r_exposure"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.lookup("no_such_cvar").is_none());
        assert!(reg.defs().conflicts().is_empty());
    }

    #[test]
    fn foreign_override_deny_and_same_owner_replace() {
        let mut reg = CVarRegistry::with_engine_cvars();
        let before = reg.len();
        let mut ctx = Ctx::addon(addon());
        // Default policy: override + recorded conflict.
        let def = CVarDef::new("r_exposure", "2.0", CVarKind::Float { min: 0.05, max: 8.0 }, "addon");
        assert_eq!(
            reg.register(def.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(reg.len(), before);
        assert_eq!(reg.lookup("r_exposure").unwrap().default, "2.0");
        assert_eq!(reg.owner_of("r_exposure"), Some(&Owner::addon(addon())));
        assert_eq!(reg.defs().conflicts().len(), 1);
        // Same owner re-registers -> plain replace, no new conflict.
        assert_eq!(
            reg.register(def, &mut ctx).unwrap(),
            RegisterOutcome::ReplacedSameOwner
        );
        assert_eq!(reg.defs().conflicts().len(), 1);
        // Deny policy rejects a foreign duplicate.
        reg.defs_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(
                CVarDef::new("r_exposure", "3.0", CVarKind::Float { min: 0.05, max: 8.0 }, "x"),
                &mut Ctx::builtin("other"),
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
    }

    #[test]
    fn change_hooks_notify_and_cleanup_by_scope_and_id() {
        let mut reg = CVarRegistry::with_engine_cvars();
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::new(std::sync::Mutex::new(Vec::<(String, String, String)>::new()));
        let mut ctx = Ctx::addon(addon());
        let c = Arc::clone(&calls);
        let s = Arc::clone(&seen);
        let id = reg.on_change("r_exposure", &mut ctx, move |name, old, new| {
            c.fetch_add(1, Ordering::SeqCst);
            s.lock().unwrap().push((name.into(), old.into(), new.into()));
        });
        let mut any_ctx = Ctx::builtin("gwe-app");
        let any_calls = Arc::new(AtomicUsize::new(0));
        let ac = Arc::clone(&any_calls);
        let any_id = reg.on_change("", &mut any_ctx, move |_, _, _| {
            ac.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(reg.hook_count(), 2);
        reg.notify_change("r_exposure", "1", "2");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(any_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            &[("r_exposure".to_string(), "1".to_string(), "2".to_string())]
        );
        reg.notify_change("r_sky", "1", "0");
        assert_eq!(calls.load(Ordering::SeqCst), 1, "name filtered");
        assert_eq!(any_calls.load(Ordering::SeqCst), 2);
        // Owner cleanup removes the addon hook, not the builtin one.
        let mut scope = Scope::new(Owner::addon(addon()));
        scope.on_release(|| {});
        let (defs, hooks) = reg.remove_owner(scope.owner());
        assert_eq!((defs, hooks), (0, 1));
        assert_eq!(reg.hook_count(), 1);
        reg.notify_change("r_exposure", "2", "3");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // The addon hook was already dropped by owner cleanup; the builtin
        // hook is removed by its own id.
        assert!(!reg.remove_hook(id));
        assert!(reg.remove_hook(any_id));
        assert!(!reg.remove_hook(any_id));
    }

    #[test]
    fn addon_definition_added_and_removed_through_scope_owner() {
        let mut reg = CVarRegistry::with_engine_cvars();
        let before = reg.len();
        let mut ctx = Ctx::addon(addon());
        let def = CVarDef::new(
            "my_mod_quality",
            "2",
            CVarKind::Int { min: 0, max: 4 },
            "Addon quality level",
        )
        .flags(CVarFlags::new().archive());
        assert_eq!(reg.register(def, &mut ctx).unwrap(), RegisterOutcome::Inserted);
        assert_eq!(reg.len(), before + 1);
        assert_eq!(reg.lookup("my_mod_quality").unwrap().default, "2");
        let scope = Scope::new(Owner::addon(addon()));
        let (defs, _) = reg.remove_owner(scope.owner());
        assert_eq!(defs, 1);
        assert_eq!(reg.len(), before);
        assert!(reg.lookup("my_mod_quality").is_none());
        assert!(reg.owner_of("r_exposure").is_some(), "builtins stay");
    }

    #[test]
    fn patch_layer_applies_and_rolls_back_a_cvar_record() {
        let reg = CVarRegistry::with_engine_cvars();
        let def = reg.lookup("r_deferred").unwrap();
        let mut value = cvar_value(def);
        assert_eq!(
            value.get("default").and_then(Value::as_str),
            Some("0")
        );
        let mut layer = PatchLayer::new();
        let mut ctx = Ctx::addon(addon());
        layer.push_with_ctx(
            PatchTarget::field("cvars", "r_deferred", "default"),
            PatchOp::Set(Value::Str("1".into())),
            &mut ctx,
        );
        layer.push_with_ctx(
            PatchTarget::field("cvars", "r_deferred", "help"),
            PatchOp::Set(Value::Str("Patched help".into())),
            &mut ctx,
        );
        let report = layer.apply_record("cvars", "r_deferred", &mut value, &|_| true).unwrap();
        assert_eq!(report.applied, 2);
        assert_eq!(report.skipped, 0);
        assert_eq!(
            value.get("default").and_then(Value::as_str),
            Some("1")
        );
        assert_eq!(
            value.get("help").and_then(Value::as_str),
            Some("Patched help")
        );
        // Failing patch batch: rollback leaves the record untouched.
        let before = value.clone();
        let mut bad = PatchLayer::new();
        bad.push_with_ctx(
            PatchTarget::field("cvars", "r_deferred", "default"),
            PatchOp::Set(Value::Str("0".into())),
            &mut ctx,
        );
        bad.push_with_ctx(
            PatchTarget::field("cvars", "r_deferred", "default"),
            PatchOp::Append(Value::Int(1)),
            &mut ctx,
        );
        assert!(bad.apply_record("cvars", "r_deferred", &mut value, &|_| true).is_err());
        assert_eq!(value, before, "rollback");
    }

    #[test]
    fn registry_patch_records_foreign_conflicts_and_rolls_back() {
        let mut reg: Registry<String, Value> = Registry::new("sample");
        let mut base = Ctx::builtin(BUILTIN_PROVIDER);
        let initial = Value::map([("weight", Value::Float(1.0))]);
        assert_eq!(
            reg.register("entry".into(), initial, &mut base).unwrap(),
            RegisterOutcome::Inserted
        );
        let mut a = Ctx::addon(AddonId::parse("addon_a").unwrap());
        let outcome = reg
            .patch(
                &"entry".to_string(),
                PatchOp::Set(Value::Float(2.0)),
                &mut a,
            )
            .unwrap();
        assert!(!outcome.conflict);
        // Direct whole-value patch replaced the map; patch via field map again.
        let mut b = Ctx::addon(AddonId::parse("addon_b").unwrap());
        reg.patch(&"entry".to_string(), PatchOp::Set(Value::map([("weight", Value::Float(3.0))])), &mut a)
            .unwrap();
        let outcome = reg
            .patch(
                &"entry".to_string(),
                PatchOp::Set(Value::map([("weight", Value::Float(4.0))])),
                &mut b,
            )
            .unwrap();
        assert!(outcome.conflict, "foreign owner patch is recorded");
        assert_eq!(reg.conflicts().len(), 1);
        // Failing patch leaves the record untouched.
        let before = reg.get(&"entry".to_string()).cloned().unwrap();
        let err = reg
            .patch(
                &"entry".to_string(),
                PatchOp::Append(Value::Int(1)),
                &mut b,
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::Patch { .. }), "{err}");
        assert_eq!(reg.get(&"entry".to_string()), Some(&before));
        let _ = Patch::new(
            PatchTarget::new("sample", "entry"),
            PatchOp::Remove,
            Owner::Base,
        );
    }

    #[test]
    fn cvar_registry_is_send_sync_and_fits_the_hub() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CVarRegistry>();
        let hub = RegistryHub::new();
        let handle = CVarRegistry::with_engine_cvars().into_hub(&hub).unwrap();
        assert_eq!(handle.name(), "gwe-core.cvars");
        assert_eq!(handle.read().len(), CVarRegistry::with_engine_cvars().len());
        assert!(hub.contains::<CVarRegistry>());
        assert_eq!(hub.names().len(), 1);
        assert!(CVarRegistry::empty().into_hub(&hub).is_err());
    }
}
