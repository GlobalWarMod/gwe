//! Input action, context and group registries (plan 45 §4.10, API-2a).
//!
//! The crate's existing [`ActionId`] / [`BindingMap`] / [`ActionState`] APIs
//! are untouched. This module adds owner-tagged registries over the built-in
//! tables so addons can add actions, contexts and control groups:
//!
//! * [`InputRegistries::builtin`] registers the **26** [`ActionId`] actions
//!   (including `quick_save` / `quick_load`) with their default context,
//!   control group and default bindings taken from [`BindingMap::defaults`],
//!   the two built-in contexts (`gameplay`, `menu`) and the five built-in
//!   control groups.
//! * The context registry is an **open set**: addons register new contexts
//!   (e.g. `inventory`, `pda`, `rts`) with [`InputRegistries::register_context`]
//!   and reference them from new actions.
//! * [`action_value`] projects an action to a patchable [`gwe_registry::Value`]
//!   map for `PatchLayer` data patches.
//!
//! Wiring `gwe.input.register_action/group` and the binding map onto these
//! registries is API-2b.

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::{ActionId, BindingMap, Context};

/// Builtin provider id of the built-in action/context/group tables.
pub const BUILTIN_PROVIDER: &str = "gwe-input";

/// One semantic input action definition (plan 45 §4.10).
#[derive(Clone, Debug, PartialEq)]
pub struct ActionDef {
    /// Built-in enum id; `None` for actions registered by addons at runtime.
    pub id: Option<ActionId>,
    /// Stable snake_case action name (`move_forward`, `quick_save`, ...).
    pub name: String,
    /// Context that owns the default bindings (`gameplay` / `menu` / ...).
    pub default_context: String,
    /// Control group (`movement`, `interaction`, `combat`, `interface`,
    /// `system` or an addon group).
    pub group: String,
    /// True for UI navigation actions.
    pub ui: bool,
    /// Default bindings in text form (`KeyW`, `Shift+KeyS`, ...).
    pub default_bindings: Vec<String>,
}

/// One binding context definition (open set).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextDef {
    /// Context name (`gameplay`, `menu`, ...).
    pub name: String,
    /// Built-in enum counterpart; `None` for addon-defined contexts.
    pub builtin: Option<Context>,
}

/// One control group shown in the controls screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputGroupDef {
    /// Group id (`movement`, ...).
    pub name: String,
    /// Human-readable label.
    pub label: String,
    /// Display order (ascending).
    pub order: i32,
}

/// Built-in control groups: `(name, label, order)`.
const BUILTIN_GROUPS: &[(&str, &str, i32)] = &[
    ("movement", "Movement", 0),
    ("interaction", "Interaction", 1),
    ("combat", "Combat", 2),
    ("interface", "Interface", 3),
    ("system", "System", 4),
];

/// Control group of a built-in action.
fn group_of(action: ActionId) -> &'static str {
    match action {
        ActionId::MoveForward
        | ActionId::MoveBack
        | ActionId::MoveLeft
        | ActionId::MoveRight
        | ActionId::Jump
        | ActionId::Sprint
        | ActionId::Crouch => "movement",
        ActionId::Interact | ActionId::Use => "interaction",
        ActionId::Aim
        | ActionId::Fire
        | ActionId::Reload
        | ActionId::Flashlight
        | ActionId::ThrowGrenade => "combat",
        ActionId::Inventory
        | ActionId::UiAccept
        | ActionId::UiCancel
        | ActionId::UiUp
        | ActionId::UiDown
        | ActionId::UiLeft
        | ActionId::UiRight
        | ActionId::UiTab
        | ActionId::UiBackTab => "interface",
        ActionId::Pause | ActionId::QuickSave | ActionId::QuickLoad => "system",
    }
}

/// Action / context / group registries (plan 45 §4.10).
#[derive(Clone, Debug)]
pub struct InputRegistries {
    actions: Registry<String, ActionDef>,
    contexts: Registry<String, ContextDef>,
    groups: Registry<String, InputGroupDef>,
}

