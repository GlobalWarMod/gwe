//! Entity identifiers and a minimal generational slot map.

use std::fmt;

/// Dense numeric entity identifier (newtype over `u64`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EntityId(u64);

impl EntityId {
    /// Creates an entity id from a raw value.
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// Returns the raw value.
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl From<u64> for EntityId {
    fn from(raw: u64) -> Self {
        Self(raw)
    }
}

impl From<EntityId> for u64 {
    fn from(id: EntityId) -> Self {
        id.0
    }
}

impl fmt::Display for EntityId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// Generational index: a slot index paired with the slot generation at insertion time.
///
/// A key becomes invalid once its slot is removed and reused (the generation is bumped).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GenerationalIndex {
    /// Slot index.
    pub index: u32,
    /// Slot generation.
    pub generation: u32,
}

/// Short alias for [`GenerationalIndex`].
pub type Handle = GenerationalIndex;

impl GenerationalIndex {
    /// Creates a key from a slot index and generation.
    pub const fn new(index: u32, generation: u32) -> Self {
        Self { index, generation }
    }
}

impl fmt::Display for GenerationalIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}v{}", self.index, self.generation)
    }
}

#[derive(Clone, Debug)]
struct Slot<T> {
    generation: u32,
    value: Option<T>,
}

/// Minimal generational slot map with slot reuse.
///
/// `insert` returns a [`GenerationalIndex`]; `remove` and `get` validate both index and
/// generation, so stale handles can never observe a newer value placed in the same slot.
#[derive(Clone, Debug)]
pub struct SlotMap<T> {
    slots: Vec<Slot<T>>,
    free: Vec<u32>,
    len: usize,
}

