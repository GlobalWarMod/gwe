//! MT3.1. Fast bucket lookup for local crowds. The table index is only a
//! hint: full signed coordinates are always compared. Aliases use the same
//! sparse map as before. No bucket moves or changes owner between ticks.
use super::{BuildHasherDefault, CellHasher, HashMap};

type Bucket = Vec<u32>;
type Slot = Option<(u64, Bucket)>;
const SIDE: usize = 256;
const MIN_AGENTS: usize = 4096;

#[derive(Default)]
pub(super) struct CellMap {
    direct: Vec<Slot>,
    sparse: HashMap<u64, Bucket, BuildHasherDefault<CellHasher>>,
    #[cfg(test)]
    sparse_only: bool,
}

impl CellMap {
    pub(super) fn prepare(&mut self, n: usize) {
        // Once the sparse map owns cells, a later resize must not shadow
        // them with empty slots. Keep the chosen layout for this solver.
        #[cfg(test)]
        if self.sparse_only {
            return;
        }
        if n >= MIN_AGENTS && self.direct.is_empty() && self.sparse.is_empty() {
            self.direct.resize_with(SIDE * SIDE, || None);
        }
    }

    #[inline]
    fn index(key: u64) -> usize {
        let x = (key >> 32) as usize & (SIDE - 1);
        let z = key as usize & (SIDE - 1);
        x * SIDE + z
    }

    #[inline]
    pub(super) fn bucket(&mut self, key: u64) -> &mut Bucket {
        if let Some(slot) = self.direct.get_mut(Self::index(key)) {
            let (stored, items) = slot.get_or_insert_with(|| (key, Vec::new()));
            if *stored == key {
                return items;
            }
        }
        self.sparse.entry(key).or_default()
    }

    #[inline]
    pub(super) fn get(&self, key: &u64) -> Option<&Bucket> {
        if let Some(Some((stored, items))) = self.direct.get(Self::index(*key)) {
            if stored == key {
                return Some(items);
            }
        }
        self.sparse.get(key)
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &Bucket> {
        self.direct
            .iter()
            .flatten()
            .map(|(_, v)| v)
            .chain(self.sparse.values())
    }
}

#[cfg(test)]
impl super::AgentContacts {
    pub(crate) fn test_sparse_only(&mut self) {
        assert!(self.cells.direct.is_empty());
        self.cells.sparse_only = true;
    }

    pub(crate) fn test_direct_bytes(&self) -> usize {
        self.cells.direct.capacity() * std::mem::size_of::<Slot>()
    }
}

#[cfg(test)]
mod tests {
    use super::super::cell_key;
    use super::*;

    #[test]
    fn signed_coordinates_and_aliases_retain_distinct_buckets() {
        let mut map = CellMap::default();
        map.prepare(MIN_AGENTS);
        assert!(map.direct.capacity() * std::mem::size_of::<Slot>() <= 2 * 1024 * 1024);
        let keys = [
            cell_key(-1, -1),
            cell_key(255, -1),
            cell_key(-1, 255),
            cell_key(255, 255),
        ];
        for (i, &key) in keys.iter().enumerate() {
            assert_eq!(CellMap::index(key), CellMap::index(keys[0]));
            assert!(map.get(&key).is_none());
            map.bucket(key).push(i as u32);
        }
        assert_eq!(map.sparse.len(), 3);
        for (i, &key) in keys.iter().enumerate() {
            assert_eq!(map.get(&key).unwrap(), &[i as u32]);
            map.bucket(key).clear();
        }
        assert!(map.values().all(Vec::is_empty));
        for &key in keys.iter().rev() {
            map.bucket(key).push(5);
        }
        assert_eq!(map.values().count(), 4);
        assert!(map.values().all(|v| v == &[5]));
    }

    #[test]
    fn population_growth_never_shadows_stored_cells() {
        let mut map = CellMap::default();
        map.prepare(MIN_AGENTS - 1);
        let key = cell_key(-42, 133);
        map.bucket(key).push(2);
        map.prepare(MIN_AGENTS);
        assert!(map.direct.is_empty());
        map.bucket(key).push(3);
        assert_eq!(map.get(&key).unwrap(), &[2, 3]);
    }
}
