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
// a cell boundary per tick. This grid tracks membership only. Candidate
// workers separately validate exact stationary poses before reusing geometry.
pub(super) const MAX_CACHED: usize = 102_400;
pub(super) const ARRIVAL_SLOTS: usize = 128;
pub(super) const MAX_RECT: u64 = 16;
const MAX_BUCKET: usize = 256;

#[inline]
fn swept_cells(old: super::Vec3, pos: super::Vec3) -> [i32; 4] {
    let (x0, x1) = super::cell_range(
        old.x.min(pos.x) - super::GRID_REACH,
        old.x.max(pos.x) + super::GRID_REACH,
    );
    let (z0, z1) = super::cell_range(
        old.z.min(pos.z) - super::GRID_REACH,
        old.z.max(pos.z) + super::GRID_REACH,
    );
    [x0, x1, z0, z1]
}

const _: () = assert!(MAX_CACHED as u64 * MAX_RECT <= super::MAX_GRID_ENTRIES);
const _: () = assert!(MAX_RECT <= super::MAX_CELLS_PER_AGENT);

impl super::AgentContacts {
    // A complete previous cache implies valid slots, identity rank equal
    // to slot, and no long sweeps. Verify the new input while computing its
    // motion and rectangles. Only the owner may mutate the cell buckets.
    pub(super) fn prepare_large_motion(
        &mut self,
        agents: &[super::ContactAgent],
        positions: &[super::Vec3],
    ) -> Option<u64> {
        use rayon::prelude::*;
        let n = agents.len();
        let old = self.rectangles.len();
        if (32_768..=MAX_CACHED).contains(&n) && n < old && old - n <= ARRIVAL_SLOTS
            && self.previous_agents.len() == old && self.workers.motion_poses(old).is_some()
            && self.workers.allows_parallel_motion() && rayon::current_num_threads() >= 4
        {
            self.compact_departures(agents);
        }
        // A newly arrived party adds a small tail to the compact list after
        // travel priming. Empty rectangles own no cells. The ordinary patch
        // inserts them and invalidates earlier neighbours. Shifted inputs
        // still pass the full identity, pose and rectangle checks below.
        let old = self.rectangles.len();
        if (32_768..=MAX_CACHED).contains(&n)
            && old >= 8192 && n > old && n - old <= ARRIVAL_SLOTS
            && self.workers.motion_poses(old).is_some()
            && self.workers.prepare_rows(n)
        {
            self.rectangles.resize(n, [1, 0, 1, 0]);
            self.order.extend(old as u32..n as u32);
            self.rank.extend(old as u32..n as u32);
            self.valid.resize(n, true);
            self.in_long.resize(n, false);
            self.moved.resize(n, false);
            self.disp.resize(n, super::Vec3::ZERO);
            self.allowance.resize(n, 0.);
            self.budget.resize(n, 0.);
            self.in_pair.resize(n, false);
        }
        let additional = n.saturating_sub(self.next_rectangles.len());
        if !(32_768..=MAX_CACHED).contains(&n)
            || !self.workers.allows_parallel_motion()
            || self.rectangles.len() != n
            || rayon::current_num_threads() < 4
            || self.next_rectangles.try_reserve_exact(additional).is_err()
        {
            self.next_rectangles.clear();
            return None;
        }
        let Some((fixed, unchanged)) = self.workers.motion_poses(n) else {
            self.next_rectangles.clear();
            return None;
        };
        let _zone = gwe_profiler::zone!("contacts/prepare_motion");
        self.previous_agents.resize(n, 0);
        self.next_rectangles.resize(n, [0; 4]);
        let key = |a: &super::ContactAgent| (a.id, a.generation, a.agent);
        // Each range owns whole 64-bit masks. Keep a single result per
        // range so a late worker cannot block a chain of parent reductions.
        const CHUNK: usize = 512;
        let mut counts = [0u64; MAX_CACHED.div_ceil(CHUNK)];
        self.changed_rectangles.resize(n.div_ceil(64), 0);
        let previous = &self.rectangles;
        let lanes = self
            .next_rectangles
            .par_chunks_mut(CHUNK)
            .zip(self.changed_rectangles.par_chunks_mut(CHUNK / 64))
            .zip(self.previous_agents.par_chunks_mut(CHUNK))
            .zip(self.disp.par_chunks_mut(CHUNK))
            .zip(self.moved.par_chunks_mut(CHUNK))
            .zip(fixed.par_chunks_mut(CHUNK).zip(unchanged.par_chunks_mut(CHUNK)))
            .enumerate()
            .zip(counts.par_iter_mut());
        let complete = super::dispatch::all_ranges(
            lanes,
            rayon::current_num_threads() >= 8,
            |((chunk, (((((rects, changes), ids), disp), moved), (poses, flags))), result)| {
                changes.fill(0);
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/prepare_motion");
                let mut count = 0u64;
                for (offset, rect) in rects.iter_mut().enumerate() {
                    let i = chunk * CHUNK + offset;
                    let a = &agents[i];
                    ids[offset] = a.agent;
                    let pos = positions[i];
                    if !super::coord_ok(a.old)
                        || !super::coord_ok(pos)
                        || (i != 0 && key(&agents[i - 1]) >= key(a))
                    {
                        return false;
                    }
                    // Feed the pair cache while the motion inputs are hot.
                    // Sub-epsilon motion still invalidates a cached result.
                    super::candidates::update_pose(
                        &mut poses[offset], &mut flags[offset], a.old, pos,
                    );
                    let d = pos - a.old;
                    let moving = d.x * d.x + d.y * d.y + d.z * d.z > super::MOVED_EPS * super::MOVED_EPS;
                    disp[offset] = d;
                    moved[offset] = moving;
                    count += u64::from(moving);
                    *rect = swept_cells(a.old, pos);
                    if previous[i] != *rect {
                        changes[offset / 64] |= 1 << (offset % 64);
                    }
                }
                *result = count;
                true
            },
        );
        if !complete {
            // A cancelled pass may have overwritten only some previous
            // poses. Rebuild the affected cache before reusing any pairs.
            self.workers.clear_rows();
            self.next_rectangles.clear();
            return None;
        }
        self.in_pair.fill(false);
        self.allowance.fill(0.);
        self.budget.fill(0.);
        Some(counts[..n.div_ceil(CHUNK)].iter().sum())
    }

