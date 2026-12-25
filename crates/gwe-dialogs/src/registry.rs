//! Dialog and info-portion registries (plan 45 §4.4, API-2a).
//!
//! The crate's existing [`DialogDb`] / [`DialogSession`] APIs are untouched.
//! This module adds an owner-tagged [`gwe_registry::Registry`] view built from
//! a parsed [`DialogDb`]:
//!
//! * [`DialogRegistries::from_db`] registers every parsed [`Dialog`] as a
//!   builtin entry (`Owner::Builtin("gwe-dialogs")`, registration order equal
//!   to the database order) and collects the info portions referenced by the
//!   dialogs (`has_info` / `dont_has_info` / `give_info` / `disable_info` and
//!   the built-in `actor_has_info` / `actor_give_info` / `actor_disable_info`
//!   expressions) into the info-portion registry.
//! * Addons register their own dialogs/info portions with [`DialogRegistries::register`]
//!   and [`DialogRegistries::register_info`]; `remove_owner` drops everything
//!   an addon registered on unload.
//! * [`dialog_value`] and [`info_value`] project entries to patchable
//!   [`gwe_registry::Value`] maps for `PatchLayer` data patches.
//!
//! Wiring `gwe.dialogs.*` (predicate/action/dialog registration, limits →
//! budgets) onto these registries is API-2b.

use std::collections::BTreeMap;

use gwe_registry::{
    Ctx, HubError, Owner, Registry, RegistryError, RegistryHub, RegistryRef, RegisterOutcome,
    Value,
};

use crate::model::{
    BuiltinAction, BuiltinCondition, Dialog, DialogAction, DialogCondition, DialogDb,
};

/// Builtin provider id of the parsed base-game dialogs.
pub const BUILTIN_PROVIDER: &str = "gwe-dialogs";

/// One info portion referenced by parsed dialogs (plan 45 §4.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InfoPortionDef {
    /// Info portion id (`met_trader`, ...).
    pub id: String,
    /// Dialog ids that reference the portion (sorted, unique).
    pub dialogs: Vec<String>,
}

impl InfoPortionDef {
    /// Project the info portion to a patchable [`Value`] map (`id`, `dialogs`).
    pub fn to_value(&self) -> Value {
        Value::map([
            ("id", Value::Str(self.id.clone())),
            (
                "dialogs",
                Value::List(
                    self.dialogs
                        .iter()
                        .cloned()
                        .map(Value::Str)
                        .collect(),
                ),
            ),
        ])
    }
}

/// Dialog and info-portion registries (plan 45 §4.4).
#[derive(Clone, Debug)]
pub struct DialogRegistries {
    dialogs: Registry<String, Dialog>,
    infos: Registry<String, InfoPortionDef>,
}

impl Default for DialogRegistries {
    fn default() -> Self {
        Self::empty()
    }
}

impl DialogRegistries {
    /// Empty registries (no dialogs, no info portions).
    pub fn empty() -> Self {
        Self {
            dialogs: Registry::new("dialogs"),
            infos: Registry::new("info_portions"),
        }
    }

    /// Register every dialog and referenced info portion of `db` as builtin
    /// entries (dogfooding: builtins go through the same `register_ordered`
    /// call as addons; key = lowercase dialog id).
    pub fn from_db(db: &DialogDb) -> Self {
        let mut out = Self::empty();
        let mut ctx = Ctx::builtin(BUILTIN_PROVIDER);
        let mut info_refs: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (index, dialog) in db.dialogs().enumerate() {
            collect_infos(dialog, &mut info_refs);
            let key = dialog.id.to_ascii_lowercase();
            let _ = out
                .dialogs
                .register_ordered(key, dialog.clone(), index as i32, &mut ctx);
        }
        for (id, mut dialogs) in info_refs {
            dialogs.sort();
            dialogs.dedup();
            let _ = out
                .infos
                .register(id.clone(), InfoPortionDef { id, dialogs }, &mut ctx);
        }
        out
    }

    /// Register (or override) one dialog in the context scope. The key is the
    /// lower-cased dialog id.
    pub fn register(
        &mut self,
        dialog: Dialog,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        let key = dialog.id.to_ascii_lowercase();
        self.dialogs.register(key, dialog, ctx)
    }

    /// Register (or override) one info portion in the context scope.
    pub fn register_info(
        &mut self,
        def: InfoPortionDef,
        ctx: &mut Ctx,
    ) -> Result<RegisterOutcome, RegistryError> {
        self.infos.register(def.id.to_ascii_lowercase(), def, ctx)
    }

