//! `db` compatibility facade (plan 50 §3.5, hybrid C+D).
//!
//! The Lua prelude of this module turns the X-Ray `db` global into a thin
//! facade over two layers:
//!
//! * the Lua record `db.storage[id]` — a real Lua table of the map (so
//!   `pairs(db.storage)` works) whose values are proxy records with a backing
//!   table, mirroring the GW `npc_storage_bridge.script` model; the proxy
//!   fields in the mirror white list are sent to Rust (`gwe.script.field_set`),
//!   everything else (tables `pstor`/`overrides`, game objects) stays in Lua;
//! * the Rust index + mirror (`gwe-sim::script_store::ScriptStore` behind
//!   [`crate::script_store::ScriptStoreHost`]) — `gwe.script.store_*` /
//!   `gwe.script.field_*`, with `_gw_internal.npc_storage` kept compatible
//!   with the real GW `npc_storage_bridge.script` (`keys`, `set`, `acquire`,
//!   `release`, `handle`).
//!
//! `db.actor` is always a proxy table (`__index`/`__newindex`), never userdata
//! and never overwritten by `db.add_actor`: the real actor object handed to
//! `db.add_actor` is stored beside the proxy and delegated to. Dynamic fields
//! (`deimos_intensity`, `afterFirstUpdate`) are plain table fields; the vitals
//! `health` / `radiation` / `bleeding` / `power` / `satiety` / `psy_health`
//! are mirrored to Rust and (for `health` / `power`) to `gwe.actor`.
//!
//! Order of initialization: the shim prelude installs the engine globals and
//! the natives are registered by [`register_natives`]; `DB_PRELUDE` only
//! defines Lua functions/tables lazily (nothing is allocated for `db.storage`
//! records until the first `db.storage[id] = {}`). When the real
//! `scripts/db.script` loads later, the namespace hook
//! `__gwe_xray_db_on_namespace` keeps the real fields and mutators, installs
//! the GWE storage metatable, the actor guard and the safe `actor_proxy`
//! replacement — the `db` table and its `storage` map are never recreated.
//!
//! `marshal` stays `nil` (`USE_MARSHAL = false`): the old GW `.scoc` save path
//! is off; saving `db.storage` records (`pstor`, `pstor_ctime`) through
//! `gwe.save` blocks is the next step (W5).

use std::sync::Arc;

use gwe_script::{NativeFn, ScriptHost, ScriptResult, ScriptValue};

use crate::error::LuaApiError;
use crate::script_store::{parse_id, parse_id_key, parse_u64, ScriptScalar, ScriptStoreRef};

fn native<F>(function: F) -> NativeFn
where
    F: Fn(&[ScriptValue]) -> ScriptResult<ScriptValue> + Send + Sync + 'static,
{
    Arc::new(function)
}

fn array(values: Vec<ScriptValue>) -> ScriptValue {
    ScriptValue::Table(
        values
            .into_iter()
            .enumerate()
            .map(|(index, value)| (ScriptValue::Int(index as i64 + 1), value))
            .collect(),
    )
}