    // A compacted roster is a monotone subsequence. Apply the same deletion
    // to the cell lists and cached neighbour indices, preserving encounter
    // order. Motion, rank and rectangle validation still run afterwards.
    fn compact_departures(&mut self, agents: &[super::ContactAgent]) {
        let n = agents.len();
        let mut map = Vec::with_capacity(self.previous_agents.len());
        let mut next = 0;
        for &id in &self.previous_agents {
            if agents.get(next).is_some_and(|a| a.agent == id) {
                map.push(next as u32);
                next += 1;
            } else {
                map.push(u32::MAX);
            }
        }
        if next != n { return; }
        let _zone = gwe_profiler::zone!("contacts/compact_departures");
        use rayon::prelude::*;
        let remap = |bucket: &mut Bucket| {
            bucket.retain_mut(|i| {
                *i = map[*i as usize];
                *i != u32::MAX
            });
        };
        rayon::join(
            || self.workers.compact_departures(&map, n),
            || rayon::join(
                || self.cells.direct.par_iter_mut().with_min_len(512)
                    .for_each(|entry| {
                        if let Some((_, bucket)) = entry { remap(bucket); }
                    }),
                || {
                    self.cells.sparse.values_mut().for_each(remap);
                    for (i, &to) in map.iter().enumerate() {
                        if to != u32::MAX {
                            self.rectangles[to as usize] = self.rectangles[i];
                        }
                    }
                },
            ),
        );
        self.rectangles.truncate(n);
        self.order.truncate(n);
        self.rank.truncate(n);
        self.valid.truncate(n);
        self.in_long.truncate(n);
        self.moved.truncate(n);
        self.disp.truncate(n);
        self.allowance.truncate(n);
        self.budget.truncate(n);
        self.in_pair.truncate(n);
    }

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
        // Workers already compared every rectangle. Visit changed bits
        // in ascending slot order to preserve deterministic bucket updates.
        let prepared = self.next_rectangles.len() == n && self.changed_rectangles.len() == n.div_ceil(64);
        let mut bits = 0u64;
        let mut word = 0;
        let mut serial = 0;
        loop {
            let i = if prepared {
                while bits == 0 {
                    let Some(&next) = self.changed_rectangles.get(word) else { return true };
                    word += 1;
                    bits = next;
                }
                let i = (word - 1) * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                i
            } else {
                if serial == n { break; }
                serial += 1;
                serial - 1
            };
            let rect = &mut self.rectangles[i];
            let next = self.next_rectangles.get(i).copied()
                .unwrap_or_else(|| swept_cells(agents[i].old, positions[i]));
            let [x0, x1, z0, z1] = next;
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
                    self.workers.changed_cell(slot, &bucket[..at]);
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
                    self.workers.changed_cell(slot, &bucket[..at]);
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
        check_updates(8193);
    }

    #[test]
    fn large_motion_checks_chunk_boundaries_and_recovers_after_fallback() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        pool.install(|| check_updates(32_769));
    }

    fn check_updates(n: usize) {
        use super::super::{AgentContacts, CharacterId, ContactAgent, Vec3};

        let mut agents: Vec<_> = (0..n)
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
        patched.test_grid_mode(true);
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
                6 | 7 => agents.swap(1023, 1024),
                8 => end.truncate(n - 1),
                9 => end.iter_mut().zip(&agents).for_each(|(p, a)| *p = a.old),
                11 => end.iter_mut().for_each(|p| p.x += 1.),
                _ => {}
            }
            if tick < 8 {
                end[1025] = agents[1025].old;
                if tick == 3 {
                    end[1025].y = f32::from_bits(agents[1025].old.y.to_bits() + 1);
                }
            }
            rebuild.test_rebuild_grid();
            let a = rebuild.collect_pairs(&agents, &end);
            let b = patched.collect_pairs(&agents, &end);
            assert_eq!(a, b, "tick {tick}");
            rebuild.test_grid_equivalence(&patched);
            assert_eq!(patched.disp, rebuild.disp);
            assert_eq!(patched.moved, rebuild.moved);
            assert_eq!(patched.valid, rebuild.valid);
            if n > 32_768 {
                match tick {
                    1 | 2 | 11 => assert_eq!(patched.next_rectangles.len(), n),
                    4 | 6 | 8 => assert!(patched.next_rectangles.is_empty()),
                    _ => {}
                }
            }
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
