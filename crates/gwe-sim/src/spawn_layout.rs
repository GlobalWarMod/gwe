//! Spawn placement and overlap diagnostics (plan 55, N1).
//!
//! The pre-N1 placement kept only a 1.2 m XZ separation between candidates
//! (even across floors) and, after exhausting the sampled points, reused the
//! same centres with shrinking rings while keeping the original Y without any
//! floor / wall / neighbour check. On a level with few mesh vertices (`labx8`,
//! 3 656 primary points) 5 000 / 10 000 agents therefore produced thousands of
//! overlapping capsules.
//!
//! This module replaces that with:
//!
//! * a reservation index that accounts for the capsule vertical interval
//!   ([`CAPSULE_HEIGHT`]): two centres closer than [`SPAWN_MIN_SEPARATION`]
//!   horizontally only conflict when their vertical intervals overlap, so a
//!   second floor 2 m above the first is a valid place while the same XZ 0.5 m
//!   apart is not;
//! * deterministic supplementation of the candidate set across the navigable
//!   surface (nav graph nodes of `level.ai` first, then a fixed grid over the
//!   candidate area per support layer) when the sampled candidates cannot host
//!   the requested crowd;
//! * support / slope / head clearance / free-capsule validation of every
//!   candidate and of the final placement;
//! * an explicit opt-in stress mode ([`place_spawns`] with
//!   `allow_overlap = true`) that reproduces the old overlapping spawn
//!   (unchanged schedule and ring fallback) for stress benchmarks only;
//! * [`diagnose`]: unique capsule centres, overlapping capsule pairs, maximum
//!   penetration depth, capsules without support and capsules inside static
//!   geometry — reported at T0, T1, T30 and at the end of the run.

use std::collections::HashMap;

use gwe_nav::{NavGraph, NodeId};
use gwe_physics::{PhysicsWorld, Vec3};
use gwe_physics_rapier::RapierPhysicsWorld;

/// Capsule half height of the human controller (`CharacterControllerDesc::human`).
pub const CAPSULE_HALF_HEIGHT: f32 = 0.55;
/// Capsule radius of the human controller.
pub const CAPSULE_RADIUS: f32 = 0.35;
/// Capsule center height above the supporting floor at spawn (m).
pub const CAPSULE_CENTER: f32 = 0.90;
/// Vertical half extent of the capsule (half height + radius), m.
pub const CAPSULE_HALF_EXTENT: f32 = CAPSULE_HALF_HEIGHT + CAPSULE_RADIUS;
/// Full capsule height (2 * half extent), m.
pub const CAPSULE_HEIGHT: f32 = 2.0 * CAPSULE_HALF_EXTENT;
/// Gap kept between the capsule bottom and the floor at spawn (m).
pub const SPAWN_GAP: f32 = 0.06;
/// Horizontal centre distance below which two capsules whose vertical
/// intervals overlap count as overlapping: the capsule diameter plus an 8 cm
/// margin (0.78 m).
pub const SPAWN_MIN_SEPARATION: f32 = 2.0 * CAPSULE_RADIUS + 0.08;
/// Smallest clearance the spawn clearance probe requires around a capsule (m).
pub const SPAWN_CLEARANCE: f32 = 0.5;
/// Probe distance the clearance rays start from (must exceed [`SPAWN_CLEARANCE`]).
pub const SPAWN_CLEARANCE_PROBE: f32 = 0.8;
/// Downward support probe length beyond the capsule half extent: the spawn gap
/// plus the character ground-snap distance (0.25 m).
const SUPPORT_PROBE: f32 = SPAWN_GAP + 0.25;
/// Decreasing spread schedule of the non-overlapping placement; every stage is
/// at least [`SPAWN_MIN_SEPARATION`], so no stage can place an overlapping
/// capsule.
pub const SPAWN_SEPARATION_SCHEDULE: [f32; 4] = [2.0, 1.2, 0.9, SPAWN_MIN_SEPARATION];
/// Legacy separation schedule of the stress mode (identical to the pre-N1 code).
pub const LEGACY_SEPARATION_SCHEDULE: [f32; 7] = [2.0, 1.2, 0.8, 0.6, 0.4, 0.25, 0.0];

