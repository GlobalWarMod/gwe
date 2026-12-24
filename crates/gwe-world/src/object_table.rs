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
    /// table is not changed on error.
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
        // Binding the legacy id natively makes an older remap entry for it stale.
        if object_id.is_legacy() {
            self.remap.remove(&object_id);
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
    /// Remap entries pointing at the removed id become stale and are dropped as well.
    pub fn unbind(&mut self, entity: EntityId) -> Option<ObjectId> {
        let object_id = self.by_entity.remove(&entity)?;
        self.by_object.remove(&object_id);
        self.remap.retain(|_, actual| *actual != object_id);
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
            self.remap.entry(legacy).or_insert(object_id);
            return Ok(LegacyAssignment {
                object_id,
                legacy: Some(legacy),
                remapped: true,
            });
        }
        self.by_entity.insert(entity, legacy);
        self.by_object.insert(legacy, entity);
        // The legacy id is bound natively again; an older remap entry is stale.
        self.remap.remove(&legacy);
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
    pub fn clear(&mut self) {
        self.by_entity.clear();
        self.by_object.clear();
        self.remap.clear();
        self.next_dynamic = ObjectId::FIRST_DYNAMIC.raw();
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
}
