//! Exact nearest hostile on the immutable sensor snapshot. Slots in a cell
//! may occur in any order. Keep the original f32 expression and slot tie break.
use super::*;

const SIDE: f32 = 4.;
const EMPTY: u32 = u32::MAX;
const MAX_CELLS: usize = 262_144;

#[derive(Default)]
pub(super) struct Search {
    pub(super) queries: Vec<(usize, Option<u32>)>,
    grid: Grid,
    grid_valid: Option<bool>,
    #[cfg(test)]
    check: bool,
}

#[derive(Default)]
struct Grid {
    origin: (i32, i32),
    width: usize,
    heads: Vec<u32>,
    next: Vec<u32>,
}

fn cell(p: Vec3) -> (i32, i32) {
    ((p.x / SIDE).floor() as i32, (p.z / SIDE).floor() as i32)
}

impl Grid {
    // Reuse only the rectangle, never its occupancy. A changing roster
    // invalidates every link, but most crowds stay inside the previous
    // bounds. Relinking in slot order preserves ties and box visit order.
    fn relink(&mut self, pos: &[Vec3], alive: &[u8]) -> bool {
        let (x0, z0) = self.origin;
        let width = self.width;
        let height = self.heads.len() / width;
        self.heads.fill(EMPTY);
        self.next.resize(pos.len(), EMPTY);
        let mut any = false;
        let mut insert = |i: usize| {
            let p = pos[i];
            if !p.is_finite() || p.x.abs().max(p.z.abs()) > 1_000_000. {
                return false;
            }
            let (x, z) = cell(p);
            let (col, row) = ((x - x0) as usize, (z - z0) as usize);
            if col >= width || row >= height {
                return false;
            }
            let head = &mut self.heads[row * width + col];
            self.next[i] = std::mem::replace(head, i as u32);
            any = true;
            true
        };
        // Skip empty slots eight at a time without branching per dead NPC.
        let (groups, tail) = alive.as_chunks::<8>();
        for (k, bytes) in groups.iter().enumerate() {
            let mut mask = u64::from_le_bytes(*bytes);
            // Cold crowds are usually fully alive. Avoid eight dependent
            // trailing-zero scans for a full block, preserving link order.
            if mask == 0x0101_0101_0101_0101 {
                for i in k * 8..k * 8 + 8 {
                    if !insert(i) {
                        return false;
                    }
                }
                continue;
            }
            while mask != 0 {
                let lane = mask.trailing_zeros() as usize / 8;
                if !insert(k * 8 + lane) {
                    return false;
                }
                mask &= !(0xff_u64 << (lane * 8));
            }
        }
        for (k, &live) in tail.iter().enumerate() {
            if live != 0 && !insert(groups.len() * 8 + k) {
                return false;
            }
        }
        any
    }

