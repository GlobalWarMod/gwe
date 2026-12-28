//! Script store of the simulation: `db.storage[id]` index + mirror fields
//! (plan 50 §3.5, hybrid C+D).
//!
//! The Lua record `db.storage[id]` (tables `pstor`, `overrides`, game objects)
//! lives in the Lua VM; this module owns what native code needs:
//!
//! * [`ScriptStore`] — the deterministic index `object id -> record` (records
//!   are kept in a `BTreeMap`, iteration is ascending by id) and the reverse
//!   `entity -> object id` binding (`net_destroy` / entity removal releases the
//!   record, [`ScriptStore::release_missing`] prunes records whose entity is
//!   gone);
//! * [`ScriptFields`] / [`MirrorField`] — the white-listed scalar mirror of a
//!   record ([`mirror`]): booleans, numbers and strings readable from native
//!   code without crossing into Lua;
//! * [`SharedScriptStore`] — the interior-mutable wrapper handed to
//!   `gwe-lua-api` as `ScriptStoreHost` (`LuaApiConfig::with_script_store`).
//!
//! # Lifecycle
//!
//! * `acquire`/`release` — explicit `db.storage[id] = {}` / `db.del_obj`
//!   (`gwe.script.store_acquire` / `store_release`);
//! * `bind_entity` / `remove_entity` / `release_missing` — object id ↔ ECS
//!   entity (`net_destroy`, despawn);
//! * `set_owner` / `drop_owner` — owner scope (addon/module unload);
//! * `clear` — new game / level change (`gwe.script.store_clear`);
//! * `snapshot` / `restore` — deterministic binary payload (additive
//!   `Script` section 9 of the `WorldSim` snapshot).
//!
//! Nothing is allocated before the first `acquire`: an empty store is two empty
//! `BTreeMap`s and a counter. No work happens in the simulation tick.

mod mirror;

pub use mirror::{mirror_keys, MirrorField, MirrorKind, ScriptFields};

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use gwe_core::EntityId;
use gwe_lua_api::{ScriptScalar, ScriptStoreHost, ScriptStoreRef};
use gwe_world::snapshot::{Reader, Writer};

/// One `db.storage[id]` record in the Rust index.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptRecord {
    /// X-Ray object id (`db.storage[id]` key).
    pub id: u32,
    /// Generation of the record (`0` is never used); part of [`ScriptStore::handle`].
    pub generation: u32,
    /// ECS entity bound to the record (`net_spawn` / `net_destroy`).
    pub entity: Option<EntityId>,
    /// Owner scope (addon / module) for `drop_owner` cleanup.
    pub owner: Option<u64>,
    /// White-listed scalar mirror.
    pub fields: ScriptFields,
}

/// Deterministic script store: `object id -> record`, `entity -> object id`.
#[derive(Clone, Debug, Default)]
pub struct ScriptStore {
    records: BTreeMap<u32, ScriptRecord>,
    by_entity: BTreeMap<EntityId, u32>,
    next_generation: u32,
    // Local to the running VM. Snapshot bytes and replay hashes stay stable.
    restore_epoch: u32,
}

impl ScriptStore {
    /// Empty store (no allocation until the first record).
    pub fn new() -> Self {
        Self::default()
    }

    fn fresh_generation(&mut self) -> u32 {
        self.next_generation = self.next_generation.wrapping_add(1);
        if self.next_generation == 0 {
            self.next_generation = 1;
        }
        self.next_generation
    }

    /// Creates the record of `id` when missing; returns `true` when a new
    /// record was created.
    pub fn acquire(&mut self, id: u32) -> bool {
        if self.records.contains_key(&id) {
            return false;
        }
        let generation = self.fresh_generation();
        self.records.insert(
            id,
            ScriptRecord {
                id,
                generation,
                entity: None,
                owner: None,
                fields: ScriptFields::new(),
            },
        );
        true
    }

    /// Removes the record of `id` (and its entity binding); returns `true` when
    /// a record existed.
    pub fn release(&mut self, id: u32) -> bool {
        match self.records.remove(&id) {
            Some(record) => {
                if let Some(entity) = record.entity {
                    if self.by_entity.get(&entity) == Some(&id) {
                        self.by_entity.remove(&entity);
                    }
                }
                true
            }
            None => false,
        }
    }

    /// Whether the record of `id` exists.
    pub fn has(&self, id: u32) -> bool {
        self.records.contains_key(&id)
    }

    /// Number of records.
    pub fn count(&self) -> usize {
        self.records.len()
    }

    /// Whether the store is empty.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Record of `id`.
    pub fn record(&self, id: u32) -> Option<&ScriptRecord> {
        self.records.get(&id)
    }

