//! Gameplay object ids: the bidirectional `ObjectId <-> EntityId` table (decision D26, wave 21A).
//!
//! [`ObjectTable`] is the bridge between the dense, process-local ECS key ([`EntityId`]) and the
//! gameplay identity ([`ObjectId`]) that survives the network, the save file and shows up in Lua.
//! It is also a `bevy_ecs` resource and is available from [`crate::GameWorld::object_registry`].
//!
//! # Legacy rules (X-Ray `all.spawn` / `level.spawn`)
//!
//! * [`ObjectTable::assign_legacy`] takes the `_OBJECT_ID` `u16` of a spawn packet
//!   (`gwe_alife::SpawnObject::id`, *not* `spawn_id`):
//!   * `1..=0xFFFE` and the id is free -> the object keeps the legacy id;
//!   * `1..=0xFFFE` and the id is already taken by another object (an `all.spawn` object and a
//!     `level.spawn` object sharing one id) -> the incoming object is *not* rejected and does not
//!     panic: it gets the next dynamic id `0x1_0000..`, and the mapping
//!     `legacy id -> actual ObjectId` is recorded in the remap table (first collision wins, so
//!     `resolve_legacy(id)` is stable);
//!   * `0` / `0xFFFF` (X-Ray sentinels for "not an ALife dynamic object") -> dynamic id, no remap.
//! * [`ObjectTable::assign_dynamic`] allocates from the monotonic dynamic range; ids are never
//!   reused inside a session. When the range is exhausted the call fails with
//!   [`ObjectTableError::DynamicExhausted`] (start a new session/epoch instead of wrapping).
//! * An explicit [`ObjectTable::bind`] of a dynamic-range id advances the dynamic counter past
//!   that id (plan 79/I2), so a later `assign_dynamic` never reissues a manually bound / restored
//!   id even after the bound object is unbound.
//! * [`ObjectTable::resolve_legacy`] is the Lua-compatibility lookup: it returns the actual id of
//!   the colliding object when the legacy id was remapped, otherwise the legacy id itself when it
//!   is bound, otherwise `None`.
//! * [`ObjectTable::bind`] rejects the reserved values (`INVALID`, `NONE`, `RESERVED`) and both
//!   kinds of duplicates; nothing in the table ever panics.

use std::collections::BTreeMap;
use std::fmt;

use bevy_ecs::prelude::Resource;
use gwe_core::{EntityId, ObjectId};

/// Result of [`ObjectTable::assign_legacy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LegacyAssignment {
    /// The id actually bound to the entity.
    pub object_id: ObjectId,
    /// The legacy id requested by the spawn packet (`None` when the spawn id was not a legacy id,
    /// i.e. `0` or `0xFFFF`).
    pub legacy: Option<ObjectId>,
    /// `true` when the legacy id was already taken and a dynamic id had to be allocated (the
    /// mapping is recorded in the remap table).
    pub remapped: bool,
}

/// Errors of the object table operations. The table is left untouched when an operation fails.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ObjectTableError {
    /// The id is `INVALID` (`0`), `NONE` (`0xFFFF`) or `RESERVED` (`0xFFFF_FFFF`).
    ReservedId(ObjectId),
    /// The entity already has an object id.
    EntityAlreadyBound {
        /// The entity that was passed in.
        entity: EntityId,
        /// The id it is already bound to.
        existing: ObjectId,
    },
    /// The object id is already bound to another entity.
    ObjectAlreadyBound {
        /// The contested object id.
        object_id: ObjectId,
        /// The entity that owns it.
        entity: EntityId,
    },
    /// The dynamic range `0x1_0000..=0xFFFF_FFFE` is exhausted; start a new session/epoch.
    DynamicExhausted {
        /// The counter value that overflowed.
        next: u32,
    },
}

impl fmt::Display for ObjectTableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ObjectTableError::ReservedId(id) => write!(f, "{id} is a reserved object id"),
            ObjectTableError::EntityAlreadyBound { entity, existing } => {
                write!(f, "entity {entity} is already bound to object {existing}")
            }
            ObjectTableError::ObjectAlreadyBound { object_id, entity } => {
                write!(f, "object {object_id} is already bound to entity {entity}")
            }
            ObjectTableError::DynamicExhausted { next } => write!(
                f,
                "dynamic object ids exhausted at {next} (max {})",
                ObjectId::LAST_DYNAMIC.raw()
            ),
        }
    }
}