    fn build(&mut self, pos: &[Vec3], alive: &[u8]) -> bool {
        let _zone = gwe_profiler::zone!("combat/search/grid");
        if pos.len() >= CROWD_MIN && self.width != 0 && self.relink(pos, alive) {
            return true;
        }
        // A new outer cell or an invalid point needs the exact bounds
        // check. Rebuild all heads before exposing the new grid.
        let (mut x0, mut z0, mut x1, mut z1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
        for (&p, &live) in pos.iter().zip(alive) {
            if live == 0 {
                continue;
            }
            if !p.is_finite() || p.x.abs().max(p.z.abs()) > 1_000_000. {
                return false;
            }
            let (x, z) = cell(p);
            x0 = x0.min(x);
            z0 = z0.min(z);
            x1 = x1.max(x);
            z1 = z1.max(z);
        }
        if x1 < x0 {
            return false;
        }
        let w = (x1 - x0 + 1) as usize;
        let size = w.saturating_mul((z1 - z0 + 1) as usize);
        if size > MAX_CELLS {
            return false;
        }
        self.origin = (x0, z0);
        self.width = w;
        self.heads.clear();
        self.heads.resize(size, EMPTY);
        self.next.resize(pos.len(), EMPTY);
        for (i, &p) in pos.iter().enumerate() {
            if alive[i] == 0 {
                continue;
            }
            let (x, z) = cell(p);
            let head = &mut self.heads[(z - z0) as usize * w + (x - x0) as usize];
            self.next[i] = std::mem::replace(head, i as u32);
        }
        true
    }

    fn nearest(
        &self,
        indexed: bool,
        pos: &[Vec3],
        alive: &[u8],
        i: usize,
        hostile: impl Fn(usize) -> bool,
    ) -> Option<u32> {
        self.nearest_k::<1>(indexed, pos, alive, i, hostile)[0]
    }

    fn nearest_k<const K: usize>(
        &self,
        indexed: bool,
        pos: &[Vec3],
        alive: &[u8],
        i: usize,
        hostile: impl Fn(usize) -> bool,
    ) -> [Option<u32>; K] {
        let own = pos[i];
        let mut best = [(f32::INFINITY, EMPTY); K];
        let consider = |j: usize, best: &mut [(f32, u32); K]| {
            let p = pos[j];
            let dx = p.x - own.x;
            let dy = p.y - own.y;
            let dz = p.z - own.z;
            let d2 = dx * dx + dy * dy + dz * dz;
            let key = (d2, j as u32);
            if d2 <= COMBAT_SENSE_RANGE * COMBAT_SENSE_RANGE && key < best[K - 1] && hostile(j) {
                let mut slot = K - 1;
                while slot > 0 && key < best[slot - 1] {
                    best[slot] = best[slot - 1];
                    slot -= 1;
                }
                best[slot] = key;
            }
        };
        if !indexed {
            for (j, &live) in alive.iter().enumerate() {
                if live != 0 {
                    consider(j, &mut best);
                }
            }
        } else {
            let (x, z) = cell(own);
            let (x, z) = (x - self.origin.0, z - self.origin.1);
            let visit = |cx: i32, cz: i32, best: &mut [(f32, u32); K]| {
                if cx as usize >= self.width || cz < 0 {
                    return;
                }
                let Some(&head) = self.heads.get(cz as usize * self.width + cx as usize) else {
                    return;
                };
                if head == EMPTY {
                    return;
                }
                // SIDE is a power of two and indexed coordinates are bounded.
                // The closed cell gives an inclusive lower bound even on a
                // shared edge. Equal distances may still improve the slot.
                let x0 = (cx + self.origin.0) as f32 * SIDE;
                let z0 = (cz + self.origin.1) as f32 * SIDE;
                let dx = (x0 - own.x).max(own.x - (x0 + SIDE)).max(0.);
                let dz = (z0 - own.z).max(own.z - (z0 + SIDE)).max(0.);
                if dx * dx + dz * dz > best[K - 1].0 {
                    return;
                }
                let mut j = head;
                while j != EMPTY {
                    consider(j as usize, best);
                    j = self.next[j as usize];
                }
            };
            visit(x, z, &mut best);
            // A target strictly inside the distance to every edge cannot
            // be displaced by a target from the next ring, even on a tie.
            let x0 = (x + self.origin.0) as f32 * SIDE;
            let z0 = (z + self.origin.1) as f32 * SIDE;
            let margin = (own.x - x0).min(x0 + SIDE - own.x)
                .min(own.z - z0).min(z0 + SIDE - own.z);
            if margin > 0. && best[K - 1].0 < margin * margin {
                return best.map(|(_, id)| (id != EMPTY).then_some(id));
            }
            for r in 1..=(COMBAT_SENSE_RANGE / SIDE).ceil() as i32 {
                for dx in -r..=r {
                    visit(x + dx, z - r, &mut best);
                    visit(x + dx, z + r, &mut best);
                }
                for dz in (1 - r)..r {
                    visit(x - r, z + dz, &mut best);
                    visit(x + r, z + dz, &mut best);
                }
                // Outside the visited square at least one axis is >= r cells
                // away. Equality may still yield a lower slot.
                let lower = r as f32 * SIDE;
                if best[K - 1].0 < lower * lower {
                    break;
                }
            }
        }
        best.map(|(_, id)| (id != EMPTY).then_some(id))
    }
}

impl Search {
    pub(super) fn invalidate_grid(&mut self) {
        self.grid_valid = None;
    }

    pub(super) fn ensure_grid(&mut self, pos: &[Vec3], alive: &[u8]) -> bool {
        *self.grid_valid.get_or_insert_with(|| self.grid.build(pos, alive))
    }

    pub(super) fn visit_box(
        &mut self,
        pos: &[Vec3],
        alive: &[u8],
        min: Vec3,
        max: Vec3,
        mut visit: impl FnMut(usize),
    ) {
        self.visit_box_until(pos, alive, min, max, |i| {
            visit(i);
            false
        });
    }

