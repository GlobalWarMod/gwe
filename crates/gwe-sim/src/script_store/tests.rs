//! Unit tests of the script store (`ScriptStore`, `ScriptFields`, mirror).

use super::*;

#[test]
fn whitelist_has_unique_keys_and_kinds() {
    let keys = mirror_keys();
    assert!(keys.len() > 100, "expected the GW mirror list, got {}", keys.len());
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), keys.len(), "duplicate mirror keys");
    assert_eq!(MirrorField::parse("enemy_id").map(MirrorField::key), Some("enemy_id"));
    assert_eq!(MirrorField::parse("meet.gtfo").map(MirrorField::kind), Some(MirrorKind::Bool));
    assert!(MirrorField::parse("pstor").is_none());
    let health = MirrorField::parse("health").expect("health");
    assert_eq!(health.kind(), MirrorKind::Float);
    assert_eq!(health.default_value(), ScriptScalar::Float(1.0));
    assert_eq!(
        MirrorField::parse("radiation").map(MirrorField::default_value),
        Some(ScriptScalar::Float(0.0))
    );
    assert_eq!(
        MirrorField::parse("active_scheme").map(MirrorField::default_value),
        Some(ScriptScalar::Str(String::new()))
    );
}

#[test]
fn fields_enforce_kind_and_keep_defaults() {
    let mut fields = ScriptFields::new();
    let enemy = MirrorField::parse("enemy_id").expect("enemy_id");
    assert!(fields.set(enemy, Some(ScriptScalar::Int(7))));
    assert_eq!(fields.get(enemy), Some(&ScriptScalar::Int(7)));
    assert!(!fields.set(enemy, Some(ScriptScalar::Str("x".to_owned()))));
    assert!(fields.set(enemy, None));
    assert_eq!(fields.get_or_default(enemy), ScriptScalar::Int(0));
    assert!(!fields.set_by_key("pstor", Some(ScriptScalar::Int(1))));
    assert!(fields.set_by_key("meet.gtfo", Some(ScriptScalar::Bool(true))));
    assert_eq!(fields.get_by_key("meet.gtfo"), Some(ScriptScalar::Bool(true)));
    assert_eq!(fields.len(), 1);
}

#[test]
fn store_is_deterministic_and_releases_by_entity() {
    let mut store = ScriptStore::new();
    assert!(store.is_empty());
    assert!(store.acquire(30));
    assert!(store.acquire(5));
    assert!(!store.acquire(30));
    assert_eq!(store.ids(), vec![5, 30]);
    assert_eq!(store.count(), 2);
    assert!(store.bind_entity(30, EntityId::new(900)));
    assert!(store.bind_entity(5, EntityId::new(100)));
    assert_eq!(store.entity_of(30), Some(EntityId::new(900)));
    assert_eq!(store.id_of_entity(EntityId::new(100)), Some(5));
    // Re-binding an entity moves the binding.
    assert!(store.bind_entity(30, EntityId::new(100)));
    assert_eq!(store.entity_of(5), None);
    assert_eq!(store.id_of_entity(EntityId::new(100)), Some(30));
    assert_eq!(store.remove_entity(EntityId::new(100)), Some(30));
    assert!(!store.has(30));
    assert_eq!(store.ids(), vec![5]);
    // release_missing drops records whose entity is gone.
    store.acquire(7);
    store.bind_entity(7, EntityId::new(777));
    store.bind_entity(5, EntityId::new(555));
    let released = store.release_missing(|entity| entity == EntityId::new(555));
    assert_eq!(released, 1);
    assert_eq!(store.ids(), vec![5]);
    // handles change on re-acquire (new generation).
    let first = store.handle(5).expect("handle");
    assert!(store.release(5));
    assert!(store.acquire(5));
    let second = store.handle(5).expect("handle");
    assert_ne!(first, second);
}

