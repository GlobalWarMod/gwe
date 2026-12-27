//! Replication object registry (D26/D27, wave 22A): host-authoritative `ObjectId <-> EntityId`
//! mapping with spawn/despawn lifecycle and deterministic, tick-independent ordering.
//!
//! # Why a separate registry
//!
//! [`ObjectTable`] owns the pure `ObjectId <-> EntityId` binding and the X-Ray legacy rules
//! (`all.spawn`/`level.spawn` `_OBJECT_ID` collisions, dynamic counter). The network layer
//! additionally needs, per replicated object, the entity **kind** (what the client spawns:
//! `1` = NPC, `2` = player, ...) and a record of which objects were spawned or removed since the
//! last lifecycle batch was taken. [`ReplicationRegistry`] wraps [`ObjectTable`] with exactly
//! that: it stays `O(log n)`, never panics and keeps every list in ascending [`ObjectId`] order.
//!
//! # Determinism rules
//!
//! * **Host-authoritative ids**: only the host allocates ids (`register_dynamic`,
//!   `register_legacy`); clients receive ids in `SpawnRecord`s and never invent them. Dynamic
//!   ids come from the monotonic [`ObjectId::new_dynamic`] counter (`0x1_0000..=0xFFFF_FFFE`)
//!   and are never reused inside a session.
//! * **Tick-independent ordering**: every iteration and lifecycle list is sorted by [`ObjectId`]
//!   (backed by `BTreeMap`/`BTreeSet`), so the wire bytes do not depend on when a host tick
//!   happened to observe the object or on hash-map iteration order. To make *id assignment*
//!   deterministic too, callers register new entities in ascending entity key order (the host
//!   replication layer sorts the simulation snapshot by entity key before syncing).
//! * **Lifecycle**: `register_*` queues a pending spawn, `unregister` cancels a not-yet-announced
//!   spawn or queues a pending despawn. [`ReplicationRegistry::take_lifecycle`] returns both
//!   lists drained (ascending ids) for a snapshot delta. The pending batch is the difference
//!   between the last announced state and the current live state per affected id (plan 79/I3):
//!   an object registered, announced, removed and re-registered under the same legacy id (and
//!   removed again) is reported as a despawn, never silently dropped; a kind change of a live id
//!   is reported as a despawn followed by a spawn.
//!
//! Client-side object state (`ObjectState`) lives in `gwe_net::DeltaReplica`; this crate has no
//! dependency on the network contract, so the registry only deals in ids, kinds and ticks.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use gwe_core::{EntityId, ObjectId};

use crate::object_table::{LegacyAssignment, ObjectTable, ObjectTableError};

/// Error of the replication registry operations (the registry is left unchanged on error).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReplicationError {
    /// The underlying [`ObjectTable`] rejected the binding (reserved id, duplicate, exhausted).
    Table(ObjectTableError),
    /// The entity has no replicated object.
    UnknownEntity {
        /// Entity that was looked up.
        entity: EntityId,
    },
    /// The object id is not bound to an entity.
    UnknownObject {
        /// Object id that was looked up.
        object: ObjectId,
    },
}

impl fmt::Display for ReplicationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReplicationError::Table(error) => write!(f, "{error}"),
            ReplicationError::UnknownEntity { entity } => {
                write!(f, "entity {entity} has no replicated object")
            }
            ReplicationError::UnknownObject { object } => {
                write!(f, "object {object} is not bound to an entity")
            }
        }
    }
}

impl std::error::Error for ReplicationError {}

impl From<ObjectTableError> for ReplicationError {
    fn from(error: ObjectTableError) -> Self {
        Self::Table(error)
    }
}

/// One replicated object: id, owning entity, kind and the tick it was registered at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegistryEntry {
    /// Gameplay/network object id.
    pub object_id: ObjectId,
    /// Owning ECS entity.
    pub entity: EntityId,
    /// Entity kind sent in the spawn record (`u16`, game-defined).
    pub kind: u16,
    /// Registry tick at registration ([`ReplicationRegistry::tick`]).
    pub spawned_tick: u64,
}

/// Pending lifecycle changes drained by [`ReplicationRegistry::take_lifecycle`].
///
/// The batch is the delta between the last announced state (the previous drained batch, a full
/// snapshot or [`ReplicationRegistry::clear_pending_lifecycle`]) and the current live set. When
/// the same object id changed kind it appears in both lists: apply `despawns` before `spawns`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LifecycleBatch {
    /// New objects to announce (ascending ids).
    pub spawns: Vec<ObjectId>,
    /// Removed objects to announce (ascending ids).
    pub despawns: Vec<ObjectId>,
}

