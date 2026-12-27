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

// The normal crowd path has a compact rank order and very few agents cross
// a cell boundary per tick. Cache only membership, never contact decisions.
const MAX_CACHED: usize = 65_536;
pub(super) const MAX_RECT: u64 = 16;
const MAX_BUCKET: usize = 256;
const _: () = assert!(MAX_CACHED as u64 * MAX_RECT <= super::MAX_GRID_ENTRIES);
const _: () = assert!(MAX_RECT <= super::MAX_CELLS_PER_AGENT);

impl super::AgentContacts {
    // All keys touched on a failed attempt are in used_cells. The ordinary
    // rebuild clears them before any worker can read a partially updated grid.
    pub(super) fn patch_grid(
        &mut self,
        agents: &[super::ContactAgent],
        positions: &[super::Vec3],
    ) -> bool {
        let n = agents.len();
        if self.rectangles.len() != n {
            return false;
        }
        let mut changed = 0;
        for (i, ((a, pos), rect)) in agents
            .iter()
            .zip(positions)
            .zip(&mut self.rectangles)
            .enumerate()
        {
            let (x0, x1) = super::cell_range(
                a.old.x.min(pos.x) - super::GRID_REACH,
                a.old.x.max(pos.x) + super::GRID_REACH,
            );
            let (z0, z1) = super::cell_range(
                a.old.z.min(pos.z) - super::GRID_REACH,
                a.old.z.max(pos.z) + super::GRID_REACH,
            );
            let next = [x0, x1, z0, z1];
            if *rect == next {
                continue;
            }
            changed += 1;
            if changed > n / 8
                || super::cell_rect_count(x0, x1, z0, z1).is_none_or(|v| v > MAX_RECT)
            {
                return false;
            }
            let slot = i as u32;
            let [a0, a1, b0, b1] = *rect;
            for x in a0..=a1 {
                for z in b0..=b1 {
                    if (x0..=x1).contains(&x) && (z0..=z1).contains(&z) {
                        continue;
                    }
                    let bucket = self.cells.bucket(super::cell_key(x, z));
                    if bucket.len() > MAX_BUCKET {
                        return false;
                    }
                    let Ok(at) = bucket.binary_search(&slot) else {
                        return false;
                    };
                    bucket.remove(at);
                }
            }
            for x in x0..=x1 {
                for z in z0..=z1 {
                    if (a0..=a1).contains(&x) && (b0..=b1).contains(&z) {
                        continue;
                    }
                    let key = super::cell_key(x, z);
                    let bucket = self.cells.bucket(key);
                    if bucket.len() >= MAX_BUCKET {
                        return false;
                    }
                    if bucket.is_empty() {
                        // Reactivated cells can occur more than once. Periodic
                        // rebuild bounds the clear list even on long walks.
                        if self.used_cells.len() >= n * MAX_RECT as usize {
                            return false;
                        }
                        self.used_cells.push(key);
                    }
                    let Err(at) = bucket.binary_search(&slot) else {
                        return false;
                    };
                    bucket.insert(at, slot);
                }
            }
            *rect = next;
        }
        true
    }

    pub(super) fn can_cache_grid(&self) -> bool {
        let n = self.order.len();
        (8192..=MAX_CACHED).contains(&n)
            && self
                .order
                .iter()
                .enumerate()
                .all(|(i, &id)| i == id as usize)
            && self.valid.iter().all(|&ok| ok)
    }

    #[cfg(test)]
    pub(crate) fn test_rebuild_grid(&mut self) {
        self.rectangles.clear();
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
    fn updated_cells_match_rebuild_across_changes_and_aborted_updates() {
        use super::super::{AgentContacts, CharacterId, ContactAgent, Vec3};

        let mut agents: Vec<_> = (0..8193)
            .map(|i| {
                let old = Vec3::new((i % 96) as f32 * 1.4, 1., (i / 96) as f32 * 1.4);
                ContactAgent {
                    agent: i,
                    id: i as u32,
                    generation: 0,
                    character: CharacterId(i as u32),
                    old,
                    proposed: old + Vec3::X * 0.1,
                }
            })
            .collect();
        let mut patched = AgentContacts::new();
        let mut rebuild = AgentContacts::new();
        for tick in 0..12 {
            let mut end: Vec<_> = agents.iter().map(|a| a.proposed).collect();
            // The late long move forces fallback after slot 0 changed.
            match tick {
                1 => end[0].x -= 0.8,
                2 => {
                    end[0].x += 1.2;
                    end[8100].z += 10000.;
                }
                4 => end[14].y = f32::NAN,
                6 | 7 => agents.swap(0, 57),
                8 => end.truncate(8192),
                9 => end.iter_mut().zip(&agents).for_each(|(p, a)| *p = a.old),
                11 => end.iter_mut().for_each(|p| p.x += 1.),
                _ => {}
            }
            rebuild.test_rebuild_grid();
            let a = rebuild.collect_pairs(&agents, &end);
            let b = patched.collect_pairs(&agents, &end);
            assert_eq!(a, b, "tick {tick}");
            rebuild.test_grid_equivalence(&patched);
            if tick < 2 {
                assert_eq!(patched.rectangles.len(), agents.len());
            }
            for key in rebuild.used_cells.iter().chain(&patched.used_cells) {
                let occupants = |map: &CellMap| map.get(key).map_or(0, Vec::len);
                assert_eq!(occupants(&patched.cells), occupants(&rebuild.cells));
                if occupants(&patched.cells) != 0 {
                    assert_eq!(patched.cells.get(key), rebuild.cells.get(key));
                }
            }
        }
    }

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