    /// Mirror of `id`.
    pub fn fields(&self, id: u32) -> Option<&ScriptFields> {
        self.records.get(&id).map(|record| &record.fields)
    }

    /// Mutable mirror of `id`.
    pub fn fields_mut(&mut self, id: u32) -> Option<&mut ScriptFields> {
        self.records.get_mut(&id).map(|record| &mut record.fields)
    }

    /// Object ids in ascending order (deterministic iteration).
    pub fn ids(&self) -> Vec<u32> {
        self.records.keys().copied().collect()
    }

    /// Records in ascending id order.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &ScriptRecord)> {
        self.records.iter().map(|(id, record)| (*id, record))
    }

    /// Binds `entity` to the record of `id` (the record must exist). If the
    /// entity was bound to another record, that binding is removed (the record
    /// itself stays).
    pub fn bind_entity(&mut self, id: u32, entity: EntityId) -> bool {
        let Some(previous) = self.records.get(&id).map(|record| record.entity) else {
            return false;
        };
        if let Some(previous) = previous {
            if self.by_entity.get(&previous) == Some(&id) {
                self.by_entity.remove(&previous);
            }
        }
        if let Some(other) = self.by_entity.remove(&entity) {
            if other != id {
                if let Some(other_record) = self.records.get_mut(&other) {
                    other_record.entity = None;
                }
            }
        }
        if let Some(record) = self.records.get_mut(&id) {
            record.entity = Some(entity);
        }
        self.by_entity.insert(entity, id);
        true
    }

    /// Removes the entity binding of `id` (the record stays).
    pub fn unbind_entity(&mut self, id: u32) -> Option<EntityId> {
        let entity = self.records.get_mut(&id)?.entity.take()?;
        if self.by_entity.get(&entity) == Some(&id) {
            self.by_entity.remove(&entity);
        }
        Some(entity)
    }

    /// Entity bound to `id`.
    pub fn entity_of(&self, id: u32) -> Option<EntityId> {
        self.records.get(&id).and_then(|record| record.entity)
    }

    /// Object id bound to `entity`.
    pub fn id_of_entity(&self, entity: EntityId) -> Option<u32> {
        self.by_entity.get(&entity).copied()
    }

    /// Releases the record bound to `entity` (`net_destroy` / entity removal);
    /// returns the removed object id.
    pub fn remove_entity(&mut self, entity: EntityId) -> Option<u32> {
        let id = self.by_entity.remove(&entity)?;
        if let Some(record) = self.records.get_mut(&id) {
            record.entity = None;
        }
        self.release(id);
        Some(id)
    }

    /// Releases every record whose bound entity no longer exists (`exists`
    /// answers `false`); records without an entity are kept. Returns the number
    /// released.
    pub fn release_missing<F>(&mut self, exists: F) -> usize
    where
        F: Fn(EntityId) -> bool,
    {
        let missing: Vec<u32> = self
            .records
            .values()
            .filter(|record| match record.entity {
                Some(entity) => !exists(entity),
                None => false,
            })
            .map(|record| record.id)
            .collect();
        for id in &missing {
            self.release(*id);
        }
        missing.len()
    }

    /// Tags the record of `id` with an owner scope (`None` clears it).
    pub fn set_owner(&mut self, id: u32, owner: Option<u64>) -> bool {
        match self.records.get_mut(&id) {
            Some(record) => {
                record.owner = owner;
                true
            }
            None => false,
        }
    }

    /// Releases every record tagged with `owner` (addon/module unload); returns
    /// the number released.
    pub fn drop_owner(&mut self, owner: u64) -> usize {
        let ids: Vec<u32> = self
            .records
            .values()
            .filter(|record| record.owner == Some(owner))
            .map(|record| record.id)
            .collect();
        for id in &ids {
            self.release(*id);
        }
        ids.len()
    }

    /// Handle of the record (`generation << 32 | id`) or `None`.
    pub fn handle(&self, id: u32) -> Option<u64> {
        self.records
            .get(&id)
            .map(|record| (u64::from(record.generation) << 32) | u64::from(id))
    }

    fn proxy_token(&self, id: u32) -> Option<u64> {
        let record = self.records.get(&id)?;
        Some((u64::from(self.restore_epoch) << 32) | u64::from(record.generation))
    }

    /// Sets (`Some`) or clears (`None`) a white-listed mirror field; creates
    /// the record when needed. Returns `false` for a key outside the white list
    /// or an incompatible scalar type (the record is not created then).
    pub fn set_field(&mut self, id: u32, key: &str, value: Option<ScriptScalar>) -> bool {
        let Some(field) = MirrorField::parse(key) else {
            return false;
        };
        if let Some(record) = self.records.get_mut(&id) {
            return record.fields.set(field, value);
        }
        let mut fields = ScriptFields::default();
        if !fields.set(field, value) || !self.acquire(id) {
            return false;
        }
        self.records.get_mut(&id).unwrap().fields = fields;
        true
    }

    /// Reads a white-listed mirror field (`None` when unset, unknown or the
    /// record is missing).
    pub fn get_field(&self, id: u32, key: &str) -> Option<ScriptScalar> {
        self.records.get(&id)?.fields.get_by_key(key)
    }

    /// Drops every record; returns how many were removed.
    pub fn clear(&mut self) -> usize {
        let removed = self.records.len();
        self.records.clear();
        self.by_entity.clear();
        removed
    }

    /// Serialises the index and the mirror fields into a deterministic binary
    /// payload (ascending ids, white-list field order).
    pub fn snapshot(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(16 + self.records.len() * 64);
        w.u32(1); // version
        w.u32(self.records.len() as u32);
        for record in self.records.values() {
            w.u32(record.id);
            w.u32(record.generation);
            match record.entity {
                Some(entity) => {
                    w.bool(true);
                    w.u64(entity.raw());
                }
                None => w.bool(false),
            }
            match record.owner {
                Some(owner) => {
                    w.bool(true);
                    w.u64(owner);
                }
                None => w.bool(false),
            }
            w.u32(record.fields.len() as u32);
            for (field, value) in record.fields.iter() {
                w.str(field.key());
                match value {
                    ScriptScalar::Bool(flag) => {
                        w.u8(0);
                        w.bool(*flag);
                    }
                    ScriptScalar::Int(number) => {
                        w.u8(1);
                        w.u64(*number as u64);
                    }
                    ScriptScalar::Float(number) => {
                        w.u8(2);
                        w.f64(*number);
                    }
                    ScriptScalar::Str(text) => {
                        w.u8(3);
                        w.str(text);
                    }
                }
            }
        }
        w.finish()
    }

    /// Restores a payload written by [`ScriptStore::snapshot`]. The store is
    /// replaced only when the whole payload decodes.
    pub fn restore(&mut self, data: &[u8]) -> Result<(), String> {
        let mut r = Reader::new(data);
        let err = |e: gwe_world::snapshot::SnapshotError| format!("script store snapshot: {e}");
        let version = r.u32().map_err(err)?;
        if version != 1 {
            return Err(format!("script store snapshot: unsupported version {version}"));
        }
        let count = r.u32().map_err(err)? as usize;
        let mut records: BTreeMap<u32, ScriptRecord> = BTreeMap::new();
        let mut by_entity: BTreeMap<EntityId, u32> = BTreeMap::new();
        let mut next_generation = 0u32;
        for _ in 0..count {
            let id = r.u32().map_err(err)?;
            let generation = r.u32().map_err(err)?;
            if generation == 0 {
                return Err(format!("script store snapshot: record {id} has generation 0"));
            }
            let entity = if r.bool().map_err(err)? {
                Some(EntityId::new(r.u64().map_err(err)?))
            } else {
                None
            };
            let owner = if r.bool().map_err(err)? {
                Some(r.u64().map_err(err)?)
            } else {
                None
            };
            let field_count = r.u32().map_err(err)? as usize;
            let mut fields = ScriptFields::new();
            for _ in 0..field_count {
                let key = r.str("mirror field key").map_err(err)?.to_owned();
                let Some(field) = MirrorField::parse(&key) else {
                    return Err(format!("script store snapshot: unknown mirror field '{key}'"));
                };
                let value = match r.u8().map_err(err)? {
                    0 => ScriptScalar::Bool(r.bool().map_err(err)?),
                    1 => ScriptScalar::Int(r.u64().map_err(err)? as i64),
                    2 => ScriptScalar::Float(r.f64().map_err(err)?),
                    3 => ScriptScalar::Str(r.str("mirror field value").map_err(err)?.to_owned()),
                    tag => {
                        return Err(format!(
                            "script store snapshot: unknown value tag {tag} of '{key}'"
                        ))
                    }
                };
                if !fields.set(field, Some(value)) {
                    return Err(format!(
                        "script store snapshot: value of '{key}' does not match its kind"
                    ));
                }
            }
            if records.contains_key(&id) {
                return Err(format!("script store snapshot: duplicate record id {id}"));
            }
            if let Some(entity) = entity {
                if by_entity.insert(entity, id).is_some() {
                    return Err(format!(
                        "script store snapshot: entity {} is bound twice",
                        entity.raw()
                    ));
                }
            }
            next_generation = next_generation.max(generation);
            records.insert(
                id,
                ScriptRecord {
                    id,
                    generation,
                    entity,
                    owner,
                    fields,
                },
            );
        }
        if !r.is_empty() {
            return Err(format!(
                "script store snapshot: {} trailing bytes",
                r.remaining()
            ));
        }
        self.records = records;
        self.by_entity = by_entity;
        self.next_generation = next_generation;
        self.restore_epoch = self.restore_epoch.wrapping_add(1);
        Ok(())
    }
}