    /// Dialog by id (ASCII case-insensitive).
    pub fn lookup(&self, id: &str) -> Option<&Dialog> {
        self.dialogs.get(&id.to_ascii_lowercase())
    }

    /// Info portion by id (ASCII case-insensitive).
    pub fn info(&self, id: &str) -> Option<&InfoPortionDef> {
        self.infos.get(&id.to_ascii_lowercase())
    }

    /// Number of registered dialogs.
    pub fn len(&self) -> usize {
        self.dialogs.len()
    }

    /// True when no dialog is registered.
    pub fn is_empty(&self) -> bool {
        self.dialogs.is_empty()
    }

    /// Number of registered info portions.
    pub fn info_count(&self) -> usize {
        self.infos.len()
    }

    /// Underlying dialog registry.
    pub fn dialogs(&self) -> &Registry<String, Dialog> {
        &self.dialogs
    }

    /// Mutable access to the dialog registry.
    pub fn dialogs_mut(&mut self) -> &mut Registry<String, Dialog> {
        &mut self.dialogs
    }

    /// Underlying info-portion registry.
    pub fn infos(&self) -> &Registry<String, InfoPortionDef> {
        &self.infos
    }

    /// Mutable access to the info-portion registry.
    pub fn infos_mut(&mut self) -> &mut Registry<String, InfoPortionDef> {
        &mut self.infos
    }

    /// Owner of a dialog entry, if registered.
    pub fn owner_of(&self, id: &str) -> Option<&Owner> {
        self.dialogs
            .get_entry(&id.to_ascii_lowercase())
            .map(|entry| &entry.owner)
    }

    /// Remove every dialog/info portion owned by `owner`. Returns
    /// `(dialogs, infos)`.
    pub fn remove_owner(&mut self, owner: &Owner) -> (usize, usize) {
        (self.dialogs.remove_owner(owner), self.infos.remove_owner(owner))
    }

    /// Move the registries into a shared [`RegistryHub`] as `gwe-dialogs`.
    pub fn into_hub(self, hub: &RegistryHub) -> Result<RegistryRef<Self>, HubError> {
        hub.insert("gwe-dialogs.dialogs", self)
    }
}

fn collect_infos(dialog: &Dialog, out: &mut BTreeMap<String, Vec<String>>) {
    let dialog_id = dialog.id.clone();
    let mut note = |info: &str| {
        if info.is_empty() {
            return;
        }
        let entry = out.entry(info.to_string()).or_default();
        if !entry.contains(&dialog_id) {
            entry.push(dialog_id.clone());
        }
    };
    let scan_cond = |cond: &DialogCondition, note: &mut dyn FnMut(&str)| match cond {
        DialogCondition::HasInfo(info) | DialogCondition::DontHasInfo(info) => note(info),
        DialogCondition::Expr(expr) => {
            if let Some(BuiltinCondition::HasInfo(info)) = &expr.builtin {
                note(info);
            }
        }
        DialogCondition::Script(_) => {}
    };
    let scan_action = |action: &DialogAction, note: &mut dyn FnMut(&str)| match action {
        DialogAction::GiveInfo(info) | DialogAction::DisableInfo(info) => note(info),
        DialogAction::Expr(expr) => match &expr.builtin {
            Some(BuiltinAction::GiveInfo(info)) | Some(BuiltinAction::DisableInfo(info)) => {
                note(info)
            }
            _ => {}
        },
        DialogAction::Script(_) => {}
    };
    for cond in &dialog.conditions {
        scan_cond(cond, &mut note);
    }
    for action in &dialog.actions {
        scan_action(action, &mut note);
    }
    for phrase in &dialog.phrases {
        for cond in &phrase.conditions {
            scan_cond(cond, &mut note);
        }
        for action in &phrase.actions {
            scan_action(action, &mut note);
        }
        for reply in &phrase.replies {
            if let Some(cond) = &reply.cond {
                scan_cond(cond, &mut note);
            }
            if let Some(action) = &reply.action {
                scan_action(action, &mut note);
            }
        }
    }
}

/// Project a dialog to a patchable [`Value`] map (`id`, `priority`, `caption`,
/// `phrases`, `conditions`, `actions`).
pub fn dialog_value(dialog: &Dialog) -> Value {
    Value::map([
        ("id", Value::Str(dialog.id.clone())),
        ("priority", Value::Int(i64::from(dialog.priority))),
        (
            "caption",
            match &dialog.caption {
                Some(caption) => Value::Str(caption.clone()),
                None => Value::Null,
            },
        ),
        ("phrases", Value::Int(dialog.phrases.len() as i64)),
        ("conditions", Value::Int(dialog.conditions.len() as i64)),
        ("actions", Value::Int(dialog.actions.len() as i64)),
    ])
}

