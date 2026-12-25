use gwe_registry::{AddonId, Ctx, ListRegistry, Owner, ProviderSlot, RegistryError, RegisterOutcome};

fn addon(name: &str) -> AddonId {
    AddonId::parse(name).unwrap()
}

fn ctx_addon(name: &str, rank: u16) -> Ctx {
    Ctx::addon(addon(name)).with_rank(rank)
}

#[test]
fn list_push_and_iterate_in_order() {
    let mut list: ListRegistry<&'static str> = ListRegistry::new("pda_tabs");
    let mut ctx = ctx_addon("demo", 0);
    assert!(list.is_empty());
    let a = list.push("third", 10, &mut ctx);
    let b = list.push("first", -10, &mut ctx);
    let c = list.push("second", 0, &mut ctx);
    assert_ne!(a, b);
    assert_ne!(b, c);
    assert_eq!(list.len(), 3);
    assert_eq!(list.name(), "pda_tabs");
    let values: Vec<&str> = list.values().copied().collect();
    assert_eq!(values, vec!["first", "second", "third"]);
    assert_eq!(list.get(b), Some(&"first"));
    assert_eq!(list.get_entry(b).unwrap().owner, Owner::addon(addon("demo")));
}

#[test]
fn list_equal_order_is_deterministic_by_registration() {
    let mut list: ListRegistry<i32> = ListRegistry::new("buttons");
    let mut ctx = ctx_addon("demo", 0);
    let a = list.push_default(1, &mut ctx);
    let b = list.push_default(2, &mut ctx);
    let c = list.push_default(3, &mut ctx);
    let ids: Vec<_> = list.iter().map(|e| e.id).collect();
    assert_eq!(ids, vec![a, b, c]);
    let values: Vec<i32> = list.values().copied().collect();
    assert_eq!(values, vec![1, 2, 3]);
}

#[test]
fn list_rank_breaks_equal_order() {
    let mut list: ListRegistry<&'static str> = ListRegistry::new("l");
    let mut low = ctx_addon("low", 0);
    let mut high = ctx_addon("high", 5);
    list.push("low", 0, &mut low);
    list.push("high", 0, &mut high);
    let values: Vec<&str> = list.values().copied().collect();
    assert_eq!(values, vec!["low", "high"]);
}

#[test]
fn list_remove_own_and_foreign() {
    let mut list: ListRegistry<i32> = ListRegistry::new("l");
    let mut alpha = ctx_addon("alpha", 0);
    let beta = ctx_addon("beta", 0);
    let id = list.push(7, 0, &mut alpha);
    let err = list.remove(id, &beta).unwrap_err();
    assert!(matches!(err, RegistryError::NotOwner { .. }));
    assert_eq!(list.len(), 1);
    let removed = list.remove(id, &alpha).unwrap().unwrap();
    assert_eq!(removed.value, 7);
    assert!(list.is_empty());
    assert_eq!(list.remove(id, &alpha).unwrap(), None);
}

#[test]
fn list_remove_owner_cleans_scope() {
    let mut list: ListRegistry<i32> = ListRegistry::new("l");
    let mut alpha = ctx_addon("alpha", 0);
    let mut beta = ctx_addon("beta", 1);
    list.push(1, 0, &mut alpha);
    list.push(2, 0, &mut alpha);
    list.push(3, 0, &mut beta);
    let removed = list.remove_owner(&Owner::addon(addon("alpha")));
    assert_eq!(removed, 2);
    assert_eq!(list.len(), 1);
    let v: Vec<i32> = list.values().copied().collect();
    assert_eq!(v, vec![3]);
    assert_eq!(list.remove_owner(&Owner::addon(addon("alpha"))), 0);
}

#[test]
fn list_version_and_snapshot() {
    let mut list: ListRegistry<i32> = ListRegistry::new("l");
    let mut ctx = ctx_addon("demo", 0);
    let v0 = list.version();
    list.push(1, 0, &mut ctx);
    let v1 = list.version();
    assert!(v1 > v0);
    let snap = list.snapshot_sorted();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].value, 1);
    assert_eq!(snap[0].order.seq, 1);
    assert_eq!(snap[0].order.rank, 0);
    let default: ListRegistry<i32> = ListRegistry::default();
    assert!(default.is_empty());
    assert_eq!(default.name(), "");
}