/// Shared, interior-mutable script store handed to `gwe-lua-api`
/// (`LuaApiConfig::with_script_store`) and used by the simulation host.
#[derive(Clone, Debug, Default)]
pub struct SharedScriptStore {
    inner: Arc<Mutex<ScriptStore>>,
}

impl SharedScriptStore {
    /// Empty shared store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps an existing store.
    pub fn with_store(store: ScriptStore) -> Self {
        Self {
            inner: Arc::new(Mutex::new(store)),
        }
    }

    /// Locks the inner store (poisoning is recovered: the store holds plain
    /// data and stays consistent).
    pub fn lock(&self) -> MutexGuard<'_, ScriptStore> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Shared handle for [`gwe_lua_api::LuaApiConfig::with_script_store`].
    pub fn as_host(&self) -> ScriptStoreRef {
        Arc::new(self.clone())
    }

    /// Binary snapshot of the store (see [`ScriptStore::snapshot`]).
    pub fn snapshot(&self) -> Vec<u8> {
        self.lock().snapshot()
    }

    /// Restores a snapshot into the store.
    pub fn restore(&self, data: &[u8]) -> Result<(), String> {
        self.lock().restore(data)
    }

    /// See [`ScriptStore::set_field`].
    pub fn set_field(&self, id: u32, key: &str, value: Option<ScriptScalar>) -> bool {
        self.lock().set_field(id, key, value)
    }