impl Default for InputRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl InputRegistries {
    /// Empty registries.
    pub fn empty() -> Self {
        Self {
            actions: Registry::new("input_actions"),
            contexts: Registry::new("input_contexts"),
            groups: Registry::new("input_groups"),
        }
    }

    /// Registries pre-populated with the built-in actions, contexts and groups
    /// (dogfooding: builtins are registered through the same `register` path
    /// as addons).
    pub fn builtin() -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        for (name, label, order) in BUILTIN_GROUPS {
            let _ = out.groups.register_ordered(
                (*name).to_string(),
                InputGroupDef {
                    name: (*name).to_string(),
                    label: (*label).to_string(),
                    order: *order,
                },
                *order,
                &mut ctx,
            );
        }
        for context in Context::ALL {
            let _ = out.contexts.register(
                context.name().to_string(),
                ContextDef {
                    name: context.name().to_string(),
                    builtin: Some(*context),
                },
                &mut ctx,
            );
        }
        let defaults = BindingMap::defaults();
        for (index, action) in ActionId::ALL.iter().enumerate() {
            let context = action.default_context();
            let bindings = defaults
                .bindings(*action, context)
                .iter()
                .map(ToString::to_string)
                .collect();
            let def = ActionDef {
                id: Some(*action),
                name: action.name().to_string(),
                default_context: context.name().to_string(),
                group: group_of(*action).to_string(),
                ui: action.is_ui(),
                default_bindings: bindings,
            };
            let _ = out.actions.register_ordered(
                action.name().to_string(),
                def,
                index as i32,
                &mut ctx,
            );
        }
        out
    }

    /// Register (or override) an action in the context scope. The key is the
    /// lower-cased action name.
    pub fn register_action(
        &mut self,
        def: ActionDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.actions.register(key, def, ctx)
    }

    /// Register (or override) a context in the context scope (open set).
    pub fn register_context(
        &mut self,
        def: ContextDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.contexts.register(key, def, ctx)
    }

    /// Register (or override) a control group in the context scope.
    pub fn register_group(
        &mut self,
        def: InputGroupDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = def.name.to_ascii_lowercase();
        self.groups.register(key, def, ctx)
    }

    /// Action by name (ASCII case-insensitive).
    pub fn lookup(&self, name: &str) -> Option<&ActionDef> {
        self.actions.get(&name.to_ascii_lowercase())
    }

    /// Action definition of a built-in [`ActionId`].
    pub fn action(&self, action: ActionId) -> Option<&ActionDef> {
        self.lookup(action.name())
    }

    /// Context by name (ASCII case-insensitive).
    pub fn context(&self, name: &str) -> Option<&ContextDef> {
        self.contexts.get(&name.to_ascii_lowercase())
    }

    /// Control group by name (ASCII case-insensitive).
    pub fn group(&self, name: &str) -> Option<&InputGroupDef> {
        self.groups.get(&name.to_ascii_lowercase())
    }

    /// Number of registered actions.
    pub fn len(&self) -> usize {
        self.actions.len()
    }

    /// True when no action is registered.
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    /// Number of registered contexts.
    pub fn context_count(&self) -> usize {
        self.contexts.len()
    }

    /// Number of registered control groups.
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }

    /// Underlying action registry.
    pub fn actions(&self) -> &Registry<String, ActionDef> {
        &self.actions
    }

    /// Mutable access to the action registry.
    pub fn actions_mut(&mut self) -> &mut Registry<String, ActionDef> {
        &mut self.actions
    }

    /// Underlying context registry.
    pub fn contexts(&self) -> &Registry<String, ContextDef> {
        &self.contexts
    }

    /// Mutable access to the context registry.
    pub fn contexts_mut(&mut self) -> &mut Registry<String, ContextDef> {
        &mut self.contexts
    }

    /// Underlying group registry.
    pub fn groups(&self) -> &Registry<String, InputGroupDef> {
        &self.groups
    }

    /// Mutable access to the group registry.
    pub fn groups_mut(&mut self) -> &mut Registry<String, InputGroupDef> {
        &mut self.groups
    }

    /// Owner of an action entry, if registered.
    pub fn owner_of(&self, name: &str) -> Option<&Owner> {
        self.actions
            .get_entry(&name.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every action/context/group owned by `owner`. Returns
    /// `(actions, contexts, groups)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize, usize) {
        (
            self.actions.remove_owner(owner),
            self.contexts.remove_owner(owner),
            self.groups.remove_owner(owner),
        )
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-input`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-input.actions", self)
    }
}

/// Project an action definition to a patchable [`Value`] map (`name`,
/// `default_context`, `group`, `ui`, `bindings`).
pub fn action_value(def: &ActionDef) -> Value {
    Value::map([
        ("name", Value::Str(def.name.clone())),
        (
            "default_context",
            Value::Str(def.default_context.clone()),
        ),
        ("group", Value::Str(def.group.clone())),
        ("ui", Value::Bool(def.ui)),
        (
            "bindings",
            Value::List(
                def.default_bindings
                    .iter()
                    .cloned()
                    .map(Value::Str)
                    .collect(),
            ),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use gwe_registry::{
        AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, Scope, Value,
    };

    use super::*;
    use crate::Context;

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    #[test]
    fn builtins_cover_26_actions_two_contexts_and_five_groups() {
        let reg = InputRegistries::builtin();
        assert_eq!(ActionId::ALL.len(), 26);
        assert_eq!(reg.len(), ActionId::ALL.len());
        assert_eq!(reg.context_count(), Context::ALL.len());
        assert_eq!(reg.context_count(), 2);
        assert_eq!(reg.group_count(), 5);
        assert!(reg.lookup("quick_save").is_some());
        assert!(reg.lookup("quick_load").is_some());
        assert_eq!(
            reg.lookup("quick_save").unwrap().id,
            Some(ActionId::QuickSave)
        );
        assert_eq!(
            reg.lookup("MOVE_FORWARD").map(|a| a.name.as_str()),
            Some("move_forward")
        );
        assert!(reg.lookup("nope").is_none());
        assert_eq!(
            reg.owner_of("jump"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.actions().conflicts().is_empty());
        // Every built-in action sits in a registered group and a registered
        // context; the group partition covers all 26 actions.
        let mut per_group = 0usize;
        for action in ActionId::ALL {
            let def = reg.action(*action).expect("builtin action definition");
            assert_eq!(def.id, Some(*action));
            assert!(reg.group(&def.group).is_some(), "{}", def.group);
            assert!(reg.context(&def.default_context).is_some());
            assert_eq!(
                def.default_context,
                action.default_context().name(),
                "{}",
                action.name()
            );
            assert_eq!(def.ui, action.is_ui());
            per_group += reg
                .groups()
                .iter()
                .find(|(name, _)| name.as_str() == def.group)
                .map(|_| 1)
                .unwrap_or(0);
        }
        assert_eq!(per_group, ActionId::ALL.len());
        let jump = reg.action(ActionId::Jump).unwrap();
        assert_eq!(jump.group, "movement");
        assert_eq!(jump.default_bindings, vec!["Space".to_string()]);
        assert!(!reg.action(ActionId::UiAccept).unwrap().default_bindings.is_empty());
        assert_eq!(
            reg.context("gameplay").and_then(|c| c.builtin),
            Some(Context::Gameplay)
        );
        assert_eq!(reg.group("system").unwrap().order, 4);
        assert_eq!(
            reg.actions()
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>(),
            ActionId::ALL
                .iter()
                .map(|a| a.name())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn context_open_set_and_addon_action_added_and_removed_via_scope() {
        let mut reg = InputRegistries::builtin();
        let mut ctx = Ctx::addon(addon());
        assert_eq!(
            reg.register_context(
                ContextDef {
                    name: "inventory".into(),
                    builtin: None,
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.context_count(), 3);
        assert_eq!(reg.context("INVENTORY").unwrap().builtin, None);
        let before = reg.len();
        assert_eq!(
            reg.register_action(
                ActionDef {
                    id: None,
                    name: "sort_inventory".into(),
                    default_context: "inventory".into(),
                    group: "interface".into(),
                    ui: false,
                    default_bindings: vec!["KeyI".into()],
                },
                &mut ctx,
            )
            .unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), before + 1);
        assert_eq!(
            reg.lookup("sort_inventory").unwrap().default_context,
            "inventory"
        );
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), (1, 1, 0));
        assert_eq!(reg.len(), before);
        assert_eq!(reg.context_count(), 2);
        assert!(reg.lookup("sort_inventory").is_none());
        assert!(reg.context("inventory").is_none());
        assert!(reg.lookup("jump").is_some(), "builtins stay");
    }

    #[test]
    fn conflict_policies_on_override_and_deny() {
        let mut reg = InputRegistries::builtin();
        let mut ctx = Ctx::addon(addon());
        let mut def = reg.lookup("jump").unwrap().clone();
        def.default_bindings = vec!["KeyJ".into()];
        assert_eq!(
            reg.register_action(def.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(
            reg.lookup("jump").unwrap().default_bindings,
            vec!["KeyJ".to_string()]
        );
        assert_eq!(reg.actions().conflicts().len(), 1);
        assert_eq!(reg.owner_of("jump"), Some(&Owner::addon(addon())));
        assert_eq!(
            reg.register_action(def.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedSameOwner
        );
        assert_eq!(reg.actions().conflicts().len(), 1);
        reg.actions_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register_action(def, &mut Ctx::addon(AddonId::parse("other").unwrap()))
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
    }

    #[test]
    fn patch_layer_applies_and_rolls_back_an_action_record() {
        let reg = InputRegistries::builtin();
        let def = reg.lookup("jump").unwrap();
        let mut value = action_value(def);
        assert_eq!(
            value.get("bindings").and_then(Value::as_list).map(Vec::len),
            Some(1)
        );
        let mut layer = PatchLayer::new();
        let mut ctx = Ctx::addon(addon());
        layer.push_with_ctx(
            PatchTarget::field("input_actions", "jump", "bindings"),
            PatchOp::Append(Value::Str("KeyJ".into())),
            &mut ctx,
        );
        layer.push_with_ctx(
            PatchTarget::field("input_actions", "jump", "group"),
            PatchOp::Set(Value::Str("system".into())),
            &mut ctx,
        );
        let report = layer
            .apply_record("input_actions", "jump", &mut value, &|_| true)
            .unwrap();
        assert_eq!(report.applied, 2);
        assert_eq!(
            value.get("bindings").and_then(Value::as_list).map(Vec::len),
            Some(2)
        );
        assert_eq!(
            value.get("group").and_then(Value::as_str),
            Some("system")
        );
        let before = value.clone();
        let mut bad = PatchLayer::new();
        bad.push_with_ctx(
            PatchTarget::field("input_actions", "jump", "group"),
            PatchOp::Set(Value::Str("movement".into())),
            &mut ctx,
        );
        bad.push_with_ctx(
            PatchTarget::field("input_actions", "jump", "group"),
            PatchOp::Append(Value::Str("x".into())),
            &mut ctx,
        );
        assert!(bad
            .apply_record("input_actions", "jump", &mut value, &|_| true)
            .is_err());
        assert_eq!(value, before, "rollback");
    }

    #[test]
    fn input_registries_are_send_sync_and_fit_the_hub() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<InputRegistries>();
        let hub = RegistryHub::new();
        let handle = InputRegistries::builtin().into_hub(&hub).unwrap();
        assert_eq!(handle.name(), "gwe-input.actions");
        assert_eq!(handle.read().len(), ActionId::ALL.len());
        assert!(hub.contains::<InputRegistries>());
    }
}