/// SplitMix64 step (same generator as the candidate sampler of `sim.rs`).
#[inline]
fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Small XZ spatial hash (candidate sampling separation and the legacy stress
/// mode). Kept bit-identical to the pre-N1 `SepGrid`.
struct SepGrid {
    cell: f32,
    points: HashMap<(i32, i32), Vec<(f32, f32)>>,
}

impl SepGrid {
    fn new(separation: f32) -> Self {
        Self {
            cell: separation.max(0.25),
            points: HashMap::new(),
        }
    }

    #[inline]
    fn key(&self, x: f32, z: f32) -> (i32, i32) {
        ((x / self.cell).floor() as i32, (z / self.cell).floor() as i32)
    }

    /// Returns whether `(x, z)` is at least `separation` away from every stored point.
    fn is_free(&self, x: f32, z: f32, separation: f32) -> bool {
        let (kx, kz) = self.key(x, z);
        for dx in -1..=1 {
            for dz in -1..=1 {
                if let Some(cell) = self.points.get(&(kx + dx, kz + dz)) {
                    for &(px, pz) in cell {
                        let ddx = px - x;
                        let ddz = pz - z;
                        if ddx * ddx + ddz * ddz < separation * separation {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn insert(&mut self, x: f32, z: f32) {
        let key = self.key(x, z);
        self.points.entry(key).or_default().push((x, z));
    }
}

/// Reservation index of placed capsule centres.
///
/// Two reservations conflict when their vertical intervals
/// (`|dy| < CAPSULE_HEIGHT`) overlap **and** their horizontal distance is below
/// the requested separation (never below [`SPAWN_MIN_SEPARATION`], so no
/// placement stage can create an overlapping pair).
struct ReserveGrid {
    cell: f32,
    points: HashMap<(i32, i32), Vec<[f32; 3]>>,
}

impl ReserveGrid {
    fn new() -> Self {
        Self {
            cell: 2.0,
            points: HashMap::new(),
        }
    }

    #[inline]
    fn key(&self, x: f32, z: f32) -> (i32, i32) {
        ((x / self.cell).floor() as i32, (z / self.cell).floor() as i32)
    }

    fn is_free(&self, p: Vec3, separation: f32) -> bool {
        let sep = separation.max(SPAWN_MIN_SEPARATION);
        let r = (sep / self.cell).ceil().max(1.0) as i32;
        let (kx, kz) = self.key(p.x, p.z);
        for dx in -r..=r {
            for dz in -r..=r {
                if let Some(cell) = self.points.get(&(kx + dx, kz + dz)) {
                    for q in cell {
                        // The high capsule can settle while the lower rises on a slope.
                        if (q[1] - p.y).abs() >= CAPSULE_HEIGHT + 0.20 {
                            continue;
                        }
                        let ddx = q[0] - p.x;
                        let ddz = q[2] - p.z;
                        if ddx * ddx + ddz * ddz < sep * sep {
                            return false;
                        }
                    }
                }
            }
        }
        true
    }

    fn insert(&mut self, p: Vec3) {
        let key = self.key(p.x, p.z);
        self.points.entry(key).or_default().push([p.x, p.y, p.z]);
    }
}

/// Returns whether the 1.8 m capsule at `center` has at least [`SPAWN_CLEARANCE`]
/// of free space in eight horizontal directions at three heights: spawn points
/// jammed into a wall or clutter would pin the character controller forever.
///
/// Uses [`PhysicsWorld::cast_ray_world`] so a neighbouring capsule can never
/// hide static geometry (the pre-N1 helper used the character-including ray).
pub fn capsule_fits(physics: &RapierPhysicsWorld, center: Vec3) -> bool {
    let probe = SPAWN_CLEARANCE_PROBE;
    let blocked = probe - SPAWN_CLEARANCE;
    for k in 0..8 {
        let angle = k as f32 * std::f32::consts::TAU / 8.0;
        let dx = angle.cos();
        let dz = angle.sin();
        for dy in [-0.45f32, 0.0, 0.45] {
            let origin = Vec3::new(center.x + dx * probe, center.y + dy, center.z + dz * probe);
            let hit = physics.cast_ray_world(origin, Vec3::new(-dx, 0.0, -dz), probe);
            if hit.hit && hit.distance > blocked {
                return false;
            }
        }
    }
    true
}

/// Returns whether a walkable surface (normal.y >= 0.7, i.e. up to ~45.6
/// degrees) supports the capsule at `center` within the spawn gap plus the
/// ground-snap distance.
pub fn support_ok(physics: &RapierPhysicsWorld, center: Vec3) -> bool {
    let max_dist = CAPSULE_HALF_EXTENT + SUPPORT_PROBE;
    let hit = physics.cast_ray_world(center, Vec3::new(0.0, -1.0, 0.0), max_dist);
    hit.hit && hit.normal.y >= 0.7 && hit.distance <= max_dist
}

// The initial clearance disappears on the first gravity step. Check both
// positions, including grazing triangles missed by the sparse radial probes.
pub(super) fn valid_spawn(physics: &RapierPhysicsWorld, center: Vec3) -> bool {
    let hit = physics.cast_ray_world(center, Vec3::new(0., -1., 0.), CAPSULE_HALF_EXTENT + SUPPORT_PROBE);
    if !hit.hit || hit.normal.y < 0.7 || !capsule_fits(physics, center) || inside_static(physics, center) {
        return false;
    }
    let rest = CAPSULE_HALF_HEIGHT + (CAPSULE_RADIUS + 0.02) / hit.normal.y;
    let settled = Vec3::new(center.x, center.y + (rest - hit.distance), center.z);
    // A grazing side triangle can win the nearest-hit tie after a one-ULP
    // change in floor height. Validate the settled pose on both sides of
    // the rounding boundary before admitting a slope spawn.
    if hit.normal.y < 0.99999 {
        for y in [settled.y.next_down(), settled.y.next_up(), settled.y - 0.02] {
            if !support_ok(physics, Vec3::new(center.x, y, center.z)) {
                return false;
            }
        }
    }
    support_ok(physics, settled)
        && !physics.capsule_blocked(settled, CAPSULE_HALF_HEIGHT, CAPSULE_RADIUS)
        && !inside_static(physics, settled)
}

/// Drops a downward ray onto the collision surface and returns the capsule
/// center above the hit, or `None` when the hit is not walkable or the head is
/// blocked.
fn probe_floor(physics: &RapierPhysicsWorld, origin: Vec3, max_dist: f32) -> Option<Vec3> {
    let hit = physics.cast_ray_world(origin, Vec3::new(0.0, -1.0, 0.0), max_dist);
    if !hit.hit || hit.normal.y < 0.7 {
        return None;
    }
    let center = Vec3::new(hit.point.x, hit.point.y + CAPSULE_CENTER + SPAWN_GAP, hit.point.z);
    let head = physics.cast_ray_world(
        center + Vec3::new(0.0, CAPSULE_CENTER - 0.15, 0.0),
        Vec3::new(0.0, 1.0, 0.0),
        0.6,
    );
    if head.hit {
        return None;
    }
    Some(center)
}

/// Parameters of the walkable candidate sampling.
#[derive(Clone, Copy, Debug)]
pub struct SampleSpec {
    /// Target number of sampled walkable points.
    pub want_points: usize,
    /// Upper bound of random vertex probes.
    pub max_probes: usize,
    /// SplitMix64 seed of the sampler.
    pub seed: u64,
    /// XZ separation kept between sampled candidates (m).
    pub separation: f32,
}

/// Result of [`sample_walkable`].
pub struct Sampled {
    /// Validated walkable capsule centres.
    pub candidates: Vec<Vec3>,
    /// RNG state after the sampling (continues into the placement shuffle).
    pub rng: u64,
}

/// Samples walkable points from the raw cform vertices (pre-N1 algorithm,
/// unchanged): a downward ray from 2 m above the vertex, walkable slope, head
/// clearance, XZ separation and [`capsule_fits`].
pub fn sample_walkable(
    physics: &RapierPhysicsWorld,
    raw_verts: &[[f32; 3]],
    spec: &SampleSpec,
) -> Sampled {
    let pool = probe_pool(spec.want_points);
    sample_with_pool(physics, raw_verts, spec, pool.as_ref())
}

// Don't consume the live simulation's Rayon pool on a cold transition.
fn probe_pool(count: usize) -> Option<rayon::ThreadPool> {
    if count < 8192 {
        return None;
    }
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| (n.get() / 4).clamp(1, 3));
    if workers < 2 {
        return None;
    }
    rayon::ThreadPoolBuilder::new().num_threads(workers).build().ok()
}

fn sample_with_pool(
    physics: &RapierPhysicsWorld,
    raw_verts: &[[f32; 3]],
    spec: &SampleSpec,
    pool: Option<&rayon::ThreadPool>,
) -> Sampled {
    use rayon::prelude::*;
    let total_verts = raw_verts.len();
    let mut candidates = Vec::with_capacity(spec.want_points);
    let mut rng = spec.seed;
    if total_verts == 0 {
        return Sampled { candidates, rng };
    }
    let mut grid = SepGrid::new(spec.separation);
    let mut remaining = spec.max_probes;
    let mut inputs = Vec::new();
    let mut results = Vec::new();
    while candidates.len() < spec.want_points && remaining > 0 {
        // Never draw past the serial stopping point, even when every probe
        // succeeds. The next RNG word is used by the placement shuffle.
        let n = remaining.min(spec.want_points - candidates.len()).min(1024);
        let probe = |v: &[f32; 3]| {
            if !v.iter().all(|x| x.is_finite()) {
                return None;
            }
            let center = probe_floor(physics, Vec3::new(v[0], v[1] + 2.0, v[2]), 30.0)?;
            (grid.is_free(center.x, center.z, spec.separation) && capsule_fits(physics, center))
                .then_some(center)
        };
        let mut next = || raw_verts[(next_u64(&mut rng) % total_verts as u64) as usize];
        if let Some(pool) = pool.filter(|_| n >= 128) {
            inputs.clear();
            inputs.extend((0..n).map(|_| next()));
            pool.install(|| inputs.par_iter().map(probe).collect_into_vec(&mut results));
            // Earlier winners can only reduce the remaining free space.
            for &center in results.iter().flatten() {
                if grid.is_free(center.x, center.z, spec.separation) {
                    grid.insert(center.x, center.z);
                    candidates.push(center);
                }
            }
            remaining -= n;
        } else {
            if let Some(center) = probe(&next()) {
                grid.insert(center.x, center.z);
                candidates.push(center);
            }
            remaining -= 1;
        }
    }
    Sampled { candidates, rng }
}

/// Result of [`place_spawns`].
#[derive(Clone, Debug, Default)]
pub struct Placement {
    /// Capsule centres actually placed (`<= requested`).
    pub spawns: Vec<Vec3>,
    /// Number of valid non-overlapping places found (`== spawns.len()`).
    pub capacity: usize,
    /// Candidates added by the deterministic supplementation.
    pub supplemented: usize,
    /// `true` when the opt-in overlap stress mode produced the spawn.
    pub overlapped: bool,
    /// Placed centres dropped by the final validation (should be 0).
    pub invalid_final: usize,
}

/// Places `requested` capsule centres.
///
/// * `allow_overlap = false` (default): non-overlapping placement — spread
///   schedule with the vertical-aware reservation index, deterministic
///   supplementation across the navigable surface when the sampled candidates
///   are not enough, final support / clearance validation. Returns fewer
///   centres than requested when the level cannot host them; never overlaps.
/// * `allow_overlap = true`: the pre-N1 stress mode (unchanged schedule and
///   ring fallback that reuses centres with the original Y), which is known to
///   create overlapping capsules and must be reported separately.
pub fn place_spawns(
    physics: &RapierPhysicsWorld,
    candidates: &mut Vec<Vec3>,
    nav: Option<&NavGraph>,
    requested: usize,
    allow_overlap: bool,
    rng: &mut u64,
) -> Result<Placement, String> {
    if candidates.is_empty() {
        return Err("no walkable surface found on the level".to_owned());
    }
    // Fisher-Yates shuffle of the candidate order (same RNG consumption as the
    // pre-N1 code, so the stress mode reproduces the old spawn exactly).
    let mut order: Vec<usize> = (0..candidates.len()).collect();
    for i in (1..order.len()).rev() {
        let j = (next_u64(rng) % (i as u64 + 1)) as usize;
        order.swap(i, j);
    }
    if allow_overlap {
        let spawns = legacy_place(candidates, &order, requested);
        let capacity = spawns.len();
        return Ok(Placement {
            spawns,
            capacity,
            supplemented: 0,
            overlapped: true,
            invalid_final: 0,
        });
    }

    let mut reserve = ReserveGrid::new();
    let mut spawns: Vec<Vec3> = Vec::with_capacity(requested);
    for &sep in &SPAWN_SEPARATION_SCHEDULE {
        for &ci in &order {
            if spawns.len() >= requested {
                break;
            }
            let p = candidates[ci];
            if reserve.is_free(p, sep) {
                reserve.insert(p);
                spawns.push(p);
            }
        }
        if spawns.len() >= requested {
            break;
        }
    }
    // Final validation of the placed batch (support, slope, free capsule).
    let before = spawns.len();
    let pool = probe_pool(requested);
    if let Some(pool) = pool.as_ref().filter(|_| before >= 128) {
        use rayon::prelude::*;
        let keep: Vec<_> = pool.install(|| {
            spawns.par_iter().map(|&p| valid_spawn(physics, p)).collect()
        });
        let mut keep = keep.into_iter();
        spawns.retain(|_| keep.next().unwrap());
    } else {
        spawns.retain(|&p| valid_spawn(physics, p));
    }
    // Rebuild the reservation index from the validated batch: a dropped
    // candidate must not block the supplementation.
    reserve = ReserveGrid::new();
    for p in &spawns {
        reserve.insert(*p);
    }
    let invalid_final = before - spawns.len();

    // The terrain is immutable throughout placement. Each primary was checked
    // above and each supplement is checked before insertion. Repeating every
    // capsule and support query here cannot invalidate another point.
    let supplemented = if spawns.len() < requested {
        supplement(physics, candidates, nav, &mut reserve, &mut spawns, requested, pool.as_ref())
    } else {
        0
    };
    let capacity = spawns.len();
    Ok(Placement {
        spawns,
        capacity,
        supplemented,
        overlapped: false,
        invalid_final,
    })
}

/// Pre-N1 stress placement (schedule down to `0.0` plus the golden-angle ring
/// fallback that keeps the original Y and does not check the floor, walls or
/// neighbours).
fn legacy_place(candidates: &[Vec3], order: &[usize], requested: usize) -> Vec<Vec3> {
    let mut spawns: Vec<Vec3> = Vec::with_capacity(requested);
    for &sep in &LEGACY_SEPARATION_SCHEDULE {
        let mut sep_grid = SepGrid::new(sep.max(0.25));
        for p in &spawns {
            sep_grid.insert(p.x, p.z);
        }
        for &ci in order {
            if spawns.len() >= requested {
                break;
            }
            let p = candidates[ci];
            if sep > 0.0 && !sep_grid.is_free(p.x, p.z, sep) {
                continue;
            }
            sep_grid.insert(p.x, p.z);
            spawns.push(p);
        }
        if spawns.len() >= requested {
            break;
        }
    }
    // Dense crowd: reuse waypoints with small deterministic offsets.
    let mut cursor = 0usize;
    while spawns.len() < requested {
        let base = candidates[cursor % candidates.len()];
        let ring = (cursor / candidates.len()) as f32;
        let angle = (spawns.len() as f32) * 2.399_963; // golden angle
        let radius = 0.25 * (ring + 1.0);
        spawns.push(Vec3::new(
            base.x + radius * angle.cos(),
            base.y,
            base.z + radius * angle.sin(),
        ));
        cursor += 1;
    }
    spawns
}

// AI nodes are spatially sorted. Taking a prefix packs all extra agents
// into the first street. Bit reversal visits both halves, then quarters,
// without allocating a shuffle or consuming the gameplay RNG.
fn spread_nodes(count: usize) -> impl Iterator<Item = usize> {
    let bits = usize::BITS - count.saturating_sub(1).leading_zeros();
    (0..count.next_power_of_two())
        .map(move |i| i.reverse_bits().wrapping_shr(usize::BITS - bits))
        .filter(move |&i| i < count)
}

#[test]
fn spread_nodes_covers_ragged_graphs_once_and_spreads_prefix() {
    for n in [0, 1, 2, 3, 10, 256, 257, 223370] {
        let mut ids: Vec<_> = spread_nodes(n).collect();
        ids.sort_unstable();
        assert!(ids.into_iter().eq(0..n));
    }
    assert!(spread_nodes(256).take(4).eq([0, 128, 64, 192]));
}

#[allow(clippy::too_many_arguments)]
fn place_nodes(
    physics: &RapierPhysicsWorld,
    mut nodes: impl Iterator<Item = [f32; 3]>,
    pool: Option<&rayon::ThreadPool>,
    reserve: &mut ReserveGrid,
    candidates: &mut Vec<Vec3>,
    spawns: &mut Vec<Vec3>,
    requested: usize,
    separation: f32,
) {
    use rayon::prelude::*;
    let mut batch = Vec::new();
    let mut checked = Vec::new();
    while spawns.len() < requested {
        batch.clear();
        batch.extend(nodes.by_ref().take((requested - spawns.len()).min(2048)));
        if batch.is_empty() {
            break;
        }
        let probe = |pos: &[f32; 3]| {
            if !pos.iter().all(|v| v.is_finite()) {
                return None;
            }
            let origin = Vec3::new(pos[0], pos[1] + 1.2, pos[2]);
            let center = probe_floor(physics, origin, 2.4)?;
            ((center.y - pos[1]).abs() <= 1.3
                && reserve.is_free(center, separation)
                && valid_spawn(physics, center)).then_some(center)
        };
        if let Some(pool) = pool.filter(|_| batch.len() >= 128) {
            pool.install(|| batch.par_iter().map(probe).collect_into_vec(&mut checked));
        } else {
            checked.clear();
            checked.extend(batch.iter().map(probe));
        }
        // Indexed collection preserves graph order. Earlier winners within
        // this batch can only remove space from the original reservation.
        for &center in checked.iter().flatten() {
            if reserve.is_free(center, separation) {
                reserve.insert(center);
                candidates.push(center);
                spawns.push(center);
            }
        }
    }
}

/// Deterministic supplementation of the candidate set when the sampled
/// candidates cannot host the requested crowd.
///
/// 1. Every node of the `level.ai` graph (the whole AI-walkable surface) is
///    probed downward onto the floor and placed when the reservation index and
///    the clearance probe accept it.
/// 2. A fixed XZ grid (0.80 m step, second pass shifted by half a step) over
///    the bounding box of the candidates, per support layer (candidate Y
///    clusters), probes the floor near each layer.
///
/// Every supplemented point is added to `candidates` (navigation waypoints)
/// and to `spawns`; the loop stops as soon as `requested` centres are placed.
fn supplement(
    physics: &RapierPhysicsWorld,
    candidates: &mut Vec<Vec3>,
    nav: Option<&NavGraph>,
    reserve: &mut ReserveGrid,
    spawns: &mut Vec<Vec3>,
    requested: usize,
    pool: Option<&rayon::ThreadPool>,
) -> usize {
    let start = candidates.len();
    if let Some(graph) = nav {
        for separation in [1.4, SPAWN_MIN_SEPARATION] {
            let nodes = spread_nodes(graph.node_count() as usize)
                .map(|id| graph.node_position(id as NodeId));
            place_nodes(physics, nodes, pool, reserve, candidates, spawns, requested, separation);
        }
    }
    if spawns.len() < requested && !candidates.is_empty() {
        // Support layers: candidate heights clustered with a 0.5 m tolerance.
        let mut ys: Vec<f32> = candidates.iter().map(|p| p.y).collect();
        ys.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let mut layers: Vec<f32> = Vec::new();
        for y in ys {
            if layers.last().map_or(true, |&l| (y - l).abs() > 0.5) {
                layers.push(y);
            }
        }
        let mut min_x = f32::MAX;
        let mut min_z = f32::MAX;
        let mut max_x = f32::MIN;
        let mut max_z = f32::MIN;
        for p in candidates.iter() {
            min_x = min_x.min(p.x);
            max_x = max_x.max(p.x);
            min_z = min_z.min(p.z);
            max_z = max_z.max(p.z);
        }
        let step = 0.80f32;
        let half = step * 0.5;
        'passes: for &(ox, oz) in &[(0.0f32, 0.0f32), (half, half), (half, 0.0), (0.0, half)] {
            let mut z = min_z + oz;
            while z <= max_z {
                let mut x = min_x + ox;
                while x <= max_x {
                    for &layer_y in &layers {
                        if spawns.len() >= requested {
                            break 'passes;
                        }
                        // Probe from 2 m above the layer down 3 m: the topmost
                        // surface near the layer is the floor of that storey
                        // (a lower probe could find a floor hidden under an
                        // upper slab and place the capsule inside it). A hit
                        // far from the layer belongs to another storey.
                        let origin = Vec3::new(x, layer_y + 2.0, z);
                        if let Some(center) = probe_floor(physics, origin, 3.0) {
                            if (center.y - layer_y).abs() <= 0.6
                                && reserve.is_free(center, SPAWN_MIN_SEPARATION)
                                && valid_spawn(physics, center)
                            {
                                reserve.insert(center);
                                candidates.push(center);
                                spawns.push(center);
                            }
                        }
                    }
                    x += step;
                }
                z += step;
            }
        }
    }
    candidates.len() - start
}

/// Overlap / support diagnostics of one capsule-centre set.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SpawnDiagnostics {
    /// Capsule centres inspected.
    pub agents: usize,
    /// Distinct centres (1 mm quantisation); `< agents` means duplicate centres.
    pub unique_centres: usize,
    /// Pairs of capsules whose volumes intersect.
    pub overlapping_pairs: usize,
    /// Deepest penetration of an overlapping pair (m, `0` without overlaps):
    /// `min(2r - horizontal_distance, capsule_height - |dy|)`.
    pub max_penetration: f32,
    /// Capsules without a walkable support within the snap distance.
    pub no_support: usize,
    /// Capsules whose volume intersects static geometry.
    pub inside_static: usize,
}

/// Measures [`SpawnDiagnostics`] of `centres` against the static level.
///
/// `no_support` / `inside_static` use character-ignoring world rays, so a
/// neighbouring capsule never hides the floor or the wall.
pub fn diagnose(physics: &RapierPhysicsWorld, centres: &[Vec3]) -> SpawnDiagnostics {
    let mut diag = SpawnDiagnostics {
        agents: centres.len(),
        ..SpawnDiagnostics::default()
    };
    // Unique centres (1 mm quantisation).
    let mut seen: std::collections::HashSet<(i64, i64, i64)> =
        std::collections::HashSet::with_capacity(centres.len());
    for p in centres {
        let key = (
            (p.x * 1000.0).round() as i64,
            (p.y * 1000.0).round() as i64,
            (p.z * 1000.0).round() as i64,
        );
        seen.insert(key);
    }
    diag.unique_centres = seen.len();

    let trace = std::env::var_os("GWE_SPAWN_PROBES").is_some();
    // Overlapping pairs via a 0.75 m XZ grid (a pair needs < 0.70 m).
    let cell = 0.75f32;
    let mut grid: HashMap<(i32, i32), Vec<usize>> = HashMap::with_capacity(centres.len());
    for (i, p) in centres.iter().enumerate() {
        let kx = (p.x / cell).floor() as i32;
        let kz = (p.z / cell).floor() as i32;
        for dx in -1..=1 {
            for dz in -1..=1 {
                if let Some(bucket) = grid.get(&(kx + dx, kz + dz)) {
                    for &j in bucket {
                        let q = centres[j];
                        let d = crate::agent_contacts::capsule_distance(*p, q);
                        if d < 2.0 * CAPSULE_RADIUS {
                            let pen = 2.0 * CAPSULE_RADIUS - d;
                            if trace {
                                eprintln!("spawn-pair a={i} b={j} depth={pen:.4} pa={p:?} pb={q:?}");
                            }
                            diag.overlapping_pairs += 1;
                            if pen > diag.max_penetration {
                                diag.max_penetration = pen;
                            }
                        }
                    }
                }
            }
        }
        grid.entry((kx, kz)).or_default().push(i);
    }

    for (index, p) in centres.iter().enumerate() {
        let unsupported = !support_ok(physics, *p);
        let inside = inside_static(physics, *p);
        diag.no_support += usize::from(unsupported);
        diag.inside_static += usize::from(inside);
        if trace && (inside || unsupported) {
            let down = physics.cast_ray_world(*p, Vec3::new(0., -1., 0.), 10.);
            let up = physics.cast_ray_world(*p, Vec3::new(0., 1., 0.), CAPSULE_HALF_EXTENT);
            let reason = if !inside { "clear" }
                else if down.hit && down.distance < CAPSULE_HALF_EXTENT - 0.02 { "floor" }
                else if up.hit && up.distance < CAPSULE_HALF_EXTENT - 0.02 { "ceiling" }
                else { "side" };
            eprintln!("spawn-probe index={index} xyz={:.3},{:.3},{:.3} unsupported={unsupported} inside={reason} floor={} distance={:.4} normal_y={:.4}",
                p.x, p.y, p.z, down.hit, down.distance, down.normal.y);
        }
    }
    diag
}

/// Returns whether the capsule at `center` intersects static geometry: a
/// downward or upward probe hits inside the capsule half extent, or one of the
/// eight horizontal probes at three heights hits inside the capsule radius.
fn inside_static(physics: &RapierPhysicsWorld, center: Vec3) -> bool {
    let down = physics.cast_ray_world(center, Vec3::new(0.0, -1.0, 0.0), CAPSULE_HALF_EXTENT);
    if down.hit && down.distance < CAPSULE_HALF_EXTENT - 0.02 {
        return true;
    }
    let up = physics.cast_ray_world(center, Vec3::new(0.0, 1.0, 0.0), CAPSULE_HALF_EXTENT);
    if up.hit && up.distance < CAPSULE_HALF_EXTENT - 0.02 {
        return true;
    }
    for k in 0..8 {
        let angle = k as f32 * std::f32::consts::TAU / 8.0;
        let dir = Vec3::new(angle.cos(), 0.0, angle.sin());
        for dy in [-0.45f32, 0.0, 0.45] {
            let origin = Vec3::new(center.x, center.y + dy, center.z);
            let hit = physics.cast_ray_world(origin, dir, CAPSULE_RADIUS);
            if hit.hit {
                return true;
            }
        }
    }
    false
}

/// Checkpoint of the spawn diagnostics reported by the headless run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpawnCheckPhase {
    /// Right after the world was built (T0).
    T0,
    /// After 1 tick.
    T1,
    /// After 30 ticks.
    T30,
    /// At the end of the run.
    End,
}

impl SpawnCheckPhase {
    /// Label used by the report line.
    pub fn label(self) -> &'static str {
        match self {
            SpawnCheckPhase::T0 => "T0",
            SpawnCheckPhase::T1 => "T1",
            SpawnCheckPhase::T30 => "T30",
            SpawnCheckPhase::End => "end",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_physics::{BodyDesc, ColliderShape};

    /// Flat square floor at height `y` spanning `[x0, x1] x [z0, z1]`.
    fn floor(physics: &mut RapierPhysicsWorld, x0: f32, x1: f32, z0: f32, z1: f32, y: f32) {
        let verts = vec![
            Vec3::new(x0, y, z0),
            Vec3::new(x1, y, z0),
            Vec3::new(x1, y, z1),
            Vec3::new(x0, y, z1),
        ];
        // Two triangles, up-facing.
        let indices = vec![[0u32, 2, 1], [0, 3, 2]];
        physics
            .add_body(&BodyDesc::static_body(ColliderShape::trimesh(verts, indices)))
            .expect("floor body");
        physics.step(1.0 / 60.0);
    }

    fn two_floor_world() -> RapierPhysicsWorld {
        let mut physics = RapierPhysicsWorld::new();
        floor(&mut physics, -6.0, 6.0, -6.0, 6.0, 0.0);
        floor(&mut physics, -6.0, 6.0, -6.0, 6.0, 3.0);
        physics
    }

    #[test]
    fn two_floors_with_same_xz_are_both_placeable() {
        let physics = two_floor_world();
        let mut candidates = vec![
            Vec3::new(0.0, 0.96, 0.0),
            Vec3::new(0.0, 3.96, 0.0),
        ];
        let mut rng = 1u64;
        let placed = place_spawns(&physics, &mut candidates, None, 2, false, &mut rng).unwrap();
        assert_eq!(placed.spawns.len(), 2, "both floors must accept a capsule");
        let diag = diagnose(&physics, &placed.spawns);
        assert_eq!(diag.overlapping_pairs, 0, "3 m apart vertically: no overlap");
        assert_eq!(diag.no_support, 0);
        assert_eq!(diag.inside_static, 0);
    }

    #[test]
    fn same_xz_less_than_capsule_height_apart_conflicts() {
        let mut physics = RapierPhysicsWorld::new();
        // A 0.4 m x 0.4 m shaft with two floors 1.2 m apart: the capsule of the
        // upper floor intersects the lower one (vertical intervals overlap) and
        // the shaft is too narrow for a second non-overlapping place.
        floor(&mut physics, -0.2, 0.2, -0.2, 0.2, 0.0);
        floor(&mut physics, -0.2, 0.2, -0.2, 0.2, 1.2);
        let mut candidates = vec![
            Vec3::new(0.0, 0.96, 0.0),
            Vec3::new(0.0, 2.16, 0.0),
        ];
        let mut rng = 1u64;
        let placed = place_spawns(&physics, &mut candidates, None, 2, false, &mut rng).unwrap();
        assert_eq!(placed.spawns.len(), 1, "second floor 1.2 m above conflicts: {:?} supp={}", placed.spawns, placed.supplemented);
        let diag = diagnose(&physics, &placed.spawns);
        assert_eq!(diag.overlapping_pairs, 0);
    }

    #[test]
    fn travel_walkable_batches_preserve_candidates_and_rng() {
        let mut physics = RapierPhysicsWorld::new();
        floor(&mut physics, -100.0, 100.0, -100.0, 100.0, 0.0);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let mut verts: Vec<_> = (0..4096)
            .map(|i| [(i % 64) as f32 * 0.8, 0.0, (i / 64) as f32 * 0.8])
            .collect();
        verts[1][0] = f32::NAN;
        for (want_points, max_probes) in [(1500, 1517), (600, 5000)] {
            let spec = SampleSpec { want_points, max_probes, seed: 33, separation: 1.0 };
            let serial = sample_with_pool(&physics, &verts, &spec, None);
            let staged = sample_with_pool(&physics, &verts, &spec, Some(&pool));
            assert_eq!(serial.candidates.len() == want_points, want_points == 600);
            assert_eq!(serial.candidates, staged.candidates);
            assert_eq!(serial.rng, staged.rng);
        }
    }

    #[test]
    fn travel_spawn_parallel_batches_match_serial_reservations() {
        let mut physics = RapierPhysicsWorld::new();
        floor(&mut physics, -100.0, 100.0, -100.0, 100.0, 0.0);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let nodes = (0..4096).map(|i| [(i % 64) as f32 * 0.6, 0.0, (i / 64) as f32 * 0.6]);
        let mut reserve = ReserveGrid::new();
        let mut expected = Vec::new();
        for pos in nodes.clone() {
            let origin = Vec3::new(pos[0], 1.2, pos[2]);
            let center = probe_floor(&physics, origin, 2.4).unwrap();
            if reserve.is_free(center, 1.4) && valid_spawn(&physics, center) {
                reserve.insert(center);
                expected.push(center);
            }
        }
        assert!(!expected.is_empty());
        let mut spawns = Vec::new();
        let mut candidates = Vec::new();
        place_nodes(&physics, nodes, Some(&pool), &mut ReserveGrid::new(),
            &mut candidates, &mut spawns, 4096, 1.4);
        assert_eq!(spawns, expected);
        assert_eq!(candidates, expected);
    }

    #[test]
    fn narrow_room_overload_places_fewer_and_never_overlaps() {
        let mut physics = RapierPhysicsWorld::new();
        // 2 m x 2 m room floor.
        floor(&mut physics, 0.0, 2.0, 0.0, 2.0, 0.0);
        // Candidates across the room on a 0.3 m lattice (far more than fit).
        let mut candidates = Vec::new();
        for ix in 0..7 {
            for iz in 0..7 {
                candidates.push(Vec3::new(0.1 + ix as f32 * 0.3, 0.96, 0.1 + iz as f32 * 0.3));
            }
        }
        let mut rng = 7u64;
        let placed = place_spawns(&physics, &mut candidates, None, 40, false, &mut rng).unwrap();
        assert!(
            placed.spawns.len() < 40,
            "narrow room cannot host 40 capsules, got {}",
            placed.spawns.len()
        );
        assert!(placed.spawns.len() >= 1);
        assert_eq!(placed.capacity, placed.spawns.len());
        let diag = diagnose(&physics, &placed.spawns);
        assert_eq!(diag.overlapping_pairs, 0, "no silent overlap");
        assert_eq!(diag.no_support, 0);
    }

    #[test]
    fn stress_mode_reproduces_overlaps() {
        let mut physics = RapierPhysicsWorld::new();
        floor(&mut physics, 0.0, 4.0, 0.0, 4.0, 0.0);
        let mut candidates = Vec::new();
        for ix in 0..4 {
            for iz in 0..4 {
                candidates.push(Vec3::new(0.5 + ix as f32 * 1.0, 0.96, 0.5 + iz as f32 * 1.0));
            }
        }
        let mut rng = 11u64;
        let placed = place_spawns(&physics, &mut candidates, None, 60, true, &mut rng).unwrap();
        assert_eq!(placed.spawns.len(), 60, "stress mode always fills the request");
        assert!(placed.overlapped);
        let diag = diagnose(&physics, &placed.spawns);
        assert!(
            diag.overlapping_pairs > 0,
            "stress mode must reproduce the old overlapping spawn"
        );
        assert!(diag.max_penetration > 0.0);
    }

    #[test]
    fn diagnose_counts_duplicate_centres_and_penetration() {
        let mut physics = RapierPhysicsWorld::new();
        floor(&mut physics, -6.0, 6.0, -6.0, 6.0, 0.0);
        let centres = vec![
            Vec3::new(0.0, 0.96, 0.0),
            Vec3::new(0.0, 0.96, 0.0),
            Vec3::new(0.5, 0.96, 0.0),
            Vec3::new(5.0, 0.96, 0.0),
        ];
        let diag = diagnose(&physics, &centres);
        assert_eq!(diag.agents, 4);
        assert_eq!(diag.unique_centres, 3);
        // (0,0)-(0,0) depth 0.70; (0,0)-(0.5,0) depth 0.20; (0,0) duplicate pair with 0.5 too.
        assert!(diag.overlapping_pairs >= 3, "pairs: {}", diag.overlapping_pairs);
        assert!((diag.max_penetration - 0.70).abs() < 1e-3, "{}", diag.max_penetration);
        assert_eq!(diag.no_support, 0);
    }

    #[test]
    fn separated_caps_do_not_count_as_overlapping_cylinders() {
        let physics = RapierPhysicsWorld::new();
        let lower = Vec3::new(0.0, 0.96, 0.0);
        let upper = Vec3::new(0.6, 2.56, 0.0);
        assert_eq!(diagnose(&physics, &[lower, upper]).overlapping_pairs, 0);
        let closer = Vec3::new(0.3, 2.46, 0.0);
        let hit = diagnose(&physics, &[lower, closer]);
        assert_eq!(hit.overlapping_pairs, 1);
        assert!((hit.max_penetration - 0.2).abs() < 1e-5);
    }

    #[test]
    fn diagnose_reports_no_support_and_inside_static() {
        let mut physics = RapierPhysicsWorld::new();
        floor(&mut physics, -6.0, 6.0, -6.0, 6.0, 0.0);
        // 5 m above the floor: no support within the snap distance.
        // 0.3 m above the floor: capsule bottom 0.6 m below the floor -> inside static.
        let centres = vec![Vec3::new(0.0, 5.0, 0.0), Vec3::new(3.0, 0.3, 0.0)];
        let diag = diagnose(&physics, &centres);
        assert_eq!(diag.no_support, 1);
        assert_eq!(diag.inside_static, 1);
    }
}