/// Project an info portion to a patchable [`Value`] map (`id`, `dialogs`).
pub fn info_value(def: &InfoPortionDef) -> Value {
    def.to_value()
}

#[cfg(test)]
mod tests {
    use gwe_registry::{
        AddonId, ConflictPolicy, Ctx, Owner, PatchLayer, PatchOp, PatchTarget, Scope, Value,
    };

    use super::*;
    use crate::model::{DialogAction, DialogCondition};

    fn addon() -> AddonId {
        AddonId::parse("test_addon").unwrap()
    }

    fn sample_db() -> DialogDb {
        DialogDb::parse_str(
            r#"<game_dialogs>
                <dialog id="trader_hello" priority="3">
                    <precondition>xr_conditions.same_faction</precondition>
                    <phrase_list>
                        <phrase id="0"><text>trader_hello_0</text><next>1</next></phrase>
                        <phrase id="1">
                            <has_info>met_trader</has_info>
                            <text>trader_hello_1</text>
                            <give_info>asked_trade</give_info>
                        </phrase>
                    </phrase_list>
                </dialog>
                <dialog id="trader_again">
                    <phrase_list>
                        <phrase id="0">
                            <dont_has_info>asked_trade</dont_has_info>
                            <text>trader_again_0</text>
                            <action>actor_give_info(second_visit)</action>
                        </phrase>
                    </phrase_list>
                </dialog>
            </game_dialogs>"#,
            "synthetic.xml",
        )
    }

    #[test]
    fn builtins_populate_dialogs_and_info_portions_from_parsed_db() {
        let db = sample_db();
        assert_eq!(db.stats().errors, 0);
        let reg = DialogRegistries::from_db(&db);
        assert_eq!(reg.len(), db.len());
        assert_eq!(reg.len(), 2);
        let hello = reg.lookup("trader_hello").expect("trader_hello");
        assert_eq!(hello.priority, 3);
        assert_eq!(reg.lookup("TRADER_HELLO").map(|d| d.id.as_str()), Some("trader_hello"));
        assert!(reg.lookup("nope").is_none());
        assert_eq!(
            reg.owner_of("trader_hello"),
            Some(&Owner::builtin(BUILTIN_PROVIDER))
        );
        assert!(reg.dialogs().conflicts().is_empty());
        // Info portions: met_trader (has_info), asked_trade (give_info and
        // dont_has_info), second_visit (actor_give_info).
        assert_eq!(reg.info_count(), 3);
        assert_eq!(
            reg.info("met_trader").unwrap().dialogs,
            vec!["trader_hello".to_string()]
        );
        assert_eq!(
            reg.info("asked_trade").unwrap().dialogs,
            vec!["trader_again".to_string(), "trader_hello".to_string()]
        );
        assert_eq!(
            reg.info("second_visit").unwrap().dialogs,
            vec!["trader_again".to_string()]
        );
        assert!(reg.info("missing").is_none());
    }

    #[test]
    fn dialog_order_follows_the_database_order() {
        let db = sample_db();
        let reg = DialogRegistries::from_db(&db);
        let ids: Vec<&str> = reg
            .dialogs()
            .iter()
            .map(|(key, _)| key.as_str())
            .collect();
        let expected: Vec<String> = db.dialog_ids().map(|id| id.to_ascii_lowercase()).collect();
        assert_eq!(ids, expected);
        assert_eq!(ids, vec!["trader_again", "trader_hello"]);
    }

    #[test]
    fn addon_dialog_added_and_removed_via_scope() {
        let db = sample_db();
        let mut reg = DialogRegistries::from_db(&db);
        let before = reg.len();
        let mut ctx = Ctx::addon(addon());
        let dialog = Dialog {
            id: "my_mod_hello".into(),
            priority: 1,
            caption: Some("st_my_mod_hello".into()),
            init_func: None,
            conditions: vec![DialogCondition::HasInfo("my_mod_started".into())],
            actions: vec![DialogAction::GiveInfo("my_mod_met".into())],
            phrases: Vec::new(),
            source: "addon:test_addon".into(),
        };
        assert_eq!(
            reg.register(dialog, &mut ctx).unwrap(),
            RegisterOutcome::Inserted
        );
        assert_eq!(reg.len(), before + 1);
        assert!(reg.lookup("my_mod_hello").is_some());
        let scope = Scope::new(Owner::addon(addon()));
        assert_eq!(reg.remove_owner(scope.owner()), (1, 0));
        assert_eq!(reg.len(), before);
        assert!(reg.lookup("my_mod_hello").is_none());
        assert!(reg.lookup("trader_hello").is_some(), "builtins stay");
    }