    pub(super) fn visit_box_until(
        &mut self,
        pos: &[Vec3],
        alive: &[u8],
        min: Vec3,
        max: Vec3,
        mut stop: impl FnMut(usize) -> bool,
    ) {
        if !self.ensure_grid(pos, alive) {
            for (i, (&p, &live)) in pos.iter().zip(alive).enumerate() {
                if live != 0 && p.x >= min.x && p.x <= max.x && p.z >= min.z && p.z <= max.z
                    && stop(i)
                {
                    return;
                }
            }
            return;
        }
        let grid = &self.grid;
        let (x0, z0) = cell(min);
        let (x1, z1) = cell(max);
        let (ox, oz) = grid.origin;
        let height = (grid.heads.len() / grid.width) as i32;
        for z in z0.saturating_sub(oz).max(0)..=z1.saturating_sub(oz).min(height - 1) {
            for x in x0.saturating_sub(ox).max(0)..=x1.saturating_sub(ox).min(grid.width as i32 - 1) {
                let mut i = grid.heads[z as usize * grid.width + x as usize];
                while i != EMPTY {
                    if stop(i as usize) {
                        return;
                    }
                    i = grid.next[i as usize];
                }
            }
        }
    }

    pub(super) fn alternatives<'a>(
        &'a mut self, pos: &'a [Vec3], alive: &'a [u8],
    ) -> impl Fn(&[AgentSim], usize, u32) -> [Option<u32>; 6] + Sync + 'a {
        let indexed = self.ensure_grid(pos, alive);
        let grid = &self.grid;
        move |agents, i, excluded| {
            let hostile = |j: usize| {
                excluded != j as u32 && WorldSim::agents_hostile(agents, i, j)
            };
            // At crowd scale retain the original three-ray cap. Keep the same
            // choices as three successive nearest queries, including slot ties.
            if agents.len() >= CROWD_MIN {
                let [a, b, c] = grid.nearest_k::<3>(indexed, pos, alive, i, hostile);
                [a, b, c, None, None, None]
            } else {
                grid.nearest_k(indexed, pos, alive, i, hostile)
            }
        }
    }

    pub(super) fn solve(&mut self, agents: &[AgentSim], pos: &[Vec3], alive: &[u8]) {
        if self.queries.is_empty() {
            return;
        }
        let indexed = self.queries.len() >= 8 && self.ensure_grid(pos, alive);
        let grid = &self.grid;
        let query = |item: &mut (usize, Option<u32>)| {
            let i = item.0;
            item.1 = grid.nearest(indexed, pos, alive, i, |j| {
                WorldSim::agents_hostile(agents, i, j)
            });
        };
        if self.queries.len() >= 128 && rayon::current_num_threads() > 1 {
            dispatch::for_each_lane(self.queries.par_chunks_mut(16), |chunk| {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/combat/search");
                chunk.iter_mut().for_each(query);
            });
        } else {
            self.queries.iter_mut().for_each(query);
        }
        #[cfg(test)]
        if self.check {
            for &(i, got) in &self.queries {
                let mut best = None;
                let mut distance = f32::INFINITY;
                for (j, &live) in alive.iter().enumerate() {
                    if live != 0 && WorldSim::agents_hostile(agents, i, j) {
                        let d = pos[j] - pos[i];
                        let sq = d.x * d.x + d.y * d.y + d.z * d.z;
                        if sq <= COMBAT_SENSE_RANGE * COMBAT_SENSE_RANGE && sq < distance {
                            best = Some(j as u32);
                            distance = sq;
                        }
                    }
                }
                assert_eq!(got, best, "observer {i}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn relink_handles_roster_changes_and_rebuilds_after_boundary_crossing() {
        let mut grid = Grid::default();
        let mut p = vec![Vec3::ZERO; CROWD_MIN + 3];
        let mut live = vec![0; p.len()];
        for i in [3, 5, 6, 8, CROWD_MIN + 2] {
            live[i] = 1;
            p[i] = Vec3::X * (i % 10) as f32;
        }
        assert!(grid.build(&p, &live));
        live[5] = 0;
        live[7] = 0xff;
        p[7] = p[3];
        assert!(grid.relink(&p, &live));
        let check = |grid: &Grid, p: &[Vec3], alive: &[u8]| {
            let mut reference = Grid::default();
            assert!(reference.build(p, alive));
            assert_eq!(grid.heads, reference.heads);
            for (i, &v) in alive.iter().enumerate() {
                if v != 0 {
                    assert_eq!(grid.next[i], reference.next[i]);
                }
            }
        };
        check(&grid, &p, &live);
        p[CROWD_MIN + 2].z = -13.;
        assert!(grid.build(&p, &live));
        check(&grid, &p, &live);
        p[7].y = f32::NAN;
        assert!(!grid.build(&p, &live));
        live.fill(0);
        assert!(!grid.build(&p, &live));
    }

    #[test]
    fn full_blocks_relink_like_rebuild_and_interior_rank_matches_brute_force() {
        let mut p: Vec<_> = (0..35).map(|i| Vec3::new(1.5 + i as f32 * 0.01, 0., 2.)).collect();
        p[1].x = 4.;
        let mut live = vec![1; p.len()];
        let mut grid = Grid::default();
        assert!(grid.build(&p, &live));
        p[8].x = 4.25;
        live[19] = 0;
        assert!(grid.relink(&p, &live));
        let mut reference = Grid::default();
        assert!(reference.build(&p, &live));
        assert_eq!(grid.heads, reference.heads);
        for (i, &alive) in live.iter().enumerate() {
            if alive == 0 {
                continue;
            }
            assert_eq!(grid.next[i], reference.next[i]);
            let ranked = |indexed| grid.nearest_k::<3>(indexed, &p, &live, i, |j| j != i);
            assert_eq!(ranked(true), ranked(false));
        }
    }

    #[test]
    fn dense_cell_bounds_preserve_cross_edge_ties_and_rank() {
        let mut grid = Grid::default();
        for edge in [-999_992., -4., 0., 4., 999_992.] {
            let mut p = vec![Vec3::new(edge - 1., 0., 1.), Vec3::new(edge, 0., 1.),
                             Vec3::new(edge - 2., 0., 1.)];
            for i in 0..256 {
                p.push(Vec3::new(edge + (i % 16) as f32 - 8., (i % 3) as f32 + 2.,
                                 (i / 16) as f32 - 8.));
            }
            let live = vec![1; p.len()];
            assert!(grid.build(&p, &live));
            assert_eq!(grid.nearest(true, &p, &live, 0, |j| j != 0), Some(1));
            for i in 0..p.len() {
                let ranked = |indexed| grid.nearest_k::<3>(indexed, &p, &live, i, |j| j != i);
                assert_eq!(ranked(true), ranked(false));
            }
        }
    }

    #[test]
    fn exact_rings_and_fallback() {
        let mut g = Grid::default();
        let mut p = vec![
            Vec3::ZERO,
            Vec3::X * 45.,
            Vec3::X * (-45.),
            Vec3::Y * 46.,
            Vec3::X,
            Vec3::Z,
            Vec3::X * 45.001,
        ];
        let live = [1, 1, 1, 1, 0, 1, 1];
        for origin in [-90., -4.01, -0.01, 0., 0.01, 3.999, 4.] {
            let q: Vec<_> = p.iter().map(|v| *v + Vec3::splat(origin)).collect();
            assert!(g.build(&q, &live));
            let nearest = |indexed| g.nearest(indexed, &q, &live, 0, |j| j != 0 && j != 5);
            assert_eq!(nearest(true), nearest(false));
            let ranked = g.nearest_k::<6>(true, &q, &live, 0, |j| j != 0);
            let mut reference = [None; 6];
            for k in 0..reference.len() {
                let next = g.nearest(false, &q, &live, 0, |j| {
                    j != 0 && !reference[..k].contains(&Some(j as u32))
                });
                reference[k] = next;
            }
            assert_eq!(ranked, reference);
            if origin == 0. {
                assert_eq!(nearest(true), Some(1));
            }
        }
        p[1] = Vec3::splat(900_000.);
        assert!(!g.build(&p, &live));
        p[1] = Vec3::splat(f32::NAN);
        assert!(!g.build(&p, &live));
        assert_eq!(
            g.nearest(false, &p, &live, 0, |j| j != 0 && j != 5),
            Some(2)
        );
        assert!(g.build(&p[..1], &live[..1]));
        assert_eq!(g.nearest(true, &p[..1], &live[..1], 0, |_| false), None);
    }

    #[test]
    #[ignore = "requires GWE_ROOT and factory, full linear oracle"]
    fn factory_search_oracle() {
        for agents in [10_000, 50_000] {
            let mut world = WorldSim::new(&SimConfig {
                root: std::env::var("GWE_ROOT").unwrap(),
                level: "factory".into(),
                agents,
                combat: true,
                hz: 60,
                nav_budget_us: 0,
                plan_budget_us: 0,
                ..Default::default()
            })
            .unwrap();
            world.combat.search.check = true;
            let mut total = 0;
            // Agents with a retained target or a pending ray skip acquisition.
            // Check every live query for at least 24 ticks, then keep going
            // until the original linear-oracle coverage is reached.
            let mut ticks = 0;
            while ticks < 24 || (total < agents && ticks < 240) {
                world.tick();
                ticks += 1;
                total += world.combat.search.queries.len();
            }
            assert!(total >= agents, "search n={agents} ticks={ticks} verified={total}");
            println!("search n={agents} ticks={ticks} verified={total}");
        }
    }
}