impl<T> Default for SlotMap<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> SlotMap<T> {
    /// Creates an empty map.
    pub const fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            len: 0,
        }
    }

    /// Number of live values.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` when no values are stored.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of allocated slots (live + free).
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Inserts a value, reusing a free slot when possible, and returns its key.
    pub fn insert(&mut self, value: T) -> GenerationalIndex {
        self.len += 1;
        if let Some(index) = self.free.pop() {
            let slot = &mut self.slots[index as usize];
            debug_assert!(slot.value.is_none());
            slot.value = Some(value);
            return GenerationalIndex::new(index, slot.generation);
        }
        let index = self.slots.len() as u32;
        self.slots.push(Slot {
            generation: 0,
            value: Some(value),
        });
        GenerationalIndex::new(index, 0)
    }

    /// Returns a reference to the value behind `key`, if the key is still valid.
    pub fn get(&self, key: GenerationalIndex) -> Option<&T> {
        let slot = self.slots.get(key.index as usize)?;
        if slot.generation == key.generation {
            slot.value.as_ref()
        } else {
            None
        }
    }

    /// Returns a mutable reference to the value behind `key`, if the key is still valid.
    pub fn get_mut(&mut self, key: GenerationalIndex) -> Option<&mut T> {
        let slot = self.slots.get_mut(key.index as usize)?;
        if slot.generation == key.generation {
            slot.value.as_mut()
        } else {
            None
        }
    }

    /// Returns `true` when `key` points to a live value.
    pub fn contains(&self, key: GenerationalIndex) -> bool {
        self.get(key).is_some()
    }

    /// Removes and returns the value behind `key`.
    ///
    /// The slot generation is bumped before the slot is placed on the free list; when the
    /// generation counter would overflow, the slot is retired instead of being reused so old keys
    /// can never alias a new value.
    pub fn remove(&mut self, key: GenerationalIndex) -> Option<T> {
        let slot = self.slots.get_mut(key.index as usize)?;
        if slot.generation != key.generation {
            return None;
        }
        let value = slot.value.take()?;
        self.len -= 1;
        let next = slot.generation.wrapping_add(1);
        slot.generation = next;
        if next != 0 {
            self.free.push(key.index);
        }
        Some(value)
    }

    /// Removes all values and resets the map (existing keys become invalid).
    pub fn clear(&mut self) {
        self.slots.clear();
        self.free.clear();
        self.len = 0;
    }

    /// Removes all values while keeping allocated slots (existing keys become invalid as
    /// generations are bumped).
    pub fn invalidate_all(&mut self) {
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.value.take().is_some() {
                let next = slot.generation.wrapping_add(1);
                slot.generation = next;
                if next != 0 {
                    self.free.push(index as u32);
                }
            }
        }
        self.len = 0;
    }

    /// Iterates over live `(key, value)` pairs in slot order.
    pub fn iter(&self) -> impl Iterator<Item = (GenerationalIndex, &T)> + '_ {
        self.slots.iter().enumerate().filter_map(|(index, slot)| {
            slot.value
                .as_ref()
                .map(|value| (GenerationalIndex::new(index as u32, slot.generation), value))
        })
    }

    /// Iterates over live `(key, &mut value)` pairs in slot order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (GenerationalIndex, &mut T)> + '_ {
        self.slots.iter_mut().enumerate().filter_map(|(index, slot)| {
            let generation = slot.generation;
            slot.value
                .as_mut()
                .map(move |value| (GenerationalIndex::new(index as u32, generation), value))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entity_id_newtype() {
        let id = EntityId::new(42);
        assert_eq!(id.raw(), 42);
        assert_eq!(u64::from(id), 42);
        assert_eq!(id, EntityId::from(42));
        assert_eq!(id.to_string(), "#42");
    }

    #[test]
    fn insert_get_remove() {
        let mut map = SlotMap::new();
        let a = map.insert("alpha");
        let b = map.insert("beta");
        assert_eq!(map.len(), 2);
        assert_eq!(map.get(a), Some(&"alpha"));
        assert_eq!(map.get(b), Some(&"beta"));
        assert_eq!(map.remove(a), Some("alpha"));
        assert_eq!(map.remove(a), None);
        assert_eq!(map.get(a), None);
        assert_eq!(map.len(), 1);
        *map.get_mut(b).unwrap() = "beta2";
        assert_eq!(map.get(b), Some(&"beta2"));
        assert!(map.contains(b));
        assert!(!map.contains(a));
    }

    #[test]
    fn slot_reuse_bumps_generation_and_invalidates_old_key() {
        let mut map = SlotMap::new();
        let first = map.insert(1u32);
        assert_eq!(first, GenerationalIndex::new(0, 0));
        assert_eq!(map.remove(first), Some(1));

        let second = map.insert(2u32);
        assert_eq!(second, GenerationalIndex::new(0, 1));
        assert_eq!(second.index, first.index);
        assert_ne!(second.generation, first.generation);
        // The old key must not see the new value.
        assert_eq!(map.get(first), None);
        assert_eq!(map.remove(first), None);
        assert_eq!(map.get(second), Some(&2));
        assert_eq!(map.len(), 1);
        assert_eq!(map.slot_count(), 1);
    }

    #[test]
    fn repeated_reuse_cycles_generations() {
        let mut map = SlotMap::new();
        let mut key = map.insert(0u32);
        for i in 1..1000u32 {
            assert_eq!(map.remove(key), Some(i - 1));
            let next = map.insert(i);
            assert_eq!(next.index, 0);
            assert_eq!(next.generation, i);
            assert_eq!(map.get(key), None);
            key = next;
        }
        assert_eq!(map.get(key), Some(&999));
        assert_eq!(map.slot_count(), 1);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn churn_keeps_unique_live_keys() {
        let mut map = SlotMap::new();
        let mut live = Vec::new();
        for i in 0..10_000u32 {
            let key = map.insert(i);
            live.push((key, i));
            if i % 3 == 0 {
                let (evicted, value) = live.remove(0);
                assert_eq!(map.remove(evicted), Some(value));
            }
        }
        assert_eq!(map.len(), live.len());
        assert_eq!(map.iter().count(), live.len());
        // All live keys point to their own values.
        for (key, value) in &live {
            assert_eq!(map.get(*key), Some(value));
        }
        // Slots are recycled: far fewer slots than inserts.
        assert!(map.slot_count() < 10_000);
    }

    #[test]
    fn iter_visits_live_values_in_slot_order() {
        let mut map = SlotMap::new();
        let a = map.insert(10);
        let b = map.insert(20);
        let c = map.insert(30);
        map.remove(b);
        let d = map.insert(40);
        assert_eq!(d.index, b.index);
        let items: Vec<(u32, i32)> = map.iter().map(|(k, v)| (k.index, *v)).collect();
        assert_eq!(items, vec![(0, 10), (1, 40), (2, 30)]);
        assert_eq!(map.get(a), Some(&10));
        assert_eq!(map.get(c), Some(&30));
        for (_, value) in map.iter_mut() {
            *value += 1;
        }
        assert_eq!(map.get(a), Some(&11));
        assert_eq!(map.get(d), Some(&41));
    }

    #[test]
    fn clear_and_invalidate_all() {
        let mut map = SlotMap::new();
        let key = map.insert("x");
        map.invalidate_all();
        assert!(map.is_empty());
        assert_eq!(map.get(key), None);
        let fresh = map.insert("y");
        assert_eq!(fresh.index, key.index);
        assert_ne!(fresh.generation, key.generation);
        assert_eq!(map.get(fresh), Some(&"y"));

        map.clear();
        assert!(map.is_empty());
        assert_eq!(map.slot_count(), 0);
        assert_eq!(map.get(fresh), None);
    }

    #[test]
    fn stale_key_from_other_slot_is_rejected() {
        let mut map = SlotMap::new();
        let a = map.insert("a");
        let key = GenerationalIndex::new(a.index + 5, a.generation);
        assert_eq!(map.get(key), None);
        assert_eq!(map.remove(key), None);
    }
}