impl std::error::Error for ObjectTableError {}

/// Bidirectional `ObjectId <-> EntityId` table with the X-Ray legacy rules (see [module docs](self)).
///
/// Backed by two `BTreeMap`s (deterministic iteration order, no hashing) plus the legacy remap
/// table; every operation is `O(log n)` and none of them panic.
#[derive(Resource, Clone, Debug, PartialEq, Eq)]
pub struct ObjectTable {
    by_entity: BTreeMap<EntityId, ObjectId>,
    by_object: BTreeMap<ObjectId, EntityId>,
    remap: BTreeMap<ObjectId, ObjectId>,
    /// Reverse of `remap` (`actual -> legacy`), only for redirected objects, so an `unbind` of
    /// one object touches its own remap entry instead of scanning every redirection (plan 79/I2).
    remap_rev: BTreeMap<ObjectId, ObjectId>,
    next_dynamic: u32,
}

impl Default for ObjectTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ObjectTable {
    /// Creates an empty table whose dynamic counter starts at [`ObjectId::FIRST_DYNAMIC`].
    pub fn new() -> Self {
        Self {
            by_entity: BTreeMap::new(),
            by_object: BTreeMap::new(),
            remap: BTreeMap::new(),
            remap_rev: BTreeMap::new(),
            next_dynamic: ObjectId::FIRST_DYNAMIC.raw(),
        }
    }

    /// Creates an empty table with an explicit dynamic counter (restored from a save/snapshot).
    ///
    /// Values below [`ObjectId::FIRST_DYNAMIC`] are clamped up to it.
    pub fn with_next_dynamic(first: u32) -> Self {
        let mut table = Self::new();
        table.next_dynamic = first.max(ObjectId::FIRST_DYNAMIC.raw());
        table
    }

    /// Number of bound objects.
    pub fn len(&self) -> usize {
        self.by_entity.len()
    }

    /// `true` when no object is bound.
    pub fn is_empty(&self) -> bool {
        self.by_entity.is_empty()
    }

    /// The next candidate raw value of the dynamic counter.
    pub fn next_dynamic(&self) -> u32 {
        self.next_dynamic
    }

    /// Binds `object_id` to `entity` as-is (validated, no legacy remap).
    ///
    /// Returns an error for reserved ids (`INVALID`, `NONE`, `RESERVED`) and for duplicates; the
    /// table is not changed on error. Binding a dynamic-range id moves the dynamic counter past
    /// it (plan 79/I2), so the id is never handed out again by [`Self::assign_dynamic`].
    pub fn bind(&mut self, entity: EntityId, object_id: ObjectId) -> Result<(), ObjectTableError> {
        if !object_id.is_valid() {
            return Err(ObjectTableError::ReservedId(object_id));
        }
        if let Some(existing) = self.by_entity.get(&entity) {
            return Err(ObjectTableError::EntityAlreadyBound {
                entity,
                existing: *existing,
            });
        }
        if let Some(owner) = self.by_object.get(&object_id) {
            return Err(ObjectTableError::ObjectAlreadyBound {
                object_id,
                entity: *owner,
            });
        }
        self.by_entity.insert(entity, object_id);
        self.by_object.insert(object_id, entity);
        if object_id.is_legacy() {
            // Binding the legacy id natively makes an older remap entry for it stale.
            self.drop_remap(object_id);
        } else if object_id.raw() >= self.next_dynamic {
            // Plan 79/I2: an explicit (imported / restored) dynamic id must never be reissued
            // by the monotonic allocator, even after this object is unbound.
            self.next_dynamic = object_id.raw() + 1;
        }
        Ok(())
    }

    /// Object id bound to `entity`, if any.
    pub fn object_id(&self, entity: EntityId) -> Option<ObjectId> {
        self.by_entity.get(&entity).copied()
    }

    /// Entity bound to `object_id`, if any.
    pub fn entity(&self, object_id: ObjectId) -> Option<EntityId> {
        self.by_object.get(&object_id).copied()
    }