    /// See [`ScriptStore::get_field`].
    pub fn get_field(&self, id: u32, key: &str) -> Option<ScriptScalar> {
        self.lock().get_field(id, key)
    }

    /// See [`ScriptStore::bind_entity`].
    pub fn bind_entity(&self, id: u32, entity: EntityId) -> bool {
        self.lock().bind_entity(id, entity)
    }

    /// See [`ScriptStore::remove_entity`].
    pub fn remove_entity(&self, entity: EntityId) -> Option<u32> {
        self.lock().remove_entity(entity)
    }

    /// See [`ScriptStore::release_missing`].
    pub fn release_missing<F>(&self, exists: F) -> usize
    where
        F: Fn(EntityId) -> bool,
    {
        self.lock().release_missing(exists)
    }
}

impl ScriptStoreHost for SharedScriptStore {
    fn acquire(&self, id: u32) -> bool {
        self.lock().acquire(id)
    }

    fn release(&self, id: u32) -> bool {
        self.lock().release(id)
    }

    fn has(&self, id: u32) -> bool {
        self.lock().has(id)
    }

    fn ids(&self) -> Vec<u32> {
        self.lock().ids()
    }

    fn count(&self) -> usize {
        self.lock().count()
    }

    fn handle(&self, id: u32) -> Option<u64> {
        self.lock().handle(id)
    }

    fn proxy_token(&self, id: u32) -> Option<u64> {
        self.lock().proxy_token(id)
    }

    fn proxy_set(&self, id: u32, token: u64, key: &str, value: Option<ScriptScalar>) -> bool {
        let mut store = self.lock();
        if store.proxy_token(id) != Some(token) {
            return false;
        }
        store.fields_mut(id).is_some_and(|fields| fields.set_by_key(key, value))
    }

    fn proxy_release(&self, id: u32, token: u64) -> bool {
        let mut store = self.lock();
        store.proxy_token(id) == Some(token) && store.release(id)
    }

    fn checkpoint(&self) -> Option<Box<dyn FnOnce() + Send>> {
        let target = self.clone();
        let saved = self.lock().clone();
        Some(Box::new(move || *target.lock() = saved))
    }

    fn set_field(&self, id: u32, key: &str, value: Option<ScriptScalar>) -> bool {
        self.lock().set_field(id, key, value)
    }

    fn get_field(&self, id: u32, key: &str) -> Option<ScriptScalar> {
        self.lock().get_field(id, key)
    }

    fn field_keys(&self) -> Vec<&'static str> {
        mirror_keys()
    }

    fn clear(&self) -> usize {
        self.lock().clear()
    }

    fn entity(&self, id: u32) -> Option<u64> {
        self.lock().entity_of(id).map(EntityId::raw)
    }

    fn release_entity(&self, entity: u64) -> Option<u32> {
        self.lock().remove_entity(EntityId::new(entity))
    }
}

#[cfg(test)]
mod tests;