impl LifecycleBatch {
    /// `true` when no spawn or despawn is pending.
    pub fn is_empty(&self) -> bool {
        self.spawns.is_empty() && self.despawns.is_empty()
    }
}

/// Host-authoritative replicated object registry (see the [module docs](self)).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplicationRegistry {
    table: ObjectTable,
    kinds: BTreeMap<ObjectId, u16>,
    created_at: BTreeMap<ObjectId, u64>,
    /// Last state announced to the peers (`object id -> kind`): updated by
    /// [`ReplicationRegistry::take_lifecycle`] and [`ReplicationRegistry::clear_pending_lifecycle`].
    /// The pending batch is always the diff between this map and the live `kinds` (plan 79/I3).
    announced: BTreeMap<ObjectId, u16>,
    tick: u64,
}

impl ReplicationRegistry {
    /// Empty registry with the dynamic counter at [`ObjectId::FIRST_DYNAMIC`].
    pub fn new() -> Self {
        Self {
            table: ObjectTable::new(),
            kinds: BTreeMap::new(),
            created_at: BTreeMap::new(),
            announced: BTreeMap::new(),
            tick: 0,
        }
    }

    /// Empty registry with an explicit dynamic counter (restored from a save/snapshot).
    pub fn with_next_dynamic(first: u32) -> Self {
        Self {
            table: ObjectTable::with_next_dynamic(first),
            ..Self::new()
        }
    }

    /// Number of live replicated objects.
    pub fn len(&self) -> usize {
        self.table.len()
    }

    /// `true` when no replicated object is registered.
    pub fn is_empty(&self) -> bool {
        self.table.is_empty()
    }

    /// Next raw value of the dynamic id counter.
    pub fn next_dynamic(&self) -> u32 {
        self.table.next_dynamic()
    }

    /// Current lifecycle tick (set by [`ReplicationRegistry::set_tick`]).
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Sets the tick recorded in [`RegistryEntry::spawned_tick`] and used for diagnostics.
    pub fn set_tick(&mut self, tick: u64) {
        self.tick = tick;
    }

    /// Registers `entity` with the next dynamic id (host-authoritative API).
    ///
    /// Fails when the entity is already registered or the dynamic range is exhausted; the
    /// registry is unchanged on error. Queues a pending spawn.
    pub fn register_dynamic(
        &mut self,
        entity: EntityId,
        kind: u16,
    ) -> Result<ObjectId, ReplicationError> {
        let object_id = self.table.assign_dynamic(entity)?;
        self.record(object_id, kind);
        Ok(object_id)
    }

    /// Registers `entity` from a spawn file `_OBJECT_ID` (`all.spawn`/`level.spawn`): a free
    /// legacy id is kept, a collision is remapped to a dynamic id (see [`ObjectTable`]).
    /// Queues a pending spawn.
    pub fn register_legacy(
        &mut self,
        entity: EntityId,
        kind: u16,
        spawn_id: u16,
    ) -> Result<LegacyAssignment, ReplicationError> {
        let assignment = self.table.assign_legacy(entity, spawn_id)?;
        self.record(assignment.object_id, kind);
        Ok(assignment)
    }

    fn record(&mut self, object_id: ObjectId, kind: u16) {
        self.kinds.insert(object_id, kind);
        self.created_at.insert(object_id, self.tick);
    }

    /// Unregisters the object bound to `entity` and returns its id, if any.
    ///
    /// A spawn that was never drained from [`ReplicationRegistry::take_lifecycle`] is cancelled
    /// (the object was never announced, so the diff reports nothing); an announced object is
    /// reported as a pending despawn.
    pub fn unregister(&mut self, entity: EntityId) -> Option<ObjectId> {
        let object_id = self.table.unbind(entity)?;
        self.kinds.remove(&object_id);
        self.created_at.remove(&object_id);
        Some(object_id)
    }

    /// Object id bound to `entity`.
    pub fn object_id(&self, entity: EntityId) -> Option<ObjectId> {
        self.table.object_id(entity)
    }

    /// Entity bound to `object_id`.
    pub fn entity(&self, object_id: ObjectId) -> Option<EntityId> {
        self.table.entity(object_id)
    }

