//! Read-only world snapshot shared with Lua (`gwe.entity` / `gwe.entity_pos`).
//!
//! Lua never touches live simulation data: it reads copies from a
//! [`WorldView`] that the host updates from its own thread (normally once per
//! tick, plus automatically from `entity_moved` / `goal_reached` events when
//! [`crate::LuaApiConfig::sync_world_view_from_events`] is enabled).

use std::collections::HashMap;
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use gwe_script_lua::Vector;

/// Snapshot of one entity as seen by Lua.
#[derive(Clone, Debug, PartialEq)]
pub struct EntityInfo {
    /// Numeric entity id (the same value carried in event `subject`).
    pub id: u64,
    /// Display/archetype name; empty when the host has not provided one.
    pub name: String,
    /// Last known world position.
    pub position: Vector,
}

/// Thread-safe world snapshot readable from Lua native helpers.
///
/// The host mutates it from its own thread (`set`, `set_position`, `set_name`,
/// `remove`, `clear`); Lua reads copies out of it through `gwe.entity(id)` and
/// `gwe.entity_pos(id)`. Reads and writes take a short `RwLock` critical
/// section, so a tick update never blocks on the VM and vice versa.
#[derive(Debug, Default)]
pub struct WorldView {
    entities: RwLock<HashMap<u64, EntityInfo>>,
    // Allocate identities only for participants, never on a position update.
    speakers: RwLock<HashMap<u64, u64>>,
}

impl WorldView {
    /// Creates an empty snapshot.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inserts or replaces an entity entry.
    pub fn set(&self, id: u64, name: impl Into<String>, position: Vector) {
        let mut map = self.write();
        map.insert(
            id,
            EntityInfo {
                id,
                name: name.into(),
                position,
            },
        );
    }

    /// Updates the position of `id`, creating an entry with an empty name if
    /// the entity was not seen before.
    pub fn set_position(&self, id: u64, position: Vector) {
        let mut map = self.write();
        match map.get_mut(&id) {
            Some(info) => info.position = position,
            None => {
                map.insert(
                    id,
                    EntityInfo {
                        id,
                        name: String::new(),
                        position,
                    },
                );
            }
        }
    }

    /// Updates the name of `id`, creating an entry at the origin if the entity
    /// was not seen before.
    pub fn set_name(&self, id: u64, name: impl Into<String>) {
        let mut map = self.write();
        match map.get_mut(&id) {
            Some(info) => info.name = name.into(),
            None => {
                map.insert(
                    id,
                    EntityInfo {
                        id,
                        name: name.into(),
                        position: Vector::ZERO,
                    },
                );
            }
        }
    }

    /// Copy of the entry for `id`.
    pub fn info(&self, id: u64) -> Option<EntityInfo> {
        self.read().get(&id).cloned()
    }

    /// Copy of the last known position of `id`.
    pub fn position(&self, id: u64) -> Option<Vector> {
        self.read().get(&id).map(|info| info.position)
    }

    /// Copy of the last known name of `id`.
    pub fn name(&self, id: u64) -> Option<String> {
        self.read().get(&id).map(|info| info.name.clone())
    }

    /// Removes an entity from the snapshot.
    pub fn remove(&self, id: u64) -> Option<EntityInfo> {
        let mut entities = self.write();
        self.speakers.write().unwrap_or_else(|e| e.into_inner()).remove(&id);
        entities.remove(&id)
    }

    /// Drops every entity from the snapshot.
    pub fn clear(&self) {
        let mut entities = self.write();
        self.speakers.write().unwrap_or_else(|e| e.into_inner()).clear();
        entities.clear();
    }

    pub(crate) fn speaker(&self, id: u64) -> Option<u64> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let entities = self.read();
        if !entities.contains_key(&id) { return None; }
        let mut speakers = self.speakers.write().unwrap_or_else(|e| e.into_inner());
        Some(*speakers.entry(id).or_insert_with(|| NEXT.fetch_add(1, Ordering::Relaxed)))
    }

    pub(crate) fn hold_speaker(&self, (id, generation): (u64, u64))
        -> Result<RwLockReadGuard<'_, HashMap<u64, u64>>, String> {
        let speakers = self.speakers.read().unwrap_or_else(|e| e.into_inner());
        if speakers.get(&id) != Some(&generation) {
            return Err("dialog participant retired".into());
        }
        Ok(speakers)
    }

    /// Number of entities in the snapshot.
    pub fn len(&self) -> usize {
        self.read().len()
    }

    /// `true` when the snapshot holds no entities.
    pub fn is_empty(&self) -> bool {
        self.read().is_empty()
    }

    fn read(&self) -> RwLockReadGuard<'_, HashMap<u64, EntityInfo>> {
        self.entities
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, HashMap<u64, EntityInfo>> {
        self.entities
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_update_and_remove() {
        let view = WorldView::new();
        assert!(view.is_empty());
        view.set(1, "stalker", Vector::new(1.0, 2.0, 3.0));
        assert_eq!(view.len(), 1);
        assert_eq!(view.position(1), Some(Vector::new(1.0, 2.0, 3.0)));
        assert_eq!(view.name(1).as_deref(), Some("stalker"));

        view.set_position(1, Vector::new(4.0, 5.0, 6.0));
        assert_eq!(view.name(1).as_deref(), Some("stalker"), "name is kept");
        assert_eq!(view.position(1), Some(Vector::new(4.0, 5.0, 6.0)));

        // Partial updates create an entry when the id is unknown.
        view.set_position(2, Vector::new(0.0, 1.0, 0.0));
        assert_eq!(view.info(2).map(|i| i.name), Some(String::new()));
        view.set_name(3, "bandit");
        assert_eq!(view.info(3).map(|i| i.position), Some(Vector::ZERO));

        assert!(view.remove(2).is_some());
        assert_eq!(view.position(2), None);
        view.clear();
        assert!(view.is_empty());
    }
}