#[test]
fn fields_and_snapshot_roundtrip() {
    let mut store = ScriptStore::new();
    assert!(!store.set_field(1, "pstor", Some(ScriptScalar::Int(1))));
    assert!(store.has(1) == false, "unknown key must not create a record");
    assert!(store.set_field(10, "active_scheme", Some(ScriptScalar::Str("walker".into()))));
    assert!(store.set_field(10, "meet.gtfo", Some(ScriptScalar::Bool(true))));
    assert!(store.set_field(10, "enemy_id", Some(ScriptScalar::Int(42))));
    assert!(store.set_field(2, "health", Some(ScriptScalar::Float(0.5))));
    assert!(store.bind_entity(10, EntityId::new(7)));
    assert_eq!(store.set_owner(10, Some(99)), true);
    assert_eq!(store.get_field(10, "enemy_id"), Some(ScriptScalar::Int(42)));
    assert_eq!(store.get_field(10, "missing"), None);

    let bytes = store.snapshot();
    assert_eq!(bytes, store.snapshot(), "snapshot must be deterministic");
    let mut restored = ScriptStore::new();
    restored.restore(&bytes).expect("restore");
    assert_eq!(restored.ids(), vec![2, 10]);
    assert_eq!(restored.get_field(10, "active_scheme"), Some(ScriptScalar::Str("walker".into())));
    assert_eq!(restored.get_field(10, "meet.gtfo"), Some(ScriptScalar::Bool(true)));
    assert_eq!(restored.entity_of(10), Some(EntityId::new(7)));
    assert_eq!(restored.record(10).and_then(|r| r.owner), Some(99));
    assert_eq!(restored.get_field(2, "health"), Some(ScriptScalar::Float(0.5)));
    assert_eq!(restored.drop_owner(99), 1);
    assert!(!restored.has(10));
    assert!(restored.has(2));
    // Corrupted payload is rejected without touching the store.
    assert!(restored.restore(&bytes[..bytes.len() - 3]).is_err());
    assert!(restored.has(2));
}

#[test]
fn shared_store_implements_the_host_trait() {
    let shared = SharedScriptStore::new();
    let host = shared.as_host();
    assert!(!host.has(1));
    assert!(host.acquire(1));
    assert!(host.set_field(1, "danger_flag", Some(ScriptScalar::Bool(true))));
    assert_eq!(host.get_field(1, "danger_flag"), Some(ScriptScalar::Bool(true)));
    assert_eq!(host.ids(), vec![1]);
    assert_eq!(host.count(), 1);
    assert!(host.handle(1).is_some());
    assert!(host.field_keys().contains(&"meet.gtfo"));
    assert!(host.set_field(1, "not_a_field", Some(ScriptScalar::Bool(true))) == false);
    assert!(shared.bind_entity(1, EntityId::new(5)));
    assert_eq!(host.entity(1), Some(5));
    assert_eq!(host.release_entity(5), Some(1));
    assert!(!host.has(1));
    assert!(host.acquire(2));
    assert_eq!(host.clear(), 1);
    assert!(host.ids().is_empty());
}

#[test]
fn restore_invalidates_proxies_even_if_the_snapshot_has_the_same_handle() {
    let store = SharedScriptStore::new();
    assert!(store.set_field(9, "enemy_id", Some(ScriptScalar::Int(88))));
    let bytes = store.snapshot();
    let token = store.proxy_token(9).unwrap();
    assert!(store.proxy_set(9, token, "enemy_id", None));
    store.restore(&bytes).unwrap();
    assert_ne!(store.proxy_token(9), Some(token));
    assert!(!store.proxy_set(9, token, "enemy_id", Some(ScriptScalar::Int(23))));
    assert!(!store.proxy_release(9, token));
    assert_eq!(store.snapshot(), bytes);
    assert!(store.release(9));
    assert!(!store.proxy_set(9, token, "enemy_id", Some(ScriptScalar::Int(23))));
    assert!(!store.has(9));
}