#[test]
fn slot_auto_selects_highest_order_provider() {
    let mut slot: ProviderSlot<&'static str> = ProviderSlot::new("world.weather");
    let mut base = Ctx::base();
    let mut addon_a = ctx_addon("alpha", 0);
    let mut addon_b = ctx_addon("beta", 1);
    assert!(slot.is_empty());
    assert_eq!(slot.active_provider(), None);
    slot.register("builtin_weather", "default", &mut base).unwrap();
    slot.register_ordered("alpha_weather", "alpha", 5, &mut addon_a).unwrap();
    slot.register_ordered("beta_weather", "beta", 6, &mut addon_b).unwrap();
    assert_eq!(slot.len(), 3);
    assert_eq!(slot.name(), "world.weather");
    assert_eq!(slot.active_id(), Some("beta_weather"));
    let (id, value) = slot.active_provider().unwrap();
    assert_eq!(id, "beta_weather");
    assert_eq!(*value, "beta");
    assert_eq!(slot.get("alpha_weather"), Some(&"alpha"));
    let ids: Vec<&str> = slot.providers().map(|(id, _)| id).collect();
    assert_eq!(ids, vec!["builtin_weather", "alpha_weather", "beta_weather"]);
}

#[test]
fn slot_explicit_selection_wins() {
    let mut slot: ProviderSlot<&'static str> = ProviderSlot::new("ui.hud_theme");
    let mut base = Ctx::base();
    let mut addon_ctx = ctx_addon("demo", 0);
    slot.register("base_theme", "classic", &mut base).unwrap();
    slot.register_ordered("demo_theme", "demo", 9, &mut addon_ctx).unwrap();
    assert_eq!(slot.active_id(), Some("demo_theme"));
    slot.select(Some("base_theme")).unwrap();
    assert_eq!(slot.selected(), Some("base_theme"));
    assert_eq!(slot.active_id(), Some("base_theme"));
    slot.select(None).unwrap();
    assert_eq!(slot.selected(), None);
    assert_eq!(slot.active_id(), Some("demo_theme"));
}

#[test]
fn slot_select_unknown_provider_fails() {
    let mut slot: ProviderSlot<i32> = ProviderSlot::new("s");
    let err = slot.select(Some("nope")).unwrap_err();
    assert_eq!(
        err,
        RegistryError::NotFound {
            registry: "s".to_string(),
            key: "nope".to_string()
        }
    );
    assert_eq!(slot.selected(), None);
}

#[test]
fn slot_unregister_selected_falls_back_to_auto() {
    let mut slot: ProviderSlot<&'static str> = ProviderSlot::new("s");
    let mut base = Ctx::base();
    let mut addon_ctx = ctx_addon("demo", 0);
    slot.register("base_p", "base", &mut base).unwrap();
    slot.register("demo_p", "demo", &mut addon_ctx).unwrap();
    slot.select(Some("base_p")).unwrap();
    assert_eq!(slot.active_id(), Some("base_p"));
    let removed = slot.unregister("base_p", &base).unwrap();
    assert_eq!(removed.unwrap().id, "base_p");
    assert_eq!(slot.selected(), None);
    assert_eq!(slot.active_id(), Some("demo_p"));
}

#[test]
fn slot_unregister_foreign_provider_is_denied() {
    let mut slot: ProviderSlot<i32> = ProviderSlot::new("s");
    let mut alpha = ctx_addon("alpha", 0);
    let beta = ctx_addon("beta", 0);
    slot.register("alpha_p", 1, &mut alpha).unwrap();
    let err = slot.unregister("alpha_p", &beta).unwrap_err();
    assert!(matches!(err, RegistryError::NotOwner { .. }));
    assert_eq!(slot.len(), 1);
}

#[test]
fn slot_duplicate_provider_uses_registry_policy_and_records_conflict() {
    let mut slot: ProviderSlot<&'static str> = ProviderSlot::new("s");
    let mut alpha = ctx_addon("alpha", 0);
    let mut beta = ctx_addon("beta", 0);
    let inserted = slot.register("p", "alpha", &mut alpha).unwrap();
    assert_eq!(inserted, RegisterOutcome::Inserted);
    let replaced = slot.register("p", "beta", &mut beta).unwrap();
    assert_eq!(replaced, RegisterOutcome::ReplacedConflict);
    let (_, value) = slot.active_provider().unwrap();
    assert_eq!(*value, "beta");
    assert_eq!(slot.conflicts().len(), 1);
    assert_eq!(slot.conflicts()[0].key, "p");
}

#[test]
fn slot_remove_owner_clears_selection_and_provider() {
    let mut slot: ProviderSlot<&'static str> = ProviderSlot::new("s");
    let mut alpha = ctx_addon("alpha", 0);
    let mut beta = ctx_addon("beta", 1);
    slot.register("alpha_p", "alpha", &mut alpha).unwrap();
    slot.register("beta_p", "beta", &mut beta).unwrap();
    slot.select(Some("beta_p")).unwrap();
    let removed = slot.remove_owner(&Owner::addon(addon("beta")));
    assert_eq!(removed, 1);
    assert_eq!(slot.selected(), None);
    assert_eq!(slot.active_id(), Some("alpha_p"));
    assert!(slot.version() > 0);
    let empty: ProviderSlot<i32> = ProviderSlot::new("empty");
    assert!(empty.is_empty());
    assert_eq!(empty.active_provider(), None);
}