/// Registers the `gwe.script.*` backing natives (`__gwe_script_*` globals used
/// by the Lua facade of `db`). `store` is the host script store; without one
/// every native answers `false`/`nil`/empty and the Lua records stay pure Lua.
pub(crate) fn register_natives(
    host: &Arc<dyn ScriptHost>,
    store: Option<&ScriptStoreRef>,
) -> Result<(), LuaApiError> {
    let store_acquire = store.cloned();
    host.register_fn(
        "__gwe_script_store_acquire",
        native(move |args| {
            let id = parse_id(args, "store_acquire")?;
            let created = store_acquire
                .as_ref()
                .map(|s| s.acquire(id))
                .unwrap_or(false);
            Ok(ScriptValue::Bool(created))
        }),
    )?;

    let proxy_store = store.cloned();
    host.register_fn(
        "__gwe_script_proxy_token",
        native(move |args| {
            let id = parse_id(args, "proxy_token")?;
            Ok(match proxy_store.as_ref().and_then(|s| s.proxy_token(id)) {
                Some(token) => ScriptValue::Str(token.to_string()),
                None => ScriptValue::Nil,
            })
        }),
    )?;

    let store_release = store.cloned();
    host.register_fn(
        "__gwe_script_store_release",
        native(move |args| {
            let id = parse_id(args, "store_release")?;
            let removed = store_release
                .as_ref()
                .map(|s| match args.get(1) {
                    None => s.release(id),
                    Some(token) => token.as_str().and_then(|t| t.parse().ok())
                        .is_some_and(|token| s.proxy_release(id, token)),
                })
                .unwrap_or(false);
            Ok(ScriptValue::Bool(removed))
        }),
    )?;

    let store_has = store.cloned();
    host.register_fn(
        "__gwe_script_store_has",
        native(move |args| {
            let id = parse_id(args, "store_has")?;
            Ok(ScriptValue::Bool(
                store_has.as_ref().map(|s| s.has(id)).unwrap_or(false),
            ))
        }),
    )?;

    let store_ids = store.cloned();
    host.register_fn(
        "__gwe_script_store_ids",
        native(move |_args| {
            let ids = store_ids
                .as_ref()
                .map(|s| s.ids())
                .unwrap_or_default()
                .into_iter()
                .map(|id| ScriptValue::Int(i64::from(id)))
                .collect();
            Ok(array(ids))
        }),
    )?;

    let store_count = store.cloned();
    host.register_fn(
        "__gwe_script_store_count",
        native(move |_args| {
            let count = store_count.as_ref().map(|s| s.count()).unwrap_or(0);
            Ok(ScriptValue::Int(count as i64))
        }),
    )?;

    let store_clear = store.cloned();
    host.register_fn(
        "__gwe_script_store_clear",
        native(move |_args| {
            let removed = store_clear.as_ref().map(|s| s.clear()).unwrap_or(0);
            Ok(ScriptValue::Int(removed as i64))
        }),
    )?;

    let store_handle = store.cloned();
    host.register_fn(
        "__gwe_script_store_handle",
        native(move |args| {
            let id = parse_id(args, "store_handle")?;
            Ok(match store_handle.as_ref().and_then(|s| s.handle(id)) {
                Some(handle) => ScriptValue::Int(handle as i64),
                None => ScriptValue::Nil,
            })
        }),
    )?;

    let store_entity = store.cloned();
    host.register_fn(
        "__gwe_script_store_entity",
        native(move |args| {
            let id = parse_id(args, "store_entity")?;
            Ok(match store_entity.as_ref().and_then(|s| s.entity(id)) {
                Some(entity) => ScriptValue::Int(entity as i64),
                None => ScriptValue::Nil,
            })
        }),
    )?;

    let store_release_entity = store.cloned();
    host.register_fn(
        "__gwe_script_store_release_entity",
        native(move |args| {
            let entity = parse_u64(args, "store_release_entity")?;
            Ok(
                match store_release_entity
                    .as_ref()
                    .and_then(|s| s.release_entity(entity))
                {
                    Some(id) => ScriptValue::Int(i64::from(id)),
                    None => ScriptValue::Nil,
                },
            )
        }),
    )?;

    let field_set = store.cloned();
    host.register_fn(
        "__gwe_script_field_set",
        native(move |args| {
            let (id, key) = parse_id_key(args, "field_set")?;
            let value = match args.get(2) {
                None | Some(ScriptValue::Nil) => None,
                Some(other) => match ScriptScalar::from_script_value(other) {
                    Some(scalar) => Some(scalar),
                    // Only scalars cross into the mirror (tables stay in Lua).
                    None => return Ok(ScriptValue::Bool(false)),
                },
            };
            let accepted = field_set
                .as_ref()
                .map(|s| match args.get(3) {
                    None => s.set_field(id, &key, value),
                    Some(token) => token.as_str().and_then(|t| t.parse().ok())
                        .is_some_and(|token| s.proxy_set(id, token, &key, value)),
                })
                .unwrap_or(false);
            Ok(ScriptValue::Bool(accepted))
        }),
    )?;

    let field_get = store.cloned();
    host.register_fn(
        "__gwe_script_field_get",
        native(move |args| {
            let (id, key) = parse_id_key(args, "field_get")?;
            Ok(field_get
                .as_ref()
                .and_then(|s| s.get_field(id, &key))
                .map(|value| value.to_script_value())
                .unwrap_or(ScriptValue::Nil))
        }),
    )?;

    let field_keys = store.cloned();
    host.register_fn(
        "__gwe_script_field_keys",
        native(move |_args| {
            let keys = field_keys
                .as_ref()
                .map(|s| s.field_keys())
                .unwrap_or_default()
                .into_iter()
                .map(|key| ScriptValue::Str(key.to_owned()))
                .collect();
            Ok(array(keys))
        }),
    )?;

    Ok(())
}
/// Lua source of the `db` facade (evaluated after the shim prelude): part 1
/// ([`crate::db_lua_a::LUA_PART_A`]) and part 2 ([`crate::db_lua_b::LUA_PART_B`])
/// are concatenated into one chunk so the `local` helpers stay shared.
pub(crate) fn prelude() -> String {
    let mut source = String::with_capacity(
        crate::db_lua_a::LUA_PART_A.len() + crate::db_lua_b::LUA_PART_B.len() + 1,
    );
    source.push_str(crate::db_lua_a::LUA_PART_A);
    source.push('\n');
    source.push_str(crate::db_lua_b::LUA_PART_B);
    source
}