    /// Kind of `object_id`, if registered.
    pub fn kind(&self, object_id: ObjectId) -> Option<u16> {
        self.kinds.get(&object_id).copied()
    }

    /// Full registry entry of `object_id`.
    pub fn entry(&self, object_id: ObjectId) -> Option<RegistryEntry> {
        let entity = self.table.entity(object_id)?;
        Some(RegistryEntry {
            object_id,
            entity,
            kind: *self.kinds.get(&object_id)?,
            spawned_tick: self.created_at.get(&object_id).copied().unwrap_or(0),
        })
    }

    /// Full registry entry of the object bound to `entity`.
    pub fn entry_by_entity(&self, entity: EntityId) -> Option<RegistryEntry> {
        let object_id = self.table.object_id(entity)?;
        self.entry(object_id)
    }

    /// Live object ids in ascending [`ObjectId`] order (tick-independent).
    pub fn object_ids(&self) -> impl Iterator<Item = ObjectId> + '_ {
        self.kinds.keys().copied()
    }

    /// Live `(object_id, entity)` pairs in ascending object id order.
    pub fn iter(&self) -> impl Iterator<Item = RegistryEntry> + '_ {
        self.kinds
            .keys()
            .filter_map(|object_id| self.entry(*object_id))
    }

    /// Pending spawns (ascending), without draining.
    ///
    /// Computed as the diff between the last announced state and the live objects.
    pub fn pending_spawns(&self) -> Vec<ObjectId> {
        self.pending_batch().spawns
    }

    /// Pending despawns (ascending), without draining.
    ///
    /// Computed as the diff between the last announced state and the live objects.
    pub fn pending_despawns(&self) -> Vec<ObjectId> {
        self.pending_batch().despawns
    }

    /// Pending lifecycle diff between the last announced state and the live objects.
    fn pending_batch(&self) -> LifecycleBatch {
        let mut spawns = BTreeSet::new();
        let mut despawns = BTreeSet::new();
        for (&object_id, &kind) in &self.kinds {
            match self.announced.get(&object_id) {
                Some(&announced_kind) if announced_kind == kind => {}
                Some(_) => {
                    // Same id, different kind: replace the announced object.
                    despawns.insert(object_id);
                    spawns.insert(object_id);
                }
                None => {
                    spawns.insert(object_id);
                }
            }
        }
        for &object_id in self.announced.keys() {
            if !self.kinds.contains_key(&object_id) {
                despawns.insert(object_id);
            }
        }
        LifecycleBatch {
            spawns: spawns.into_iter().collect(),
            despawns: despawns.into_iter().collect(),
        }
    }

    /// Drains the pending lifecycle changes (ascending ids) and marks the current live state as
    /// announced.
    pub fn take_lifecycle(&mut self) -> LifecycleBatch {
        let batch = self.pending_batch();
        self.announced = self.kinds.clone();
        batch
    }

    /// Marks the current live state as announced without producing a delta (used after a full
    /// snapshot announced the current state to every client).
    pub fn clear_pending_lifecycle(&mut self) {
        self.announced = self.kinds.clone();
    }

    /// Drops every object, kind and pending lifecycle entry, resetting the dynamic counter.
    pub fn clear(&mut self) {
        self.table.clear();
        self.kinds.clear();
        self.created_at.clear();
        self.announced.clear();
        self.tick = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eid(raw: u64) -> EntityId {
        EntityId::new(raw)
    }

    #[test]
    fn dynamic_ids_are_deterministic_and_tick_independent() {
        let mut a = ReplicationRegistry::new();
        let mut b = ReplicationRegistry::new();
        a.set_tick(100);
        b.set_tick(250);
        // Same ascending entity key order -> identical ids at different ticks.
        let mut ids_a = Vec::new();
        let mut ids_b = Vec::new();
        for key in 7..40u64 {
            ids_a.push(a.register_dynamic(eid(key), 1).unwrap());
            ids_b.push(b.register_dynamic(eid(key), 1).unwrap());
        }
        assert_eq!(ids_a, ids_b);
        assert_eq!(ids_a[0], ObjectId::FIRST_DYNAMIC);
        assert_eq!(ids_a[1], ObjectId::new(0x1_0001));
        for (i, id) in ids_a.iter().enumerate() {
            assert_eq!(a.entity(*id), Some(eid(7 + i as u64)));
            assert_eq!(a.object_id(eid(7 + i as u64)), Some(*id));
            assert_eq!(a.kind(*id), Some(1));
        }
        // Ticks are recorded but do not influence ids or ordering.
        assert_eq!(a.entry(ids_a[0]).unwrap().spawned_tick, 100);
        assert_eq!(b.entry(ids_b[0]).unwrap().spawned_tick, 250);

        // Iteration is ascending by object id regardless of the original order.
        let mut c = ReplicationRegistry::new();
        let id_low = c.register_dynamic(eid(3), 1).unwrap();
        let id_high = c.register_dynamic(eid(50), 2).unwrap();
        assert!(id_low < id_high);
        assert_eq!(c.object_ids().collect::<Vec<_>>(), vec![id_low, id_high]);
        assert_eq!(
            c.iter().map(|entry| entry.object_id).collect::<Vec<_>>(),
            vec![id_low, id_high]
        );
        assert_eq!(c.iter().map(|e| e.kind).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn ids_are_never_reused_after_unregister() {
        let mut registry = ReplicationRegistry::new();
        let first = registry.register_dynamic(eid(1), 1).unwrap();
        let second = registry.register_dynamic(eid(2), 1).unwrap();
        assert_eq!(registry.unregister(eid(1)), Some(first));
        assert_eq!(registry.unregister(eid(1)), None);
        assert_eq!(registry.entity(first), None);
        assert_eq!(registry.object_id(eid(1)), None);
        assert_eq!(registry.object_id(eid(2)), Some(second));
        let third = registry.register_dynamic(eid(3), 1).unwrap();
        assert_eq!(third, ObjectId::new(second.raw() + 1));
        assert_ne!(third, first);
        assert_eq!(registry.len(), 2);
        // Re-registering the same entity fails while it is bound.
        assert!(matches!(
            registry.register_dynamic(eid(2), 1),
            Err(ReplicationError::Table(
                ObjectTableError::EntityAlreadyBound { .. }
            ))
        ));
    }

    #[test]
    fn legacy_ids_and_collisions_are_tracked() {
        let mut registry = ReplicationRegistry::new();
        let kept = registry.register_legacy(eid(1), 1, 42).unwrap();
        assert_eq!(kept.object_id, ObjectId::new(42));
        assert!(!kept.remapped);
        let remapped = registry.register_legacy(eid(2), 1, 42).unwrap();
        assert!(remapped.remapped);
        assert_eq!(remapped.object_id, ObjectId::FIRST_DYNAMIC);
        assert_eq!(registry.kind(kept.object_id), Some(1));
        assert_eq!(registry.kind(remapped.object_id), Some(1));
        assert_eq!(registry.entity(remapped.object_id), Some(eid(2)));
        // `0xFFFF` is not a legacy id: dynamic allocation, no remap.
        let dynamic = registry.register_legacy(eid(3), 2, 0xFFFF).unwrap();
        assert_eq!(dynamic.object_id, ObjectId::new(0x1_0001));
        assert_eq!(dynamic.legacy, None);
        assert_eq!(registry.len(), 3);
    }

    #[test]
    fn lifecycle_batch_is_sorted_and_cancels_unannounced_spawns() {
        let mut registry = ReplicationRegistry::new();
        let a = registry.register_dynamic(eid(30), 1).unwrap();
        let b = registry.register_dynamic(eid(10), 1).unwrap();
        let c = registry.register_dynamic(eid(20), 2).unwrap();
        assert_eq!(registry.pending_spawns(), vec![a, b, c]);
        // Removing an object before its spawn was drained cancels the spawn (no despawn).
        assert_eq!(registry.unregister(eid(20)), Some(c));
        let batch = registry.take_lifecycle();
        assert_eq!(batch.spawns, vec![a, b]);
        assert!(batch.despawns.is_empty());
        assert!(registry.take_lifecycle().is_empty());

        // After the spawn was announced, removal queues a despawn.
        assert_eq!(registry.unregister(eid(30)), Some(a));
        let batch = registry.take_lifecycle();
        assert!(batch.spawns.is_empty());
        assert_eq!(batch.despawns, vec![a]);
        assert_eq!(registry.pending_despawns(), Vec::<ObjectId>::new());
        assert_eq!(registry.len(), 1);
        assert_eq!(registry.object_ids().collect::<Vec<_>>(), vec![b]);
    }

    #[test]
    fn clear_and_snapshot_counter() {
        let mut registry = ReplicationRegistry::new();
        registry.set_tick(9);
        registry.register_dynamic(eid(1), 1).unwrap();
        registry.register_dynamic(eid(2), 1).unwrap();
        let batch = registry.take_lifecycle();
        assert_eq!(batch.spawns.len(), 2);
        registry.clear_pending_lifecycle();
        assert!(registry.pending_spawns().is_empty());

        let mut restored = ReplicationRegistry::with_next_dynamic(0x1_0042);
        assert_eq!(restored.next_dynamic(), 0x1_0042);
        let id = restored.register_dynamic(eid(1), 1).unwrap();
        assert_eq!(id, ObjectId::new(0x1_0042));

        registry.clear();
        assert!(registry.is_empty());
        assert_eq!(registry.tick(), 0);
        assert_eq!(registry.object_ids().count(), 0);
        assert!(registry.take_lifecycle().is_empty());
        assert_eq!(registry.entry(batch.spawns[0]), None);
    }

    /// Plan 79/I3: register A(legacy 42) → announce → unregister A → register
    /// B(legacy 42) → unregister B must still tell the subscriber about the
    /// removal of the announced object 42.
    #[test]
    fn reissued_legacy_id_after_announcement_still_reports_the_despawn() {
        let mut registry = ReplicationRegistry::new();
        let a = registry.register_legacy(eid(1), 2, 42).unwrap();
        assert_eq!(a.object_id, ObjectId::new(42));
        let first = registry.take_lifecycle();
        assert_eq!(first.spawns, vec![ObjectId::new(42)]);
        assert!(first.despawns.is_empty());

        assert_eq!(registry.unregister(eid(1)), Some(ObjectId::new(42)));
        let b = registry.register_legacy(eid(2), 3, 42).unwrap();
        assert_eq!(b.object_id, ObjectId::new(42));
        assert_eq!(registry.unregister(eid(2)), Some(ObjectId::new(42)));
        let delta = registry.take_lifecycle();
        assert!(
            delta.spawns.is_empty(),
            "the subscriber already knows id 42 from the first batch: {delta:?}"
        );
        assert_eq!(
            delta.despawns,
            vec![ObjectId::new(42)],
            "the removal of the announced 42 must be reported"
        );
        assert_eq!(registry.len(), 0);
        assert!(registry.take_lifecycle().is_empty(), "delta is drained only once");

        // Without the re-registration the same despawn is reported.
        let mut registry = ReplicationRegistry::new();
        registry.register_legacy(eid(1), 2, 42).unwrap();
        registry.take_lifecycle();
        registry.unregister(eid(1));
        let delta = registry.take_lifecycle();
        assert!(delta.spawns.is_empty());
        assert_eq!(delta.despawns, vec![ObjectId::new(42)]);

        // An object that was never announced produces no delta at all.
        let mut registry = ReplicationRegistry::new();
        registry.register_legacy(eid(1), 2, 42).unwrap();
        registry.unregister(eid(1));
        assert!(
            registry.take_lifecycle().is_empty(),
            "never-announced object: no spawn and no despawn"
        );
    }

    /// Plan 79/I3: the four combinations of announced/not announced at the
    /// start and exists/absent at the end of a delta window.
    #[test]
    fn lifecycle_matrix_announced_by_existing() {
        let mut registry = ReplicationRegistry::new();
        // 1) Not announced, absent at the end -> nothing.
        let ephemeral = registry.register_dynamic(eid(1), 1).unwrap();
        assert_eq!(registry.unregister(eid(1)), Some(ephemeral));
        // 2) Not announced, live at the end -> spawn.
        let born = registry.register_dynamic(eid(2), 1).unwrap();
        // 3) Announced, absent at the end -> despawn.
        let announced_dying = registry.register_dynamic(eid(3), 1).unwrap();
        // 4) Announced, live at the end -> nothing.
        let steady = registry.register_dynamic(eid(4), 1).unwrap();
        registry.take_lifecycle();
        registry.register_dynamic(eid(5), 1).unwrap(); // born, not announced yet
        let born2 = registry.object_id(eid(5)).unwrap();
        registry.unregister(eid(3)); // announced_dying
        let delta = registry.take_lifecycle();
        assert_eq!(delta.spawns, vec![born2], "only the unannounced live object");
        assert_eq!(delta.despawns, vec![announced_dying]);
        assert!(!delta.spawns.contains(&born), "already announced at the start");
        assert!(!delta.spawns.contains(&steady), "still live from the last batch");
        assert_eq!(registry.entity(steady), Some(eid(4)));
        // Nothing left: the matrix window is fully consumed.
        assert!(registry.take_lifecycle().is_empty());
    }

    /// Plan 79/I3: a kind change of the same live id is reported as a
    /// despawn followed by a spawn of the new kind.
    #[test]
    fn kind_change_is_reported_as_despawn_then_spawn() {
        let mut registry = ReplicationRegistry::new();
        registry.register_legacy(eid(1), 1, 42).unwrap();
        let first = registry.take_lifecycle();
        assert_eq!(first.spawns, vec![ObjectId::new(42)]);
        assert_eq!(registry.kind(ObjectId::new(42)), Some(1));

        registry.unregister(eid(1));
        registry.register_legacy(eid(2), 2, 42).unwrap();
        assert_eq!(registry.kind(ObjectId::new(42)), Some(2));
        let delta = registry.take_lifecycle();
        assert_eq!(delta.despawns, vec![ObjectId::new(42)], "old object removed first");
        assert_eq!(delta.spawns, vec![ObjectId::new(42)], "new kind announced");
        // Applying in that order leaves the subscriber with the new kind only.
        let mut client = BTreeMap::new();
        for id in &delta.despawns {
            client.remove(id);
        }
        for id in &delta.spawns {
            client.insert(*id, registry.kind(*id).unwrap());
        }
        assert_eq!(client.len(), 1);
        assert_eq!(client.get(&ObjectId::new(42)), Some(&2));
        // No further change: the new state is announced.
        assert!(registry.take_lifecycle().is_empty());
    }

    /// Plan 79/I3: several recipients read the same non-destructive pending
    /// state, apply the same delta, and a repeated full snapshot keeps them in
    /// sync (a lost delta never hides a later change).
    #[test]
    fn multiple_recipients_and_repeated_full_snapshots() {
        let mut registry = ReplicationRegistry::new();
        registry.register_legacy(eid(1), 1, 10).unwrap();
        registry.register_dynamic(eid(2), 4).unwrap();
        let dyn_id = registry.object_id(eid(2)).unwrap();

        // Two readers observe the same pending state before anyone drains it.
        let read_a: Vec<ObjectId> = registry.pending_spawns();
        let read_b: Vec<ObjectId> = registry.pending_spawns();
        assert_eq!(read_a, read_b, "pending read is non-destructive");
        let delta = registry.take_lifecycle();
        assert_eq!(delta.spawns, read_a);
        let mut peer_a: BTreeMap<ObjectId, u16> = delta
            .spawns
            .iter()
            .map(|&id| (id, registry.kind(id).unwrap()))
            .collect();
        let mut peer_b = peer_a.clone();
        assert_eq!(peer_a.len(), 2);
        assert_eq!(peer_a.get(&ObjectId::new(10)), Some(&1));
        assert_eq!(peer_a.get(&dyn_id), Some(&4));

        // A full snapshot synchronises both peers without a delta.
        registry.clear_pending_lifecycle();
        assert!(registry.pending_spawns().is_empty());
        assert!(registry.pending_despawns().is_empty());
        // Repeating the full snapshot is idempotent.
        registry.clear_pending_lifecycle();
        assert!(registry.take_lifecycle().is_empty());

        // Peer A receives the next delta, peer B misses it (lost delta); the
        // next full snapshot resyncs B without spurious spawns/despawns.
        registry.unregister(eid(2));
        let delta = registry.take_lifecycle();
        assert_eq!(delta.despawns, vec![dyn_id]);
        assert!(delta.spawns.is_empty());
        peer_a.remove(&dyn_id);
        assert_eq!(peer_b.len(), 2, "peer B missed the despawn and still holds it");
        assert!(peer_b.contains_key(&dyn_id));
        // B missed the despawn still holds dyn_id; the full snapshot replaces it.
        registry.clear_pending_lifecycle();
        peer_b = registry
            .object_ids()
            .map(|id| (id, registry.kind(id).unwrap()))
            .collect();
        assert_eq!(peer_a, peer_b, "full snapshot resynchronises the peers");
        assert_eq!(peer_a.len(), 1);
        assert_eq!(peer_a.get(&ObjectId::new(10)), Some(&1));

        // Both peers receive the same trailing change and agree again.
        registry.unregister(eid(1));
        let delta = registry.take_lifecycle();
        assert_eq!(delta.despawns, vec![ObjectId::new(10)]);
        assert!(registry.take_lifecycle().is_empty(), "drained delta is empty");
        assert!(registry.is_empty());
    }
}