    /// Removes the binding of `entity` and returns its object id.
    ///
    /// A remap entry pointing at the removed id becomes stale and is dropped as well (through
    /// the reverse redirection table, so an unrelated dynamic id is `O(log n)`).
    pub fn unbind(&mut self, entity: EntityId) -> Option<ObjectId> {
        let object_id = self.by_entity.remove(&entity)?;
        self.by_object.remove(&object_id);
        if let Some(legacy) = self.remap_rev.remove(&object_id) {
            self.remap.remove(&legacy);
        }
        Some(object_id)
    }

    /// Registers an object that comes from a spawn file with the X-Ray `_OBJECT_ID` `spawn_id`.
    ///
    /// * a free legacy id (`1..=0xFFFE`) is kept as-is;
    /// * an already taken legacy id -> the entity gets the next dynamic id and the mapping
    ///   `legacy -> dynamic` is stored in the remap table ([`Self::resolve_legacy`]);
    /// * `0` / `0xFFFF` (no legacy id) -> the entity gets the next dynamic id, no remap entry.
    pub fn assign_legacy(
        &mut self,
        entity: EntityId,
        spawn_id: u16,
    ) -> Result<LegacyAssignment, ObjectTableError> {
        if let Some(existing) = self.by_entity.get(&entity) {
            return Err(ObjectTableError::EntityAlreadyBound {
                entity,
                existing: *existing,
            });
        }
        let Some(legacy) = ObjectId::from_legacy(spawn_id) else {
            let object_id = self.alloc_dynamic()?;
            self.by_entity.insert(entity, object_id);
            self.by_object.insert(object_id, entity);
            return Ok(LegacyAssignment {
                object_id,
                legacy: None,
                remapped: false,
            });
        };
        if self.by_object.contains_key(&legacy) {
            let object_id = self.alloc_dynamic()?;
            self.by_entity.insert(entity, object_id);
            self.by_object.insert(object_id, entity);
            // First collision wins so `resolve_legacy` stays stable for Lua scripts.
            if !self.remap.contains_key(&legacy) {
                self.remap.insert(legacy, object_id);
                self.remap_rev.insert(object_id, legacy);
            }
            return Ok(LegacyAssignment {
                object_id,
                legacy: Some(legacy),
                remapped: true,
            });
        }
        self.by_entity.insert(entity, legacy);
        self.by_object.insert(legacy, entity);
        // The legacy id is bound natively again; an older remap entry is stale.
        self.drop_remap(legacy);
        Ok(LegacyAssignment {
            object_id: legacy,
            legacy: Some(legacy),
            remapped: false,
        })
    }

    /// Binds the next dynamic id to `entity` (monotonic counter, ids are never reused).
    pub fn assign_dynamic(&mut self, entity: EntityId) -> Result<ObjectId, ObjectTableError> {
        if let Some(existing) = self.by_entity.get(&entity) {
            return Err(ObjectTableError::EntityAlreadyBound {
                entity,
                existing: *existing,
            });
        }
        let object_id = self.alloc_dynamic()?;
        self.by_entity.insert(entity, object_id);
        self.by_object.insert(object_id, entity);
        Ok(object_id)
    }

    /// Resolves a legacy X-Ray id to the actual `ObjectId` (Lua compatibility lookup).
    ///
    /// Returns the remapped id for a collided legacy id, the legacy id itself when it is bound
    /// natively, and `None` when neither holds.
    pub fn resolve_legacy(&self, legacy: ObjectId) -> Option<ObjectId> {
        if let Some(actual) = self.remap.get(&legacy) {
            return Some(*actual);
        }
        self.by_object.contains_key(&legacy).then_some(legacy)
    }

    /// The legacy remap table (`legacy id -> actual ObjectId`), populated by collisions only.
    pub fn remap(&self) -> &BTreeMap<ObjectId, ObjectId> {
        &self.remap
    }