    #[test]
    fn conflict_policies_on_override_and_deny() {
        let db = sample_db();
        let mut reg = DialogRegistries::from_db(&db);
        let mut ctx = Ctx::addon(addon());
        let mut copy = reg.lookup("trader_hello").unwrap().clone();
        copy.priority = 9;
        assert_eq!(
            reg.register(copy.clone(), &mut ctx).unwrap(),
            RegisterOutcome::ReplacedConflict
        );
        assert_eq!(reg.lookup("trader_hello").unwrap().priority, 9);
        assert_eq!(reg.dialogs().conflicts().len(), 1);
        assert_eq!(reg.owner_of("trader_hello"), Some(&Owner::addon(addon())));
        assert_eq!(
            reg.register(copy, &mut ctx).unwrap(),
            RegisterOutcome::ReplacedSameOwner
        );
        assert_eq!(reg.dialogs().conflicts().len(), 1);
        reg.dialogs_mut().set_policy(ConflictPolicy::Deny);
        let err = reg
            .register(
                reg.lookup("trader_hello").unwrap().clone(),
                &mut Ctx::addon(AddonId::parse("other").unwrap()),
            )
            .unwrap_err();
        assert!(matches!(err, RegistryError::Duplicate { .. }), "{err}");
    }

    #[test]
    fn patch_layer_applies_and_rolls_back_dialog_and_info_records() {
        let db = sample_db();
        let reg = DialogRegistries::from_db(&db);
        let mut value = dialog_value(reg.lookup("trader_hello").unwrap());
        assert_eq!(value.get("priority").and_then(Value::as_i64), Some(3));
        let mut layer = PatchLayer::new();
        let mut ctx = Ctx::addon(addon());
        layer.push_with_ctx(
            PatchTarget::field("dialogs", "trader_hello", "priority"),
            PatchOp::Set(Value::Int(7)),
            &mut ctx,
        );
        layer.push_with_ctx(
            PatchTarget::field("dialogs", "trader_hello", "caption"),
            PatchOp::Set(Value::Str("st_trader_hello".into())),
            &mut ctx,
        );
        let report = layer
            .apply_record("dialogs", "trader_hello", &mut value, &|_| true)
            .unwrap();
        assert_eq!(report.applied, 2);
        assert_eq!(value.get("priority").and_then(Value::as_i64), Some(7));
        assert_eq!(
            value.get("caption").and_then(Value::as_str),
            Some("st_trader_hello")
        );
        let before = value.clone();
        let mut bad = PatchLayer::new();
        bad.push_with_ctx(
            PatchTarget::field("dialogs", "trader_hello", "priority"),
            PatchOp::Set(Value::Int(1)),
            &mut ctx,
        );
        bad.push_with_ctx(
            PatchTarget::field("dialogs", "trader_hello", "priority"),
            PatchOp::Append(Value::Int(1)),
            &mut ctx,
        );
        assert!(bad
            .apply_record("dialogs", "trader_hello", &mut value, &|_| true)
            .is_err());
        assert_eq!(value, before, "rollback");
        // Info portion record: append a referencing dialog, then roll back.
        let mut info = info_value(reg.info("met_trader").unwrap());
        let mut info_layer = PatchLayer::new();
        info_layer.push_with_ctx(
            PatchTarget::field("info", "met_trader", "dialogs"),
            PatchOp::Append(Value::Str("trader_again".into())),
            &mut ctx,
        );
        let report = info_layer
            .apply_record("info", "met_trader", &mut info, &|_| true)
            .unwrap();
        assert_eq!(report.applied, 1);
        assert_eq!(
            info.get("dialogs").and_then(Value::as_list).map(Vec::len),
            Some(2)
        );
    }

    #[test]
    fn dialog_registries_are_send_sync_and_fit_the_hub() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<DialogRegistries>();
        let hub = RegistryHub::new();
        let reg = DialogRegistries::from_db(&sample_db());
        let handle = reg.into_hub(&hub).unwrap();
        assert_eq!(handle.name(), "gwe-dialogs.dialogs");
        assert_eq!(handle.read().len(), 2);
        assert!(hub.contains::<DialogRegistries>());
    }
}