    /// Iterates over `(entity, object id)` pairs in ascending entity order.
    pub fn iter(&self) -> impl Iterator<Item = (EntityId, ObjectId)> + '_ {
        self.by_entity.iter().map(|(entity, object)| (*entity, *object))
    }

    /// Removes all bindings, the remap table and resets the dynamic counter.
    ///
    /// This starts a new epoch (plan 79/I2): the dynamic counter restarts at
    /// [`ObjectId::FIRST_DYNAMIC`], so ids handed out before `clear` may be issued again and a
    /// caller must not keep old ids across a `clear`.
    pub fn clear(&mut self) {
        self.by_entity.clear();
        self.by_object.clear();
        self.remap.clear();
        self.remap_rev.clear();
        self.next_dynamic = ObjectId::FIRST_DYNAMIC.raw();
    }

    /// Drops the remap entry of `legacy` and its reverse entry (the redirected object is gone or
    /// the legacy id got a native binding again).
    fn drop_remap(&mut self, legacy: ObjectId) {
        if let Some(actual) = self.remap.remove(&legacy) {
            self.remap_rev.remove(&actual);
        }
    }

    /// Allocates the next free dynamic id without binding it.
    fn alloc_dynamic(&mut self) -> Result<ObjectId, ObjectTableError> {
        let mut candidate = self.next_dynamic.max(ObjectId::FIRST_DYNAMIC.raw());
        loop {
            if candidate > ObjectId::LAST_DYNAMIC.raw() {
                self.next_dynamic = candidate;
                return Err(ObjectTableError::DynamicExhausted { next: candidate });
            }
            let id = ObjectId::new(candidate);
            candidate += 1;
            if !self.by_object.contains_key(&id) {
                self.next_dynamic = candidate;
                return Ok(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eid(raw: u64) -> EntityId {
        EntityId::new(raw)
    }

    #[test]
    fn legacy_ids_are_preserved() {
        let mut table = ObjectTable::new();
        let first = table.assign_legacy(eid(1), 1).unwrap();
        assert_eq!(first.object_id, ObjectId::LEGACY_MIN);
        assert_eq!(first.legacy, Some(ObjectId::LEGACY_MIN));
        assert!(!first.remapped);

        let last = table.assign_legacy(eid(2), 0xFFFE).unwrap();
        assert_eq!(last.object_id, ObjectId::LEGACY_MAX);
        assert!(last.object_id.is_legacy());
        assert!(!last.remapped);

        assert_eq!(table.object_id(eid(1)), Some(ObjectId::new(1)));
        assert_eq!(table.entity(ObjectId::new(0xFFFE)), Some(eid(2)));
        assert_eq!(table.resolve_legacy(ObjectId::new(1)), Some(ObjectId::new(1)));
        assert!(table.remap().is_empty());
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn colliding_legacy_ids_get_dynamic_ids_and_remap() {
        let mut table = ObjectTable::new();
        // `all.spawn` object with _OBJECT_ID 42 arrives first and keeps the id.
        let a = table.assign_legacy(eid(1), 42).unwrap();
        assert_eq!(a.object_id, ObjectId::new(42));
        assert!(!a.remapped);
        // `level.spawn` object with the same _OBJECT_ID: no panic, dynamic id + remap.
        let b = table.assign_legacy(eid(2), 42).unwrap();
        assert_eq!(b.object_id, ObjectId::FIRST_DYNAMIC);
        assert!(b.object_id.is_dynamic());
        assert_eq!(b.legacy, Some(ObjectId::new(42)));
        assert!(b.remapped);

        assert_eq!(table.len(), 2);
        assert_eq!(table.object_id(eid(1)), Some(ObjectId::new(42)));
        assert_eq!(table.object_id(eid(2)), Some(ObjectId::FIRST_DYNAMIC));
        assert_eq!(table.entity(ObjectId::new(42)), Some(eid(1)));
        assert_eq!(table.entity(ObjectId::FIRST_DYNAMIC), Some(eid(2)));
        // Lua lookup: legacy 42 -> the colliding object's actual id.
        assert_eq!(
            table.resolve_legacy(ObjectId::new(42)),
            Some(ObjectId::FIRST_DYNAMIC)
        );
        assert_eq!(
            table.remap().get(&ObjectId::new(42)),
            Some(&ObjectId::FIRST_DYNAMIC)
        );

        // A third object with legacy 42 gets another dynamic id; the first remap entry wins.
        let c = table.assign_legacy(eid(3), 42).unwrap();
        assert_eq!(c.object_id, ObjectId::new(0x1_0001));
        assert!(c.remapped);
        assert_eq!(
            table.resolve_legacy(ObjectId::new(42)),
            Some(ObjectId::FIRST_DYNAMIC)
        );
        assert_eq!(table.len(), 3);
    }

    #[test]
    fn non_legacy_spawn_ids_fall_back_to_dynamic() {
        let mut table = ObjectTable::new();
        let zero = table.assign_legacy(eid(1), 0).unwrap();
        let none = table.assign_legacy(eid(2), 0xFFFF).unwrap();
        assert_eq!(zero.object_id, ObjectId::FIRST_DYNAMIC);
        assert_eq!(zero.legacy, None);
        assert!(!zero.remapped);
        assert_eq!(none.object_id, ObjectId::new(0x1_0001));
        assert_eq!(none.legacy, None);
        assert!(!none.remapped);
        assert!(table.remap().is_empty());
        assert_eq!(table.resolve_legacy(ObjectId::NONE), None);
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn dynamic_ids_are_monotonic_and_never_reused() {
        let mut table = ObjectTable::new();
        let a = table.assign_dynamic(eid(1)).unwrap();
        let b = table.assign_dynamic(eid(2)).unwrap();
        let c = table.assign_dynamic(eid(3)).unwrap();
        assert_eq!(a, ObjectId::new(0x1_0000));
        assert_eq!(b, ObjectId::new(0x1_0001));
        assert_eq!(c, ObjectId::new(0x1_0002));
        assert_eq!(table.unbind(eid(2)), Some(b));
        let d = table.assign_dynamic(eid(4)).unwrap();
        assert_eq!(d, ObjectId::new(0x1_0003));
        assert_eq!(table.entity(b), None);
        assert_eq!(table.object_id(eid(2)), None);
        assert_eq!(table.len(), 3);
    }

    #[test]
    fn dynamic_exhaustion_is_reported_without_panicking() {
        let mut table = ObjectTable::with_next_dynamic(ObjectId::LAST_DYNAMIC.raw());
        assert_eq!(
            table.assign_dynamic(eid(1)),
            Ok(ObjectId::LAST_DYNAMIC)
        );
        let err = table.assign_dynamic(eid(2)).unwrap_err();
        assert_eq!(err, ObjectTableError::DynamicExhausted { next: 0xFFFF_FFFF });
        assert_eq!(table.object_id(eid(2)), None);
        assert_eq!(table.len(), 1);
        // Legacy collisions also fail cleanly when the dynamic range is exhausted.
        let legacy = table.assign_legacy(eid(3), 77).unwrap();
        assert!(!legacy.remapped);
        assert_eq!(
            table.assign_legacy(eid(4), 77),
            Err(ObjectTableError::DynamicExhausted { next: 0xFFFF_FFFF })
        );
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn unbinding_frees_ids_and_clears_stale_remaps() {
        let mut table = ObjectTable::new();
        let first = table.assign_legacy(eid(1), 5).unwrap().object_id;
        let collided = table.assign_legacy(eid(2), 5).unwrap().object_id;
        assert_eq!(first, ObjectId::new(5));
        assert_eq!(collided, ObjectId::FIRST_DYNAMIC);

        // Unbind the native legacy object: the id is free again, the remap stays because its
        // target (the colliding object) is still alive.
        assert_eq!(table.unbind(eid(1)), Some(ObjectId::new(5)));
        assert_eq!(table.object_id(eid(1)), None);
        assert_eq!(table.entity(ObjectId::new(5)), None);
        assert_eq!(table.unbind(eid(1)), None);
        assert_eq!(table.resolve_legacy(ObjectId::new(5)), Some(collided));

        // A new object with legacy 5 gets the legacy id itself and clears the stale remap.
        let reborn = table.assign_legacy(eid(3), 5).unwrap();
        assert_eq!(reborn.object_id, ObjectId::new(5));
        assert!(!reborn.remapped);
        assert_eq!(table.remap().get(&ObjectId::new(5)), None);
        assert_eq!(table.resolve_legacy(ObjectId::new(5)), Some(ObjectId::new(5)));

        // A fresh collision is remapped again, and unbinding its target drops the remap entry.
        let collided2 = table.assign_legacy(eid(4), 5).unwrap();
        assert!(collided2.remapped);
        assert_eq!(collided2.object_id, ObjectId::new(0x1_0001));
        assert_eq!(
            table.resolve_legacy(ObjectId::new(5)),
            Some(collided2.object_id)
        );
        assert_eq!(table.unbind(eid(4)), Some(collided2.object_id));
        assert_eq!(table.remap().get(&ObjectId::new(5)), None);
        assert_eq!(table.resolve_legacy(ObjectId::new(5)), Some(ObjectId::new(5)));
        assert_eq!(table.len(), 2);
    }

    #[test]
    fn bind_rejects_reserved_ids_and_duplicates() {
        let mut table = ObjectTable::new();
        for raw in [0u32, 0xFFFF, 0xFFFF_FFFF] {
            let id = ObjectId::new(raw);
            assert_eq!(
                table.bind(eid(1), id),
                Err(ObjectTableError::ReservedId(id))
            );
        }
        assert!(table.is_empty());
        assert_eq!(table.bind(eid(1), ObjectId::new(7)), Ok(()));
        assert_eq!(
            table.bind(eid(1), ObjectId::new(8)),
            Err(ObjectTableError::EntityAlreadyBound {
                entity: eid(1),
                existing: ObjectId::new(7),
            })
        );
        assert_eq!(
            table.bind(eid(2), ObjectId::new(7)),
            Err(ObjectTableError::ObjectAlreadyBound {
                object_id: ObjectId::new(7),
                entity: eid(1),
            })
        );
        // Failed binds leave the table untouched.
        assert_eq!(table.len(), 1);
        assert_eq!(table.object_id(eid(1)), Some(ObjectId::new(7)));
        assert_eq!(table.entity(ObjectId::new(8)), None);
        assert_eq!(
            table.assign_legacy(eid(1), 9),
            Err(ObjectTableError::EntityAlreadyBound {
                entity: eid(1),
                existing: ObjectId::new(7),
            })
        );
        assert_eq!(
            table.assign_dynamic(eid(1)),
            Err(ObjectTableError::EntityAlreadyBound {
                entity: eid(1),
                existing: ObjectId::new(7),
            })
        );
        // Errors implement Display/Error.
        let _: &dyn std::error::Error = &ObjectTableError::ReservedId(ObjectId::INVALID);
        assert!(!ObjectTableError::ReservedId(ObjectId::INVALID)
            .to_string()
            .is_empty());
    }

    #[test]
    fn iter_matches_both_directions() {
        let mut table = ObjectTable::new();
        table.assign_legacy(eid(10), 100).unwrap();
        table.assign_legacy(eid(11), 100).unwrap();
        table.assign_legacy(eid(12), 101).unwrap();
        table.assign_dynamic(eid(13)).unwrap();
        table.unbind(eid(11));

        let pairs: Vec<(EntityId, ObjectId)> = table.iter().collect();
        assert_eq!(pairs.len(), 3);
        assert_eq!(table.len(), 3);
        for (entity, object) in &pairs {
            assert_eq!(table.object_id(*entity), Some(*object));
            assert_eq!(table.entity(*object), Some(*entity));
            assert!(object.is_valid());
        }
        table.clear();
        assert!(table.is_empty());
        assert_eq!(table.entity(ObjectId::new(100)), None);
        assert!(table.remap().is_empty());
        assert_eq!(table.next_dynamic(), ObjectId::FIRST_DYNAMIC.raw());
    }

    #[test]
    fn ids_stay_in_the_lua_number_range() {
        let mut table = ObjectTable::new();
        let mut ids = vec![table.assign_legacy(eid(1), 0xFFFE).unwrap().object_id];
        for i in 0..1000u64 {
            ids.push(table.assign_dynamic(eid(100 + i)).unwrap());
        }
        for id in ids {
            // Lua 5.1 / LuaJIT numbers are f64: every u32 id is exact, and LuaJIT `bit` ops are
            // 32-bit, so ids must stay <= u32::MAX - 1.
            let as_lua = id.raw() as f64;
            assert_eq!(as_lua as u32, id.raw());
            assert!(id.raw() <= 0xFFFF_FFFE);
        }
    }

    /// Plan 79/I2: `bind(A, 65536) → unbind(A) → assign_dynamic(B)` must not
    /// hand out 65536 again, and exhaustion leaves no partial registration.
    #[test]
    fn explicit_dynamic_bind_advances_the_cursor_past_it() {
        let mut table = ObjectTable::new();
        assert_eq!(table.next_dynamic(), ObjectId::FIRST_DYNAMIC.raw());
        let bound = ObjectId::FIRST_DYNAMIC;
        assert_eq!(table.bind(eid(1), bound), Ok(()));
        assert_eq!(table.next_dynamic(), bound.raw() + 1, "bind advances the cursor");
        assert_eq!(table.unbind(eid(1)), Some(bound));
        let fresh = table.assign_dynamic(eid(2)).unwrap();
        assert_eq!(fresh, ObjectId::new(bound.raw() + 1), "65536 is never reissued");
        assert_ne!(fresh, bound);

        // A legacy-range bind never moves the dynamic cursor.
        let before = table.next_dynamic();
        assert_eq!(table.bind(eid(3), ObjectId::new(7)), Ok(()));
        assert_eq!(table.next_dynamic(), before);

        // Binding the very last dynamic id exhausts the range without wrapping.
        assert_eq!(table.bind(eid(4), ObjectId::LAST_DYNAMIC), Ok(()));
        assert_eq!(table.next_dynamic(), 0xFFFF_FFFF);
        let err = table.assign_dynamic(eid(5)).unwrap_err();
        assert_eq!(err, ObjectTableError::DynamicExhausted { next: 0xFFFF_FFFF });
        assert_eq!(table.object_id(eid(5)), None, "no partial registration");
        assert_eq!(table.entity(ObjectId::LAST_DYNAMIC), Some(eid(4)));
        let len = table.len();
        // A failed legacy collision also registers nothing and leaves the remap untouched.
        assert_eq!(
            table.assign_legacy(eid(6), 7),
            Err(ObjectTableError::DynamicExhausted { next: 0xFFFF_FFFF })
        );
        assert_eq!(table.object_id(eid(6)), None);
        assert_eq!(table.len(), len);
        // Failed binds leave the cursor untouched too.
        let mut fresh = ObjectTable::new();
        assert_eq!(
            fresh.bind(eid(1), ObjectId::new(0)),
            Err(ObjectTableError::ReservedId(ObjectId::new(0)))
        );
        assert_eq!(fresh.next_dynamic(), ObjectId::FIRST_DYNAMIC.raw());
        fresh.bind(eid(1), ObjectId::new(0x1_0042)).unwrap();
        assert_eq!(fresh.next_dynamic(), 0x1_0043);
        assert!(fresh.bind(eid(1), ObjectId::new(0x1_0100)).is_err());
        assert_eq!(fresh.next_dynamic(), 0x1_0043, "failed bind does not move the cursor");
    }

    fn assert_remap_consistent(table: &ObjectTable) {
        assert_eq!(table.remap().len(), table.remap_rev.len(), "remap and reverse agree");
        for (legacy, actual) in table.remap() {
            assert_eq!(table.remap_rev.get(actual), Some(legacy));
        }
        for (actual, legacy) in &table.remap_rev {
            assert_eq!(table.remap.get(legacy), Some(actual));
        }
    }

    /// Plan 79/I2: collisions removed in different orders update the reverse
    /// table without touching unrelated redirects.
    #[test]
    fn collision_removals_in_any_order_keep_the_reverse_remap_exact() {
        let mut table = ObjectTable::new();
        // Legacy 5: native + two collisions (the second collision is not in the remap).
        table.assign_legacy(eid(1), 5).unwrap();
        let d1 = table.assign_legacy(eid(2), 5).unwrap().object_id;
        let d2 = table.assign_legacy(eid(3), 5).unwrap().object_id;
        // Legacy 6: native + one collision.
        table.assign_legacy(eid(4), 6).unwrap();
        let d3 = table.assign_legacy(eid(5), 6).unwrap().object_id;
        // Independent dynamic object.
        let indep = table.assign_dynamic(eid(6)).unwrap();
        assert_eq!(table.remap().len(), 2);
        assert_remap_consistent(&table);
        assert_eq!(table.resolve_legacy(ObjectId::new(5)), Some(d1));
        assert_eq!(table.resolve_legacy(ObjectId::new(6)), Some(d3));

        // Removing the second (unremapped) collision leaves the first remap in place.
        assert_eq!(table.unbind(eid(3)), Some(d2));
        assert_eq!(table.remap().len(), 2);
        assert_eq!(table.resolve_legacy(ObjectId::new(5)), Some(d1));
        assert_remap_consistent(&table);

        // Removing the second redirect (legacy 6) first.
        assert_eq!(table.unbind(eid(5)), Some(d3));
        assert_eq!(table.remap().len(), 1);
        assert_eq!(table.resolve_legacy(ObjectId::new(6)), Some(ObjectId::new(6)));
        assert_eq!(table.resolve_legacy(ObjectId::new(5)), Some(d1));
        assert_remap_consistent(&table);

        // Removing an independent dynamic id leaves every redirect untouched.
        assert_eq!(table.unbind(eid(6)), Some(indep));
        assert_eq!(table.remap().len(), 1);
        assert_eq!(table.resolve_legacy(ObjectId::new(5)), Some(d1));
        assert_remap_consistent(&table);

        // Removing the first redirect drops its entry and its reverse entry.
        assert_eq!(table.unbind(eid(2)), Some(d1));
        assert!(table.remap().is_empty());
        assert!(table.remap_rev.is_empty());
        assert_eq!(table.resolve_legacy(ObjectId::new(5)), Some(ObjectId::new(5)));
        assert_remap_consistent(&table);
        // The unbound slots are free again; the table stays consistent.
        assert_eq!(table.len(), 2, "native 5 and native 6 remain");
    }

    /// Plan 79/I2: native rebinding of a previously redirected legacy id
    /// clears both directions of the remap, and `clear` starts a new epoch.
    #[test]
    fn native_rebinding_and_clear_start_a_clean_epoch() {
        let mut table = ObjectTable::new();
        table.assign_legacy(eid(1), 9).unwrap();
        let collided = table.assign_legacy(eid(2), 9).unwrap().object_id;
        assert_eq!(table.resolve_legacy(ObjectId::new(9)), Some(collided));
        assert_remap_consistent(&table);

        assert_eq!(table.unbind(eid(1)), Some(ObjectId::new(9)));
        assert_eq!(table.resolve_legacy(ObjectId::new(9)), Some(collided), "redirect stays");
        let reborn = table.assign_legacy(eid(3), 9).unwrap();
        assert_eq!(reborn.object_id, ObjectId::new(9));
        assert!(!reborn.remapped);
        assert!(table.remap().is_empty());
        assert!(table.remap_rev.is_empty());
        assert_remap_consistent(&table);

        // A native bind of a legacy id also clears a stale remap in both tables.
        let collided2 = table.assign_legacy(eid(4), 9).unwrap().object_id;
        assert_eq!(table.resolve_legacy(ObjectId::new(9)), Some(collided2));
        assert_eq!(table.unbind(eid(3)), Some(ObjectId::new(9)));
        assert_eq!(table.resolve_legacy(ObjectId::new(9)), Some(collided2));
        assert_remap_consistent(&table);

        table.bind(eid(5), ObjectId::new(9)).unwrap();
        assert!(table.remap().is_empty(), "native bind clears the redirect");
        assert!(table.remap_rev.is_empty());
        assert_eq!(table.unbind(eid(5)), Some(ObjectId::new(9)));
        // The old redirect target is still bound but no longer reachable via legacy 9.
        assert_eq!(
            table.resolve_legacy(ObjectId::new(9)),
            None,
            "the cleared redirect is not resurrected by unbinding the native id"
        );
        assert_eq!(table.unbind(eid(4)), Some(collided2));

        // `clear` starts a new epoch: the dynamic counter and remaps restart.
        let before = table.assign_dynamic(eid(10)).unwrap();
        assert!(before.raw() > ObjectId::FIRST_DYNAMIC.raw());
        table.clear();
        assert_eq!(table.next_dynamic(), ObjectId::FIRST_DYNAMIC.raw(), "clear resets the epoch");
        assert!(table.remap().is_empty() && table.remap_rev.is_empty());
        assert_eq!(table.assign_dynamic(eid(11)).unwrap(), ObjectId::FIRST_DYNAMIC);
    }
}
