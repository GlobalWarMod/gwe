//! Plan 55 N3: inter-character capsule contact resolution for [`ControllerMode::Fast`].
//!
//! The Fast character controller resolves every move against static world geometry
//! only (plan 55 N2): the parallel character batch computes all proposals from the
//! frozen world, so two capsules walking into each other both succeed and the
//! kinematic bodies pass through one another (two `r = 0.35` capsules at `0.78 m`
//! moving `0.05 m` each end up `0.68 m` apart instead of `>= 0.70 m`). This module
//! restores the missing inter-character constraint *after* the proposals are
//! computed and *before* they are applied.
//!
//! # Rules
//!
//! * **Candidates.** One uniform XZ grid over the combined (`old ∪ proposed`, grown
//!   by the conservative reach [`GRID_REACH`]) AABB of every capsule: never
//!   `O(N^2)`. Agents and buckets are enumerated in the logical identity order
//!   `(id, generation)`, so the outcome is independent of the request order and of
//!   the number of threads. An idle tick (nothing moved) returns immediately
//!   without touching the grid.
//! * **Long moves (plan 63/W2, plan 79/C1).** An agent whose swept rectangle
//!   exceeds the per-agent or per-tick grid cell budget leaves the grid and is
//!   resolved exactly: every long agent checks *all* valid ordinary agents
//!   regardless of the identity rank and the long agents of higher rank, each
//!   pair in canonical rank order, so no pair disappears when two identities
//!   swap their order. The fallback pair budget `L·S + L·(L−1)/2` is computed
//!   with checked arithmetic before any position changes; past the budget the
//!   tick is refused with every position unchanged.
//! * **Watched pairs (plan 62 §5 D3).** A candidate pair is watched when its
//!   capsules along the requested sweeps come within
//!   `MIN_SEPARATION + MAX_CORRECTION_M`, *or* when its proposed capsules are
//!   within `MIN_SEPARATION + 2 * MAX_CORRECTION_M`: after the projections each
//!   side may still be shifted by its per-tick correction budget, so a pair that
//!   is not close along its own motion can still be pressed together by other
//!   agents' corrections. Such a pair is projected and, when the budget / walls
//!   keep it overlapping, reported as a residual — never silently dropped.
//! * **Conflict.** A pair conflicts when its capsule distance along the tick
//!   (`old -> proposed`, linear motion) drops below [`MIN_SEPARATION`]
//!   (`2 * radius + offset = 0.72 m`). Upright capsules use the distance between
//!   their vertical axis segments, so capsules on different floors never interact.
//! * **Crossing (pass-through).** A pair that is clear at the start of the tick,
//!   enters contact during it and ends clear or on the other side (a high-speed
//!   head-on exchange) is stopped at its first contact time along both motions:
//!   capsules cannot tunnel through each other.
//! * **Separation.** Overlapping pairs are projected apart by position-based
//!   iterations in stable pair order. A stationary side never yields (a queue or a
//!   wall is not pushed). Two movers share the correction by their closing speed
//!   along the contact normal, and each agent's correction is capped at the motion
//!   it asked for this tick (plus any overlap it already had at the start): a
//!   clear-at-start pair therefore never shoves a side behind its old (wall-valid)
//!   position — a head-on pair simply stops at the contact distance. Coincident
//!   centres get a separation direction derived from the pair's identity hash, so
//!   the split is deterministic.
//! * **Walls and floor.** Every shift is re-checked against static geometry
//!   ([`PhysicsWorld::capsule_blocked`], which ignores character capsules and
//!   sensors) and for a floor below the corrected position (a downward
//!   world-only ray within the Fast snap distance, [`SUPPORT_PROBE_SLACK`]).
//!   A shift that would push the capsule into a wall or off a ledge is rejected
//!   (the valid position is kept) and the remaining separation is shifted to the
//!   other side; when neither side can take it, the residual penetration is
//!   reported, not hidden.
//! * **Budget.** At most [`MAX_CORRECTION_M`] per agent per tick (one full
//!   separation, enough to pull coincident capsules apart) and at most
//!   [`MAX_ITERATIONS`] passes over the watched pair list.
//!
//! Dynamic rigid bodies are not part of the pair set: the Fast controller does not
//! push crates either, only the character capsules resolve against each other.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use gwe_physics::{CharacterId, PhysicsWorld, Vec3};

#[path = "contact_candidates.rs"]
mod candidates;
#[path = "contact_components.rs"]
mod components;
#[path = "contact_dispatch.rs"]
pub(crate) mod dispatch;
#[path = "contact_grid.rs"]
mod grid;
use grid::CellMap;

/// Capsule radius of a simulated human NPC (metres).
pub const AGENT_RADIUS: f32 = 0.35;
/// Capsule half height (cylinder half-length) of a 1.8 m human capsule.
pub const AGENT_HALF_HEIGHT: f32 = 0.55;
/// Total capsule height (`2 * (AGENT_HALF_HEIGHT + AGENT_RADIUS)`).
pub const AGENT_HEIGHT: f32 = 1.8;
/// Controller skin offset: two capsules keep this extra clearance instead of grazing.
pub const AGENT_OFFSET: f32 = 0.02;
/// Minimum centre distance of two capsules on the same floor (`2 * r + offset = 0.72 m`).
pub const MIN_SEPARATION: f32 = 2.0 * AGENT_RADIUS + AGENT_OFFSET;
/// Largest displacement the contact solver may apply to one agent in one tick (m):
/// one full capsule separation ([`MIN_SEPARATION`]), enough to pull two coincident
/// capsules apart in one tick while still bounding a dense-crowd push cascade.
pub const MAX_CORRECTION_M: f32 = 0.75;
/// Position-based passes over the watched pair list.
pub const MAX_ITERATIONS: u32 = 4;
/// Displacement (m) above which an agent counts as moving for the pair rules.
pub const MOVED_EPS: f32 = 1.0e-5;
/// Penetration (m) below which a pair counts as separated (numerical slack).
pub const PENETRATION_EPS: f32 = 1.0e-5;
/// Penetration (m) above which a remaining overlap is reported as a residual pair.
pub const RESIDUAL_EPS: f32 = 1.0e-3;
/// Numerical slack (m) of the per-agent correction budget: the closing share of a
/// pair equals the agent's own motion up to rounding, so without it a pair that
/// only just touches would reject its own correction.
const BUDGET_EPS: f32 = 1.0e-4;
/// Vertical slack (m) of the support probe of a correction target: a corrected
/// position must still have floor below it (capsule foot + the Fast snap
/// distance), so the crowd never pushes an agent over a ledge or down a hole (it
/// would lose its grounded state next tick). A step down within the snap
/// distance stays valid.
const SUPPORT_PROBE_SLACK: f32 = 0.18;
/// Uniform horizontal grid cell size (m); larger than one capsule diameter.
const GRID_CELL: f32 = 1.5;
/// Conservative horizontal reach (m) of one agent's grown swept rectangle in
/// the grid (plan 62 §5 D3).
///
/// The pair filter watches pairs whose *proposals* come within
/// `MIN_SEPARATION + 2 * MAX_CORRECTION_M` (both sides may still be shifted by
/// the full per-tick correction budget during the projections), so the two
/// grown rectangles of such a pair must overlap: half of that reach on each
/// side. (`MIN_SEPARATION / 2 = AGENT_RADIUS + AGENT_OFFSET / 2` covers the
/// capsule radius and the separation offset, `MAX_CORRECTION_M` the correction
/// budget of one side.)
const GRID_REACH: f32 = MIN_SEPARATION * 0.5 + MAX_CORRECTION_M;
/// Absolute coordinate ceiling (m) of a grid cell index: coordinates that are
/// non-finite or beyond this range are excluded from contact resolution and
/// counted in [`ContactReport::invalid_inputs`] (plan 63/W2).
const MAX_COORD_M: f32 = 1.0e6;
/// Maximum grid cells one agent's swept rectangle may cover before the move is
/// handled by the exact all-pairs fallback instead of enumerating cells (plan
/// 63/W2: a 10 km teleport used to ask for ~22 million cells).
const MAX_CELLS_PER_AGENT: u64 = 4096;
/// Maximum total grid cell insertions per tick; further agents fall back to
/// the exact path (bounded by [`MAX_LONG_AGENTS`]).
const MAX_GRID_ENTRIES: u64 = 4_000_000;
/// Maximum number of long-fallback agents one tick may resolve; past it the
/// resolution is refused deterministically (positions stay unchanged, no
/// silent contact-list truncation).
const MAX_LONG_AGENTS: usize = 128;
/// Maximum number of exact fallback pairs one tick may test.
const MAX_FALLBACK_PAIRS: u64 = 4_000_000;

/// One agent capsule proposed by the character batch (input to [`AgentContacts::resolve`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ContactAgent {
    /// Caller index (the simulation agent index), echoed back for applying the result.
    pub agent: usize,
    /// Stable gameplay id of the slot (survives a respawn).
    pub id: u32,
    /// Spawn generation of the slot: the logical identity is `(id, generation)`.
    pub generation: u32,
    /// Physics character capsule moved by the batch.
    pub character: CharacterId,
    /// Capsule centre before this tick's move.
    pub old: Vec3,
    /// Capsule centre proposed by the batch (not yet applied to the physics world).
    pub proposed: Vec3,
}

/// Diagnostics of one contact-resolution pass.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ContactReport {
    /// Agents that belong to at least one candidate pair.
    pub active: u64,
    /// Agents that moved more than [`MOVED_EPS`] this tick.
    pub moved: u64,
    /// Candidate pairs tested (from the spatial grid).
    pub candidates: u64,
    /// Pairs whose swept capsule distance dropped below [`MIN_SEPARATION`].
    pub colliding: u64,
    /// Pairs stopped at their contact time before passing through each other.
    pub crossing: u64,
    /// Accepted per-side correction shifts.
    pub corrections: u64,
    /// Shifts rejected because the corrected position overlaps static geometry.
    /// Shifts rejected because the corrected position overlaps static geometry.
    pub wall_rejected: u64,
    /// Shifts rejected because the corrected position has no floor below it
    /// (would push the capsule off a ledge / into a hole).
    pub ground_rejected: u64,
    /// Logical shift checks against the scene, including repeated targets.
    pub wall_checks: u64,
    /// Pairs still overlapping by more than [`RESIDUAL_EPS`] after the iterations.
    pub residual_pairs: u64,
    /// Deepest interpenetration before correction (m).
    pub max_pen_before: f32,
    /// Deepest residual interpenetration after correction (m).
    pub max_pen_after: f32,
    /// Position-based iterations actually run.
    pub iterations: u32,
    /// Agents whose step was resolved by the exact all-pairs fallback (long
    /// move / cell budget, plan 63/W2).
    pub long_moves: u64,
    /// Agents excluded because `old` or the proposed position was non-finite
    /// or outside the coordinate range (plan 63/W2).
    pub invalid_inputs: u64,
    /// `1` when the tick exceeded the grid/fallback budget and the resolution
    /// was refused with all positions left unchanged (plan 63/W2).
    pub budget_rejected: u64,
}

/// Accumulated contact counters over many ticks (headless report line).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ContactTotals {
    /// Sum of [`ContactReport::candidates`].
    pub candidates: u64,
    /// Sum of [`ContactReport::colliding`].
    pub colliding: u64,
    /// Sum of [`ContactReport::crossing`].
    pub crossing: u64,
    /// Sum of [`ContactReport::corrections`].
    pub corrections: u64,
    /// Sum of [`ContactReport::wall_rejected`].
    /// Sum of [`ContactReport::wall_rejected`].
    pub wall_rejected: u64,
    /// Sum of [`ContactReport::ground_rejected`].
    pub ground_rejected: u64,
    /// Sum of [`ContactReport::wall_checks`].
    pub wall_checks: u64,
    /// Sum of [`ContactReport::residual_pairs`].
    pub residual_pairs: u64,
    /// Ticks with at least one pair above the residual tolerance.
    pub residual_ticks: u64,
    /// Ticks with residual penetration above 5 cm.
    pub deep_ticks: u64,
    /// Deepest pre-correction penetration over the run (m).
    pub max_pen_before: f32,
    /// Deepest post-correction residual over the run (m).
    pub max_pen_after: f32,
    /// Ticks with at least one candidate pair.
    pub ticks_with_contacts: u64,
    /// Sum of [`ContactReport::long_moves`].
    pub long_moves: u64,
    /// Sum of [`ContactReport::invalid_inputs`].
    pub invalid_inputs: u64,
    /// Number of ticks refused by the grid/fallback budget.
    pub budget_rejected: u64,
    /// Wall time spent in [`AgentContacts::resolve`] over the run (ms).
    pub ms_total: f64,
}

impl ContactTotals {
    /// Folds one tick's report into the totals.
    pub fn add(&mut self, report: &ContactReport, ms: f64) {
        self.candidates += report.candidates;
        self.colliding += report.colliding;
        self.crossing += report.crossing;
        self.corrections += report.corrections;
        self.wall_rejected += report.wall_rejected;
        self.wall_checks += report.wall_checks;
        self.ground_rejected += report.ground_rejected;
        self.residual_pairs += report.residual_pairs;
        self.residual_ticks += u64::from(report.residual_pairs > 0);
        self.deep_ticks += u64::from(report.max_pen_after > 0.05);
        if report.max_pen_before > self.max_pen_before {
            self.max_pen_before = report.max_pen_before;
        }
        if report.max_pen_after > self.max_pen_after {
            self.max_pen_after = report.max_pen_after;
        }
        if report.candidates > 0 {
            self.ticks_with_contacts += 1;
        }
        self.long_moves += report.long_moves;
        self.invalid_inputs += report.invalid_inputs;
        self.budget_rejected += report.budget_rejected;
        self.ms_total += ms;
    }
}

/// Reusable-scratch diagnostics of [`AgentContacts`] (plan 62 §5 D3).
///
/// The solver keeps its grid map (`cells`) and the watched-pair list (`watch`)
/// between ticks; the cells of visited buckets and the `watch` capacity are
/// retained even when the next tick uses fewer, so a memory report has to show
/// both the active and the retained numbers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContactScratchStats {
    /// Grid buckets holding at least one agent after the last pass.
    pub active_cells: usize,
    /// Grid keys kept in the map (including buckets emptied by the next pass).
    pub stored_cells: usize,
    /// Sum of `capacity()` over the stored buckets (reserved `u32` slots).
    pub bucket_capacity: usize,
    /// Watched pairs of the last pass (`watch.len()`).
    pub watch_len: usize,
    /// `watch.capacity()` — retained between ticks.
    pub watch_capacity: usize,
    /// Number of agents in the largest connected component of the watched-pair
    /// graph (an agent with no watched neighbour counts as a component of 1).
    pub max_component: usize,
    /// Largest number of watched neighbours of one agent.
    pub max_neighbors: usize,
    /// Neighbour distribution: `neighbor_histogram[d]` is the number of agents
    /// with exactly `d` watched neighbours (`d = 0..=max_neighbors`).
    pub neighbor_histogram: Vec<usize>,
}

/// Timing counters for the current tick only. A later start can mean
/// parallel work in progress, not necessarily a parked worker.
#[derive(Default)]
pub(crate) struct SlowContacts {
    pub grid: dispatch::Times,
    pub solve: dispatch::Times,
    pub group_start: u64,
    pub group_edges: usize,
    pub group_probes: u64,
    pub groups: usize,
    pub started_later: usize,
}

/// Reusable scratch of the contact solver (one per world, no per-tick allocation
/// once warm).
#[derive(Default)]
pub struct AgentContacts {
    grid_times: dispatch::Times,
    solve_times: dispatch::Times,
    /// Final position changes by contact slot, valid only after group
    /// scatter with finite inputs. Empty selects the full comparison.
    corrected: Vec<u64>,
    workers: candidates::Workers,
    components: components::Components,
    /// Agent indices sorted by the logical identity `(id, generation, agent)`.
    order: Vec<u32>,
    /// Position of an agent index in [`Self::order`].
    rank: Vec<u32>,
    /// Per-agent "moved this tick" flag.
    moved: Vec<bool>,
    /// Per-agent requested displacement (`proposed - old`).
    disp: Vec<Vec3>,
    /// Pre-existing overlap of the agent at the start of the tick (max
    /// `MIN_SEPARATION - start distance` over its candidate pairs): the only
    /// correction allowed to move the agent behind its old position.
    allowance: Vec<f32>,
    /// Per-agent remaining correction allowance this tick: the requested motion plus
    /// [`Self::allowance`], capped at [`MAX_CORRECTION_M`].
    budget: Vec<f32>,
    /// Grid cell -> agent indices (in identity order) whose grown AABB covers it.
    cells: CellMap,
    /// Cells touched this pass, so the next pass can clear them without reallocating.
    used_cells: Vec<u64>,
    /// Complete small cell rectangles in slot order, or empty.
    rectangles: Vec<[i32; 4]>,
    /// Per-slot proposals from the parallel motion pass. Never a committed grid.
    next_rectangles: Vec<[i32; 4]>,
    previous_agents: Vec<usize>,
    changed_rectangles: Vec<u64>,
    /// Dedup stamps for candidate enumeration.
    stamp: Vec<u32>,
    /// Stamp epoch of the current pass (0 is never valid after the first use).
    stamp_epoch: u32,
    /// Per-agent "participates in a candidate pair" flag.
    in_pair: Vec<bool>,
    /// Candidate scratch of one agent.
    cand: Vec<u32>,
    /// Watched pairs (agent indices, ordered by identity rank) for the iterations.
    watch: Vec<(u32, u32)>,
    /// Conservative pair candidates of this tick (plan 62 §5 D3): pairs that are
    /// not close along their requested motion but whose proposals are within
    /// `MIN_SEPARATION + 2 * MAX_CORRECTION_M`. After the per-agent budgets are
    /// known they join [`Self::watch`] when those budgets can still bring the
    /// pair into contact.
    watch_extra: Vec<(u32, u32)>,
    /// Per-agent `old` and proposed positions are finite and in coordinate range.
    valid: Vec<bool>,
    /// Per-agent flag: the agent is handled by the exact fallback path.
    in_long: Vec<bool>,
    /// Agents of this tick resolved by the exact all-pairs fallback (identity order).
    long_agents: Vec<u32>,
}

impl AgentContacts {
    /// Creates an empty solver with reusable scratch.
    pub fn new() -> Self {
        Self::default()
    }

    // The grid depends only on the immutable spawn centres. Slot identity
    // initially equals rank. No candidate or correction is accepted here:
    // the first tick still validates identity, motion and every rectangle.
    pub(crate) fn with_spawns(
        positions: &[Vec3],
        spawn: impl FnOnce() -> Result<(), String>,
    ) -> Result<Self, String> {
        let mut contacts = Self::new();
        if (8192..=grid::MAX_CACHED).contains(&positions.len())
            && contacts.workers.allows_parallel_motion()
            && rayon::current_num_threads() >= 2
        {
            rayon::in_place_scope(|scope| {
                scope.spawn(|_| contacts.seed_grid(positions));
                spawn()
            })?;
        } else {
            spawn()?;
        }
        Ok(contacts)
    }

    fn seed_grid(&mut self, positions: &[Vec3]) {
        let _zone = gwe_profiler::zone!("contacts/seed_grid");
        let n = positions.len();
        if !positions.iter().copied().all(coord_ok) {
            return;
        }
        self.order.extend(0..n as u32);
        self.rank.extend(0..n as u32);
        self.valid.resize(n, true);
        self.in_long.resize(n, false);
        self.cells.prepare(n);
        self.rectangles.reserve(n);
        self.rebuild_grid(|i| positions[i], positions, &mut ContactReport::default(), true);
        // Keep the worker rows invalid until the first complete query.
        if self.rectangles.len() == n && self.workers.prepare_rows(n) {
            self.disp.resize(n, Vec3::ZERO);
            self.moved.resize(n, false);
            self.in_pair.resize(n, false);
            self.allowance.resize(n, 0.);
            self.budget.resize(n, 0.);
        }
    }

    /// Resolves the inter-character contacts of one tick.
    ///
    /// `agents` and `positions` are parallel slices: `positions[i]` holds the
    /// proposed capsule centre of `agents[i]` on entry and the corrected centre on
    /// exit (unchanged when no correction was applied). The physics world is only
    /// queried for static geometry (never mutated): the caller applies the changed
    /// positions through [`PhysicsWorld::translate_character`].
    pub fn resolve<P: PhysicsWorld + ?Sized>(
        &mut self,
        physics: &P,
        agents: &[ContactAgent],
        positions: &mut [Vec3],
    ) -> ContactReport {
        let mut report = self.collect_pairs(agents, positions);
        if !self.watch.is_empty() {
            self.serial_passes(physics, agents, positions, &mut report);
        }
        report
    }

    /// The game uses a shared, immutable physics scene during this phase.
    /// Other PhysicsWorld implementations retain their original bounds.
    pub(crate) fn resolve_game<P: PhysicsWorld + Sync>(
        &mut self,
        physics: &P,
        agents: &[ContactAgent],
        positions: &mut [Vec3],
    ) -> ContactReport {
        let mut report = self.collect_pairs(agents, positions);
        if !self.watch.is_empty()
            && !components::solve(self, physics, agents, positions, &mut report)
        {
            self.serial_passes(physics, agents, positions, &mut report);
        }
        report
    }

    pub(crate) fn batch_times(&self) -> [dispatch::Times; 2] {
        [self.grid_times, self.solve_times]
    }

    pub(crate) fn reset_dispatch(&mut self) {
        self.grid_times = None;
        self.solve_times = None;
    }

    pub(crate) fn record_slow_dispatch(&self) {
        for (sample, names) in [
            (self.grid_times, dispatch::batch_names!("mt/slow/grid")),
            (self.solve_times, dispatch::batch_names!("mt/slow/solve_groups")),
        ] {
            if let Some(values) = sample {
                for (name, value) in names.into_iter().zip(values) {
                    gwe_profiler::record_ns(name, value);
                }
            }
        }
    }

    pub(crate) fn corrected_slots(&self) -> &[u64] {
        &self.corrected
    }

    fn rebuild_grid(
        &mut self,
        origin: impl Fn(usize) -> Vec3,
        positions: &[Vec3],
        report: &mut ContactReport,
        cache: bool,
    ) {
        for key in self.used_cells.drain(..) {
            self.cells.bucket(key).clear();
        }
        self.rectangles.clear();
        let reach = GRID_REACH;
        let mut grid_entries: u64 = 0;
        for &i in &self.order {
            let idx = i as usize;
            if !self.valid[idx] {
                continue;
            }
            let old = origin(idx);
            let pa = positions[idx];
            let min_x = old.x.min(pa.x) - reach;
            let max_x = old.x.max(pa.x) + reach;
            let min_z = old.z.min(pa.z) - reach;
            let max_z = old.z.max(pa.z) + reach;
            let (cx0, cx1) = cell_range(min_x, max_x);
            let (cz0, cz1) = cell_range(min_z, max_z);
            // Plan 63/W2: the swept rectangle size is computed with checked
            // arithmetic before any double loop; a rectangle past the per-agent
            // cell budget (or past the tick budget) is resolved by the exact
            // fallback instead of enumerating cells.
            let cells = match cell_rect_count(cx0, cx1, cz0, cz1) {
                Some(c) if c <= MAX_CELLS_PER_AGENT => c,
                _ => {
                    self.in_long[idx] = true;
                    self.long_agents.push(i);
                    report.long_moves += 1;
                    continue;
                }
            };
            if grid_entries.saturating_add(cells) > MAX_GRID_ENTRIES {
                self.in_long[idx] = true;
                self.long_agents.push(i);
                report.long_moves += 1;
                continue;
            }
            grid_entries += cells;
            if cache && cells <= grid::MAX_RECT {
                self.rectangles.push([cx0, cx1, cz0, cz1]);
            }
            for cx in cx0..=cx1 {
                for cz in cz0..=cz1 {
                    let key = cell_key(cx, cz);
                    let bucket = self.cells.bucket(key);
                    if bucket.is_empty() {
                        self.used_cells.push(key);
                    }
                    bucket.push(i);
                }
            }
        }
        // A single oversized or long move invalidates the entire cache.
        if self.rectangles.len() != self.order.len() {
            self.rectangles.clear();
        }
    }

    fn serial_motion(&mut self, agents: &[ContactAgent], positions: &[Vec3], report: &mut ContactReport) {
        let n = agents.len();
        self.moved.clear();
        self.disp.clear();
        self.allowance.clear();
        self.budget.clear();
        self.in_pair.clear();
        self.valid.clear();
        self.in_long.clear();
        for i in 0..n {
            let a = &agents[i];
            let pa = positions[i];
            // Plan 63/W2: non-finite or out-of-range coordinates never index the
            // grid and never poison pair distances; they are counted, not dropped
            // silently.
            let ok = coord_ok(a.old) && coord_ok(pa);
            let d = if ok { pa - a.old } else { Vec3::ZERO };
            let moved = ok && d.x * d.x + d.y * d.y + d.z * d.z > MOVED_EPS * MOVED_EPS;
            self.valid.push(ok);
            self.in_long.push(false);
            self.moved.push(moved);
            self.disp.push(d);
            self.allowance.push(0.0);
            self.budget.push(0.0);
            self.in_pair.push(false);
            if moved {
                report.moved += 1;
            }
            if !ok {
                report.invalid_inputs += 1;
            }
        }
    }

    fn collect_pairs(&mut self, agents: &[ContactAgent], positions: &[Vec3]) -> ContactReport {
        self.collect_or_prime(agents, positions, false)
    }

    pub(crate) fn prime(&mut self, agents: &[ContactAgent], positions: &[Vec3]) {
        // The first live tick can append arrivals to the primed roster. Grow
        // dense scratch on the loading worker, including the second rectangle
        // buffer which is otherwise untouched by a stationary prime.
        let n = agents.len().min(positions.len());
        if (32_768..=grid::MAX_CACHED).contains(&n) {
            fn reserve<T>(v: &mut Vec<T>, target: usize) {
                v.reserve_exact(target.saturating_sub(v.len()));
            }
            let target = (n + grid::ARRIVAL_SLOTS).min(grid::MAX_CACHED);
            reserve(&mut self.previous_agents, target);
            reserve(&mut self.order, target);
            reserve(&mut self.rank, target);
            reserve(&mut self.valid, target);
            reserve(&mut self.in_long, target);
            reserve(&mut self.moved, target);
            reserve(&mut self.disp, target);
            reserve(&mut self.allowance, target);
            reserve(&mut self.budget, target);
            reserve(&mut self.in_pair, target);
            reserve(&mut self.rectangles, target);
            reserve(&mut self.stamp, target);
            if self.next_rectangles.is_empty()
                && self.next_rectangles.try_reserve_exact(target).is_ok()
            {
                self.next_rectangles.resize(target, [0; 4]);
                std::hint::black_box(&self.next_rectangles);
                self.next_rectangles.clear();
            }
        }
        self.collect_or_prime(agents, positions, true);
        self.reset_dispatch();
    }

    fn collect_or_prime(&mut self, agents: &[ContactAgent], positions: &[Vec3], prime: bool) -> ContactReport {
        let n = agents.len().min(positions.len());
        self.corrected.clear();
        self.components.reset_prefix();
        let mut report = ContactReport::default();
        #[cfg(test)]
        {
            self.workers.last_ranges = 0;
        }

        let motion = gwe_profiler::zone!("contacts/motion");
        // --- 1) motion flags and displacements (idle tick exits here) ------------------
        self.long_agents.clear();
        let prepared = self.prepare_large_motion(&agents[..n], positions);
        if let Some(moved) = prepared {
            report.moved = moved;
        } else {
            self.serial_motion(&agents[..n], positions, &mut report);
        }
        // An idle tick has nothing to resolve: no sort, no grid, no queries (~zero cost).
        if report.moved == 0 && !prime {
            self.watch.clear();
            self.watch_extra.clear();
            self.rectangles.clear();
            for key in self.used_cells.drain(..) {
                self.cells.bucket(key).clear();
            }
            return report;
        }

        drop(motion);
        if prepared.is_none() {
            let _order = gwe_profiler::zone!("contacts/order");
            // --- 1b) identity order: the result never depends on the request order ----------
            self.order.clear();
            self.order.extend(0..n as u32);
            self.order.sort_unstable_by_key(|&i| {
                let a = &agents[i as usize];
                (a.id, a.generation, a.agent)
            });
            self.rank.resize(n, 0);
            for (r, &i) in self.order.iter().enumerate() {
                self.rank[i as usize] = r as u32;
            }
        }
        let grid = gwe_profiler::zone!("contacts/grid");
        // --- 2) spatial grid over the grown combined bounds -----------------------------
        self.cells.prepare(n);
        if self.stamp.len() < n {
            self.stamp.resize(n, 0);
        }
        let reach = GRID_REACH;
        let cache = prepared.is_some() || self.can_cache_grid();
        if !cache || !self.patch_grid(&agents[..n], positions) {
            let _z = gwe_profiler::tracy_zone!("contacts/grid_rebuild");
            self.workers.clear_rows();
            self.rebuild_grid(|i| agents[i].old, positions, &mut report, cache);
        }

        // Plan 63/W2 + plan 79/C1: bound the exact fallback before mutating
        // anything. The long list checks every valid ordinary (S) agent
        // regardless of rank plus the long (L) agents of higher rank, so the
        // exact pass tests `L * S + L * (L - 1) / 2` pairs. Past the budget (or
        // on arithmetic overflow) the resolution is refused deterministically
        // with every position unchanged (`budget_rejected = 1`), never a
        // silently truncated list.
        self.watch.clear();
        self.watch_extra.clear();
        if self.long_agents.len() > MAX_LONG_AGENTS {
            report.budget_rejected = 1;
            return report;
        }
        let long_count = self.long_agents.len() as u64;
        // Long slots are a subset of valid slots, counted once by rebuild_grid.
        let short_count = n as u64 - report.invalid_inputs - long_count;
        match fallback_pair_budget(long_count, short_count) {
            Some(pairs) if pairs <= MAX_FALLBACK_PAIRS => {}
            _ => {
                report.budget_rejected = 1;
                return report;
            }
        }

        drop(grid);
        let pairs = gwe_profiler::zone!("contacts/candidates");
        // --- 3) candidate pairs in stable identity order ---------------------------------
        // Grid pairs (both agents have small swept rectangles).
        let blocks = candidates::parallel_grid(self, agents, positions, &mut report);
        let serial = if blocks.is_some() {
            &[][..]
        } else {
            self.order.as_slice()
        };
        for &i in serial {
            let idx = i as usize;
            if !self.valid[idx] || self.in_long[idx] {
                continue;
            }
            let a = &agents[idx];
            let pa = positions[idx];
            let min_x = a.old.x.min(pa.x) - reach;
            let max_x = a.old.x.max(pa.x) + reach;
            let min_z = a.old.z.min(pa.z) - reach;
            let max_z = a.old.z.max(pa.z) + reach;
            let (cx0, cx1) = cell_range(min_x, max_x);
            let (cz0, cz1) = cell_range(min_z, max_z);
            self.stamp_epoch = self.stamp_epoch.wrapping_add(1);
            if self.stamp_epoch == 0 {
                self.stamp.fill(0);
                self.stamp_epoch = 1;
            }
            let epoch = self.stamp_epoch;
            self.cand.clear();
            for cx in cx0..=cx1 {
                for cz in cz0..=cz1 {
                    let Some(bucket) = self.cells.get(&cell_key(cx, cz)) else {
                        continue;
                    };
                    for &j in bucket {
                        if j == i || self.rank[j as usize] <= self.rank[idx] {
                            continue;
                        }
                        let slot = &mut self.stamp[j as usize];
                        if *slot == epoch {
                            continue;
                        }
                        *slot = epoch;
                        self.cand.push(j);
                    }
                }
            }
            for k in 0..self.cand.len() {
                let j = self.cand[k];
                self.in_pair[i as usize] = true;
                self.in_pair[j as usize] = true;
                evaluate_pair(
                    i,
                    j,
                    agents,
                    positions,
                    &self.disp,
                    &mut self.allowance,
                    &mut self.watch,
                    &mut self.watch_extra,
                    &mut report,
                );
            }
        }
        // Exact pairs involving a long-move agent (plan 79/C1): each long agent
        // checks *every* valid ordinary agent regardless of identity rank and
        // the long agents of higher rank. The pair arguments are canonicalised
        // by identity rank, so the correction and the identity-hash normal
        // never depend on which side is long or on the input order.
        for &l in &self.long_agents {
            let li = l as usize;
            if !self.valid[li] {
                continue;
            }
            let lr = self.rank[li];
            for &j in &self.order {
                let jj = j as usize;
                if jj == li || !self.valid[jj] {
                    continue;
                }
                if self.in_long[jj] && self.rank[jj] <= lr {
                    continue;
                }
                let (i, k) = if lr < self.rank[jj] { (l, j) } else { (j, l) };
                self.in_pair[i as usize] = true;
                self.in_pair[k as usize] = true;
                evaluate_pair(
                    i,
                    k,
                    agents,
                    positions,
                    &self.disp,
                    &mut self.allowance,
                    &mut self.watch,
                    &mut self.watch_extra,
                    &mut report,
                );
            }
        }
        drop(pairs);
        let watch = gwe_profiler::zone!("contacts/watch");
        // Per-agent correction allowance: the motion requested this tick plus any
        // pre-existing overlap, capped at [`MAX_CORRECTION_M`]. A pair that was clear at
        // the start can therefore never push a side behind its old (wall-valid)
        // position; only separating a spawn / previous-tick overlap goes beyond it.
        // Parallel grid lanes finish this during reduction unless the long
        // sweep above can still raise a slot's allowance.
        if blocks.is_none() || !self.long_agents.is_empty() {
            fill_budgets(&self.disp, &self.allowance, &mut self.budget);
        }
        // Plan 62 §5 D3: a pair whose proposals are apart along its own motion can
        // still be pressed together by the projections of other pairs — each side
        // may be shifted by at most its remaining budget, so the pair is watched
        // when `distance(proposals) < MIN_SEPARATION + budget_i + budget_j`
        // (conservative: both sides pushed by their full budget). The filter uses
        // the real budgets, so an ordinary crowd keeps the previous watch list;
        // the appended pairs keep the identity order of `watch_extra`.
        if let Some(ranges @ 1..) = blocks {
            self.workers.append_extra(ranges, positions, &self.budget, &mut self.watch);
        }
        // Serial candidates (including long sweeps) follow the grid blocks.
        for pair in self.watch_extra.drain(..) {
            if can_close(pair, positions, &self.budget) {
                self.watch.push(pair);
            }
        }
        report.active = self.in_pair.iter().filter(|&&v| v).count() as u64;
        drop(watch);
        report
    }

    fn serial_passes<P: PhysicsWorld + ?Sized>(
        &mut self, physics: &P, agents: &[ContactAgent], positions: &mut [Vec3], report: &mut ContactReport,
    ) {
        let mut pass = Pass {
            watch: &self.watch,
            moved: &self.moved,
            disp: &self.disp,
            budget: &mut self.budget,
            probes: None,
            writes: &mut [],
        };
        let crossing = gwe_profiler::zone!("contacts/crossing");
        pass.crossing(physics, agents, positions, report);
        drop(crossing);
        let project = gwe_profiler::zone!("contacts/project");
        for iter in 0..MAX_ITERATIONS {
            let _z = gwe_profiler::tracy_zone!("contacts/iteration");
            report.iterations = iter + 1;
            if !pass.project(physics, agents, positions, report) {
                break;
            }
        }
        drop(project);
        let _residual = gwe_profiler::zone!("contacts/residual");
        pass.residual(positions, report);
    }

    /// Snapshot of the reusable scratch after the last [`Self::resolve`] (plan
    /// 62 §5 D3): active/retained grid cells, `watch` length and capacity, the
    /// largest watched-pair component and the neighbour distribution.
    pub fn scratch_stats(&self) -> ContactScratchStats {
        let mut stats = ContactScratchStats {
            watch_len: self.watch.len(),
            watch_capacity: self.watch.capacity(),
            ..ContactScratchStats::default()
        };
        for bucket in self.cells.values() {
            stats.stored_cells += 1;
            if !bucket.is_empty() {
                stats.active_cells += 1;
            }
            stats.bucket_capacity += bucket.capacity();
        }
        let n = self.moved.len();
        let mut degree = vec![0usize; n];
        let mut parent: Vec<usize> = (0..n).collect();
        fn find(parent: &mut [usize], mut node: usize) -> usize {
            while parent[node] != node {
                parent[node] = parent[parent[node]];
                node = parent[node];
            }
            node
        }
        for &(i, j) in &self.watch {
            let (a, b) = (i as usize, j as usize);
            if a >= n || b >= n {
                continue;
            }
            degree[a] += 1;
            degree[b] += 1;
            let (ra, rb) = (find(&mut parent, a), find(&mut parent, b));
            if ra != rb {
                parent[ra] = rb;
            }
        }
        let mut component = vec![0usize; n];
        for node in 0..n {
            let root = find(&mut parent, node);
            component[root] += 1;
            if component[root] > stats.max_component {
                stats.max_component = component[root];
            }
        }
        stats.max_neighbors = degree.iter().copied().max().unwrap_or(0);
        stats.neighbor_histogram = vec![0usize; stats.max_neighbors + 1];
        for count in degree {
            stats.neighbor_histogram[count] += 1;
        }
        stats
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ShiftCheck {
    Blocked,
    Unsupported,
    Clear,
}

// Only for a single solve on one immutable scene. Shape, support distance
// and filters are constant. The index is a hint, all bits must match.
#[derive(Default)]
struct ShiftProbes {
    // Two exact targets per set. Keep the same total storage as the
    // direct-mapped cache when two wall or support probes hash alike.
    entries: Vec<[Option<([u32; 3], ShiftCheck)>; 2]>,
    // Most lanes visit only a fraction of their sets. Invalidate all
    // old probes by clearing 128 bytes, then replace both ways on first use.
    valid: [u64; 16],
    hits: u64,
    shift: u32,
}

impl ShiftProbes {
    fn reset(&mut self, edges: usize) {
        // A large connected component cannot be split. Keep more of its
        // repeated queries across sweeps without clearing 32 KiB per small group.
        let sets: usize = if edges >= 512 { 1024 } else { 256 };
        self.shift = 32 - sets.ilog2();
        self.entries.resize(sets, [None; 2]);
        self.valid.fill(0);
        self.hits = 0;
    }

    fn get(&mut self, p: Vec3, query: impl FnOnce() -> ShiftCheck) -> ShiftCheck {
        let key = p.to_array().map(f32::to_bits);
        let hash = key[0] ^ key[1].rotate_left(11) ^ key[2].rotate_left(21);
        let slot = (hash.wrapping_mul(0x9e37_79b9) >> self.shift) as usize;
        let set = &mut self.entries[slot];
        let word = &mut self.valid[slot / 64];
        let bit = 1u64 << (slot % 64);
        if *word & bit == 0 {
            let result = query();
            *set = [Some((key, result)), None];
            *word |= bit;
            return result;
        }
        for way in 0..2 {
            if let Some((old, result)) = set[way] {
                if old == key {
                    self.hits += 1;
                    set.swap(0, way);
                    return result;
                }
            }
        }
        let result = query();
        set[1] = set[0];
        set[0] = Some((key, result));
        result
    }
}

/// Same pair operations for the serial solver and for each disjoint group.
/// The solver owns positions and allowances, the physics scene is read-only.
struct Pass<'a> {
    watch: &'a [(u32,u32)],
    moved: &'a [bool],
    disp: &'a [Vec3],
    budget: &'a mut [f32],
    probes: Option<&'a mut ShiftProbes>,
    // Local slots to scatter after the parallel solve. Serial passes
    // already update the destination arrays directly.
    writes: &'a mut [u64],
}

impl Pass<'_> {
    #[inline]
    fn record_correction(&mut self, slot: usize, report: &mut ContactReport) {
        report.corrections += 1;
        if !self.writes.is_empty() {
            self.writes[slot / 64] |= 1 << (slot % 64);
        }
    }

    fn crossing<P: PhysicsWorld + ?Sized>(
        &mut self, physics: &P, agents: &[ContactAgent], positions: &mut [Vec3], report: &mut ContactReport,
    ) {
        // --- 4) crossing pairs: stop both sides at first contact time ---------------------
        let watch_len = self.watch.len();
        for w in 0..watch_len {
            let (i, j) = self.watch[w];
            let (ii, jj) = (i as usize, j as usize);
            let (a_old, b_old) = (agents[ii].old, agents[jj].old);
            let da = self.disp[ii];
            let db = self.disp[jj];
            let Some(t_min) = crossing_minimum(a_old, da, b_old, db) else {
                continue;
            };
            // Earlier crossing pairs may already have changed these endpoints.
            let (a_new, b_new) = (positions[ii], positions[jj]);
            if capsule_distance_sq(a_new, b_new) < CROSSING_SQ
                && horizontal_dot(a_old, b_old, a_new, b_new) >= 0.0
            {
                continue; // Same-side overlap is handled by projection.
            }
            // First contact time `t_c` in `[0, t_min]` (bisection on the monotone branch).
            let mut lo = 0.0f32;
            let mut hi = t_min;
            for _ in 0..16 {
                let mid = 0.5 * (lo + hi);
                if capsule_distance_sq(a_old + da * mid, b_old + db * mid) >= SEPARATION_SQ {
                    lo = mid;
                } else {
                    hi = mid;
                }
            }
            let mut t_c = lo;
            // Respect the per-agent correction budget: retreating from `t` to the end
            // costs `(1 - t) * |d|` on each side.
            let ma = da.length();
            let mb = db.length();
            if ma > 0.0 && (1.0 - t_c) * ma > self.budget[ii] {
                t_c = 1.0 - self.budget[ii] / ma;
            }
            if mb > 0.0 && (1.0 - t_c) * mb > self.budget[jj] {
                t_c = t_c.max(1.0 - self.budget[jj] / mb);
            }
            let target_a = a_old + da * t_c;
            let target_b = b_old + db * t_c;
            let a_moves = self.moved[ii] && t_c < 1.0;
            let b_moves = self.moved[jj] && t_c < 1.0;
            if !a_moves && !b_moves {
                continue;
            }
            // Both sides stop at the same contact time; validate both against the walls
            // and for floor below the corrected position.
            let a_ok = !a_moves || self.check_shift(physics, target_a, report);
            let b_ok = !b_moves || self.check_shift(physics, target_b, report);
            if a_ok && b_ok {
                if a_moves {
                    self.budget[ii] -= (target_a - a_new).length();
                    positions[ii] = target_a;
                    self.record_correction(ii, report);
                }
                if b_moves {
                    self.budget[jj] -= (target_b - b_new).length();
                    positions[jj] = target_b;
                    self.record_correction(jj, report);
                }
                report.crossing += 1;
            }
        }
    }

    fn project<P: PhysicsWorld + ?Sized>(
        &mut self, physics: &P, agents: &[ContactAgent], positions: &mut [Vec3], report: &mut ContactReport,
    ) -> bool {
        let mut changed = false;
        for w in 0..self.watch.len() {
            let (i, j) = self.watch[w];
            let (ii, jj) = (i as usize, j as usize);
            let pa = positions[ii];
            let pb = positions[jj];
            let dx = pa.x - pb.x;
            let dz = pa.z - pb.z;
            let dh2 = dx * dx + dz * dz;
            // req_h never exceeds MIN_SEPARATION. CROSSING_SQ is the
            // first squared distance whose rounded sqrt reaches that
            // separation minus PENETRATION_EPS (see boundary tests).
            if dh2 >= CROSSING_SQ {
                continue;
            }
            let dy = ((pa.y - pb.y).abs() - 2.0 * AGENT_HALF_HEIGHT).max(0.0);
            if dy >= MIN_SEPARATION {
                continue;
            }
            // Horizontal separation required to reach the capsule distance target.
            let req_h = if dy == 0.0 {
                MIN_SEPARATION
            } else {
                (SEPARATION_SQ - dy * dy).sqrt()
            };
            let dist_h = dh2.sqrt();
            if dist_h >= req_h - PENETRATION_EPS {
                continue;
            }
            let pen = req_h - dist_h;
            let (nx, nz) = if dist_h > 1.0e-4 {
                (dx / dist_h, dz / dist_h)
            } else {
                coincident_normal(&agents[ii], &agents[jj])
            };
            let (wi, wj) = self.shares(ii, jj, nx, nz);
            if wi == 0.0 && wj == 0.0 {
                continue;
            }
            let share_i = pen * wi;
            let share_j = pen * wj;
            let mut rem = pen;
            let mut i_failed = false;
            if share_i > 0.0 {
                if self.try_shift(
                    physics,
                    positions,
                    ii,
                    nx * share_i,
                    nz * share_i,
                    report,
                ) {
                    rem -= share_i;
                    changed = true;
                } else {
                    i_failed = true;
                }
            }
            // `j` takes its own share plus whatever `i` could not shift: a
            // wall-blocked or over-budget side hands the rest over. A stationary
            // side never takes a shift (a queue or a wall is not pushed).
            if rem > 0.0 && self.moved[jj] {
                if self.try_shift(
                    physics,
                    positions,
                    jj,
                    -nx * rem,
                    -nz * rem,
                    report,
                ) {
                    changed = true;
                } else {
                    // `j` refused the whole amount: let it take at least its own
                    // share (a full-take shift can touch a wall the smaller one
                    // clears) ...
                    if share_i > 0.0
                        && share_j > 0.0
                        && share_j + PENETRATION_EPS < rem
                        && self.try_shift(
                            physics,
                            positions,
                            jj,
                            -nx * share_j,
                            -nz * share_j,
                            report,
                        )
                    {
                        rem -= share_j;
                        changed = true;
                    }
                    // ... and hand the refused part to `i`: a mover that yielded by
                    // identity priority may still take it when `j` is pinned
                    // against a wall (a stationary side holds its ground).
                    if rem > 0.0
                        && !i_failed
                        && self.moved[ii]
                        && self.try_shift(
                            physics,
                            positions,
                            ii,
                            nx * rem,
                            nz * rem,
                            report,
                        )
                    {
                        changed = true;
                    }
                }
            }
            // A wall can prevent separation along the pair normal. Retreat
            // along the incoming path only if that reduces penetration. Keep
            // the solved height, movement budget and static collision checks.
            // Only successful shifts change the distance used by both
            // retreat attempts and the final veto.
            // Most successful shifts already clear both the retreat
            // threshold and the smaller physical diameter.
            let solved_sq = capsule_distance_sq(positions[ii], positions[jj]);
            if solved_sq >= SEPARATION_SQ {
                continue;
            }
            let mut distance = solved_sq.sqrt();
            for (k, other) in [(ii, jj), (jj, ii)] {
                let current = positions[k];
                if distance >= MIN_SEPARATION - RESIDUAL_EPS {
                    break;
                }
                if !self.moved[k] || self.budget[k] <= 0.0 {
                    continue;
                }
                // A previous pair may have consumed part of the movement budget.
                // Keep the numerical slack out of the physical displacement.
                let remaining = self.budget[k] - BUDGET_EPS;
                if remaining > RESIDUAL_EPS && remaining < MIN_SEPARATION - distance {
                    let delta = current - positions[other];
                    let planar = (delta.x * delta.x + delta.z * delta.z).sqrt();
                    if planar > PENETRATION_EPS {
                        let scale = remaining / planar;
                        if self.try_shift(physics, positions, k, delta.x * scale, delta.z * scale, report) {
                            distance = capsule_distance(positions[ii], positions[jj]);
                            changed = true;
                            continue;
                        }
                    }
                }
                let mut target = agents[k].old;
                target.y = current.y;
                if capsule_distance(target, positions[other]) > distance + PENETRATION_EPS {
                    if self.try_shift(
                        physics, positions, k, target.x - current.x, target.z - current.z, report,
                    ) {
                        distance = capsule_distance(positions[ii], positions[jj]);
                        changed = true;
                    }
                }
            }
            // If projections exhausted the budget against a neighbour, veto
            // the step as a whole. A residual from a preceding tick must
            // not disable this guard and allow a deeper penetration.
            if distance < 2. * AGENT_RADIUS {
                let diameter = capsule_distance(agents[ii].old, agents[jj].old)
                    .min(2. * AGENT_RADIUS);
                if distance >= diameter {
                    continue;
                }
                let retreat = |k: usize| {
                    let mut target = agents[k].old;
                    // On steps the solved height belongs to the new XZ.
                    // Keeping it at the old XZ can sink the feet into the
                    // slope or shorten the vertical separation to a neighbour.
                    let rise = positions[k].y - target.y;
                    if !self.moved[k] || rise.abs() > 0.35 || positions[k] == target {
                        return None;
                    }
                    // A correction can spend the stride plus the collision
                    // skin even for an initially clear pair. Anything beyond
                    // that also paid down a pre-existing physical overlap.
                    // Do not undo such a push past the starting point.
                    let d = positions[k] - target;
                    let v = agents[k].proposed - target;
                    if d.x * v.x + d.z * v.z <= 0.
                        && (positions[k] - agents[k].proposed).length()
                            > v.length() + AGENT_OFFSET + BUDGET_EPS
                    {
                        return None;
                    }
                    if !has_support(physics, target) {
                        if rise == 0. || rise.abs() > 0.09 {
                            return None;
                        }
                        target.y = positions[k].y;
                        if !has_support(physics, target) {
                            return None;
                        }
                    }
                    // A correction by an earlier pair can push a mover
                    // backwards into a third capsule. The old position
                    // remains a candidate even past the original stride.
                    (positions[k] != target
                        && (target - agents[k].proposed).length() <= MAX_CORRECTION_M)
                        .then_some(target)
                };
                // The first unilateral retreat takes priority. Probe the
                // other floor only if the second mover might need to yield.
                let a = retreat(ii);
                let mut targets = [(ii, a), (jj, None)];
                if !a.is_some_and(|p| capsule_distance(p, positions[jj]) >= diameter) {
                    let Some(b) = retreat(jj) else { continue };
                    targets[1].1 = Some(b);
                    if capsule_distance(positions[ii], b) >= diameter {
                        targets[0].1 = None;
                    } else if !a.is_some_and(|p| capsule_distance(p, b) >= diameter) {
                        continue;
                    }
                }
                // A grazing edge can block the previous pose. In that case
                // shorten a small, nearly level stride along its original path.
                // Recheck the pair after both independently validated trials.
                let torso = AGENT_HALF_HEIGHT.min(0.46);
                let mut valid = true;
                for (k, target) in &mut targets {
                    let Some(v) = *target else { continue };
                    let start = agents[*k].old;
                    if (v.y - start.y).abs() > AGENT_HALF_HEIGHT - torso {
                        valid = false;
                        break;
                    }
                    if !physics.capsule_blocked(v, torso, AGENT_RADIUS) {
                        continue;
                    }
                    let step = agents[*k].proposed - start;
                    if step.length() > 0.1 || step.y.abs() > AGENT_OFFSET {
                        valid = false;
                        break;
                    }
                    *target = [0.125, 0.25, 0.5, 0.75].into_iter()
                        .map(|t| start + step * t)
                        .find(|&p| has_support(physics, p)
                            && !physics.capsule_blocked(p, torso, AGENT_RADIUS));
                    if target.is_none() {
                        valid = false;
                        break;
                    }
                }
                if valid && capsule_distance(
                    targets[0].1.unwrap_or(positions[ii]),
                    targets[1].1.unwrap_or(positions[jj]),
                ) >= diameter {
                    for (k, target) in targets {
                        if let Some(target) = target {
                            positions[k] = target;
                            self.budget[k] = 0.;
                            self.record_correction(k, report);
                            changed = true;
                        }
                    }
                }
            }
        }
        changed
    }

    fn residual(&self, positions: &[Vec3], report: &mut ContactReport) {
        Self::residual_pairs(self.watch.iter().copied(), positions, report);
    }

    fn residual_pairs(
        watch: impl Iterator<Item = (u32, u32)>,
        positions: &[Vec3],
        report: &mut ContactReport,
    ) {
        // --- 6) residual diagnostics -----------------------------------------------------
        for (i, j) in watch {
            let sq = capsule_distance_sq(positions[i as usize], positions[j as usize]);
            if sq < SEPARATION_SQ {
                let pen = MIN_SEPARATION - sq.sqrt();
                if pen > report.max_pen_after {
                    report.max_pen_after = pen;
                }
                if pen > RESIDUAL_EPS {
                    report.residual_pairs += 1;
                }
            }
        }
    }

    /// Correction shares `(w_i, w_j)` of a pair with contact normal `n` pointing from
    /// `j` to `i` (`i` has the smaller identity rank).
    fn shares(&self, i: usize, j: usize, nx: f32, nz: f32) -> (f32, f32) {
        let mi = self.moved[i];
        let mj = self.moved[j];
        if !mi && !mj {
            return (0.0, 0.0);
        }
        if mi && !mj {
            return (1.0, 0.0);
        }
        if mj && !mi {
            return (0.0, 1.0);
        }
        let vi = self.disp[i];
        let vj = self.disp[j];
        // Closing speed along the contact normal: `i` approaches `j` moving along `-n`,
        // `j` approaches `i` moving along `+n`.
        let ci = (-(vi.x * nx + vi.z * nz)).max(0.0);
        let cj = (vj.x * nx + vj.z * nz).max(0.0);
        let sum = ci + cj;
        if sum > 1.0e-6 {
            // Each side gives back at most the motion it asked for (see the per-agent
            // allowance): a head-on pair stops at the contact distance, a queue's
            // follower gives back its closing motion while its leader keeps walking.
            return (ci / sum, cj / sum);
        }
        // Converging without a closing-speed signal (e.g. already overlapping from a
        // previous tick): split evenly.
        (0.5, 0.5)
    }

    fn check_shift<P: PhysicsWorld + ?Sized>(
        &mut self,
        physics: &P,
        target: Vec3,
        report: &mut ContactReport,
    ) -> bool {
        report.wall_checks += 1;
        let query = || {
            if physics.capsule_blocked(target, AGENT_HALF_HEIGHT, AGENT_RADIUS) {
                ShiftCheck::Blocked
            } else if !has_support(physics, target) {
                ShiftCheck::Unsupported
            } else {
                ShiftCheck::Clear
            }
        };
        let result = match &mut self.probes {
            Some(probes) => probes.get(target, query),
            None => query(),
        };
        match result {
            ShiftCheck::Blocked => report.wall_rejected += 1,
            ShiftCheck::Unsupported => report.ground_rejected += 1,
            ShiftCheck::Clear => return true,
        }
        false
    }

    /// Applies one horizontal shift to agent `idx` if the remaining budget allows it
    /// and the shifted capsule does not overlap static geometry.
    fn try_shift<P: PhysicsWorld + ?Sized>(
        &mut self,
        physics: &P,
        positions: &mut [Vec3],
        idx: usize,
        dx: f32,
        dz: f32,
        report: &mut ContactReport,
    ) -> bool {
        let mag = (dx * dx + dz * dz).sqrt();
        if !(mag > 0.0) || !mag.is_finite() {
            return false;
        }
        if mag > self.budget[idx] + 1.0e-9 {
            return false;
        }
        let p = positions[idx];
        let target = Vec3::new(p.x + dx, p.y, p.z + dz);
        if !self.check_shift(physics, target, report) {
            return false;
        }
        positions[idx] = target;
        self.budget[idx] = (self.budget[idx] - mag).max(0.0);
        self.record_correction(idx, report);
        true
    }
}

/// True when an upright capsule centred at `target` still has floor below it
/// within the Fast snap distance: a positional correction may never push an agent
/// off a ledge or over a hole (its grounded state would drop next tick).
fn has_support<P: PhysicsWorld + ?Sized>(physics: &P, target: Vec3) -> bool {
    let hit = physics.cast_ray_world(
        target,
        Vec3::new(0.0, -1.0, 0.0),
        AGENT_HALF_HEIGHT + AGENT_RADIUS + SUPPORT_PROBE_SLACK,
    );
    hit.hit && hit.normal.y >= 0.7 && hit.distance >= AGENT_HALF_HEIGHT + AGENT_RADIUS - 0.02
}

/// Single-u64 grid cell key: `(cx, cz)` packed without collisions.
#[inline]
fn cell_key(cx: i32, cz: i32) -> u64 {
    ((cx as u32 as u64) << 32) | (cz as u32 as u64)
}

/// Minimal multiplicative hasher for the `u64` grid cell keys: the standard
/// SipHash dominates the grid cost at 10 000 agents, and the keys are dense
/// integers produced by this module, not attacker-controlled input.
#[derive(Default)]
struct CellHasher(u64);

impl Hasher for CellHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ b as u64).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = (self.0 ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
        self.0 ^= self.0 >> 32;
    }
}

/// Cell index range covered by `[min, max]` on one axis.
#[inline]
fn cell_range(min: f32, max: f32) -> (i32, i32) {
    (
        (min / GRID_CELL).floor() as i32,
        (max / GRID_CELL).floor() as i32,
    )
}

/// Coordinates accepted by the grid: finite and inside the cell-index range.
#[inline]
fn coord_ok(v: Vec3) -> bool {
    v.x.is_finite()
        && v.y.is_finite()
        && v.z.is_finite()
        && v.x.abs() <= MAX_COORD_M
        && v.y.abs() <= MAX_COORD_M
        && v.z.abs() <= MAX_COORD_M
}

/// Number of cells of the inclusive rectangle `[cx0..=cx1] × [cz0..=cz1]`,
/// computed in `i64`/`u64` with a checked product (plan 63/W2: never let the
/// rectangle area wrap or be enumerated before it is bounded).
#[inline]
fn cell_rect_count(cx0: i32, cx1: i32, cz0: i32, cz1: i32) -> Option<u64> {
    if cx1 < cx0 || cz1 < cz0 {
        return Some(0);
    }
    let nx = (i64::from(cx1) - i64::from(cx0) + 1) as u64;
    let nz = (i64::from(cz1) - i64::from(cz0) + 1) as u64;
    nx.checked_mul(nz)
}

/// Exact fallback pair count of `long` long-move agents against `short`
/// ordinary agents and against each other (`L * S + L * (L - 1) / 2`, plan
/// 79/C1), in checked arithmetic: an overflow returns `None` so the caller
/// refuses the tick instead of wrapping to a small budget.
#[inline]
fn fallback_pair_budget(long: u64, short: u64) -> Option<u64> {
    let cross = long.checked_mul(short)?;
    let pairs = long.saturating_sub(1);
    let inner = if long % 2 == 0 {
        (long / 2).checked_mul(pairs)?
    } else {
        long.checked_mul(pairs / 2)?
    };
    cross.checked_add(inner)
}

// Only reused for two exactly stationary endpoints. Pre-existing overlaps
// need the full rule for allowances and penetration statistics.
#[derive(Clone, Copy)]
enum PairResult {
    Clear,
    Watch,
    Extra,
    Overlap,
}

/// Tests one candidate pair exactly (vertical bounds, pre-existing overlap
/// allowance, swept collision report and watch list) — the shared pair rule of
/// the grid path and the long-move fallback (plan 63/W2).
#[allow(clippy::too_many_arguments)]
// Inline the shared rule into both grid loops. This keeps the source
// capsule and output slices live across the neighbours of a dense row.
#[inline(always)]
fn evaluate_pair(
    i: u32,
    j: u32,
    agents: &[ContactAgent],
    positions: &[Vec3],
    disp: &[Vec3],
    allowance: &mut [f32],
    watch: &mut Vec<(u32, u32)>,
    watch_extra: &mut Vec<(u32, u32)>,
    report: &mut ContactReport,
) -> PairResult {
    let idx = i as usize;
    let jj = j as usize;
    report.candidates += 1;
    let distances = pair_distances(idx, jj, agents, positions, disp);
    if let PairDistances::SweptSquared(start_sq, min_sq) = distances {
        if start_sq < SEPARATION_SQ {
            let need = MIN_SEPARATION - start_sq.sqrt();
            if need > allowance[idx] {
                allowance[idx] = need;
            }
            if need > allowance[jj] {
                allowance[jj] = need;
            }
        }
        if min_sq < SEPARATION_SQ {
            report.colliding += 1;
            let pen = MIN_SEPARATION - min_sq.sqrt();
            if pen > report.max_pen_before {
                report.max_pen_before = pen;
            }
        }
        if min_sq < WATCH_SQ {
            watch.push((i, j));
            return if start_sq < SEPARATION_SQ {
                PairResult::Overlap
            } else {
                PairResult::Watch
            };
        }
    } else if matches!(distances, PairDistances::Clear) {
        return PairResult::Clear;
    }
    if capsule_distance_sq(positions[idx], positions[jj]) < EXTRA_SQ {
        // D3: two independent corrections can bring a clear pair into contact.
        // Recheck after merging the actual per-agent allowances of both sides.
        watch_extra.push((i, j));
        PairResult::Extra
    } else {
        PairResult::Clear
    }
}

fn fill_budgets(disp: &[Vec3], allowance: &[f32], budget: &mut [f32]) {
    for ((d, &extra), dst) in disp.iter().zip(allowance).zip(budget) {
        *dst = (d.length() + extra + BUDGET_EPS).min(MAX_CORRECTION_M);
    }
}

#[inline]
fn can_close((i, j): (u32, u32), positions: &[Vec3], budget: &[f32]) -> bool {
    let (a, b) = (i as usize, j as usize);
    let reach = MIN_SEPARATION + budget[a] + budget[b];
    capsule_distance(positions[a], positions[b]) < reach
}

// These f32 squares are exactly the first inputs whose rounded
// square root reaches the corresponding threshold (checked below). Keep
// variable budgets and time-of-impact ties in distance space.
const CROSSING_LIMIT: f32 = MIN_SEPARATION - PENETRATION_EPS;
const CROSSING_SQ: f32 = CROSSING_LIMIT * CROSSING_LIMIT;
const SEPARATION_SQ: f32 = MIN_SEPARATION * MIN_SEPARATION;
const WATCH_SQ: f32 = (MIN_SEPARATION + MAX_CORRECTION_M) * (MIN_SEPARATION + MAX_CORRECTION_M);
const EXTRA_REACH: f32 = MIN_SEPARATION + 2.0 * MAX_CORRECTION_M;
const EXTRA_SQ: f32 = EXTRA_REACH * EXTRA_REACH;

enum PairDistances {
    Clear,
    // Outside the swept watch radius. The D3 endpoint test still applies.
    EndOnly,
    SweptSquared(f32, f32),
}

/// Pure geometry query. Different floors still count as broad-phase pairs.
#[inline]
fn pair_distances(
    idx: usize,
    jj: usize,
    agents: &[ContactAgent],
    positions: &[Vec3],
    disp: &[Vec3],
) -> PairDistances {
    let a = &agents[idx];
    let b = &agents[jj];
    // Two short horizontal moves cannot close the gap between the D3
    // radius and the smaller swept watch radius (0.75 m). Even at the
    // coordinate limit, rounding old + disp*t adds at most 1/32 m per
    // axis. Each endpoint stays within 0.16 m per axis of its proposal,
    // so the two centres together can close less than 0.46 m. Leave
    // another millimetre at D3 for the squared-distance comparison.
    const _: () = assert!(MAX_COORD_M <= 1.0e6 && MAX_CORRECTION_M >= 0.5);
    const FAR: f32 = MIN_SEPARATION + 2.0 * MAX_CORRECTION_M + 0.001;
    let a_new = positions[idx];
    let b_new = positions[jj];
    let da = disp[idx];
    let db = disp[jj];
    let dx = a_new.x - b_new.x;
    let dz = a_new.z - b_new.z;
    let horizontal = dx * dx + dz * dz;
    // For the common shorter walk each endpoint moves at most
    // 0.0625 + 1/32 per axis, including rounding at the coordinate limit.
    // 2 * sqrt(2) * 0.09375 < 0.27. Keep the vertical test below and
    // the exact D3 test below, including its original strict threshold.
    const OUTER: f32 = MIN_SEPARATION + MAX_CORRECTION_M + 0.27;
    // Dense neighbours need the exact sweep regardless of step size.
    let end_only = if horizontal >= OUTER * OUTER {
        // A single threshold suffices for both decisions. All four
        // comparisons are independent and inputs have passed validation.
        let far = horizontal >= FAR * FAR;
        let limit = if far { 0.125 } else { 0.0625 };
        let short = (da.x.abs() <= limit) & (da.z.abs() <= limit)
            & (db.x.abs() <= limit) & (db.z.abs() <= limit);
        if far && short {
            return PairDistances::Clear;
        }
        short
    } else {
        false
    };
    let a_old = a.old;
    // Vertical bounds of the capsule volume (`old ∪ proposed`), grown by the
    // radius: a pair of different floors never interacts.
    let a_lo = a_old.y.min(a_new.y) - (AGENT_HALF_HEIGHT + AGENT_RADIUS);
    let a_hi = a_old.y.max(a_new.y) + (AGENT_HALF_HEIGHT + AGENT_RADIUS);
    let b_lo = b.old.y.min(b_new.y) - (AGENT_HALF_HEIGHT + AGENT_RADIUS);
    let b_hi = b.old.y.max(b_new.y) + (AGENT_HALF_HEIGHT + AGENT_RADIUS);
    if a_hi < b_lo || b_hi < a_lo {
        return PairDistances::Clear;
    }
    if end_only {
        return PairDistances::EndOnly;
    }
    let start_sq = capsule_distance_sq(a_old, b.old);
    // The start distance is already known. Avoid testing it twice and
    // evaluating clamped endpoints a second time during candidate search.
    if da == Vec3::ZERO && db == Vec3::ZERO {
        return PairDistances::SweptSquared(start_sq, start_sq);
    }
    let end_sq = capsule_distance_sq(a_old + da, b.old + db);
    let mut min_sq = start_sq.min(end_sq);
    if let Some(t) = interior_time(a_old, da, b.old, db) {
        min_sq = min_sq.min(capsule_distance_sq(a_old + da * t, b.old + db * t));
    }
    PairDistances::SweptSquared(start_sq, min_sq)
}

/// Distance between the volumes of two upright capsules at `a` and `b`.
#[inline]
pub fn capsule_distance(a: Vec3, b: Vec3) -> f32 {
    capsule_distance_sq(a, b).sqrt()
}

#[inline]
fn capsule_distance_sq(a: Vec3, b: Vec3) -> f32 {
    let dx = a.x - b.x;
    let dz = a.z - b.z;
    let dh2 = dx * dx + dz * dz;
    let dy = ((a.y - b.y).abs() - 2.0 * AGENT_HALF_HEIGHT).max(0.0);
    dh2 + dy * dy
}

/// Horizontal dot product of the relative positions of `a` and `b` before and after.
#[inline]
fn horizontal_dot(a0: Vec3, b0: Vec3, a1: Vec3, b1: Vec3) -> f32 {
    (a0.x - b0.x) * (a1.x - b1.x) + (a0.z - b0.z) * (a1.z - b1.z)
}

// Keep the original three-sample rule. The horizontal candidate takes
// the third slot even when clamped to an endpoint. Only when horizontal
// speed is negligible can the vertical candidate occupy that slot.
#[inline]
fn interior_time(a0: Vec3, da: Vec3, b0: Vec3, db: Vec3) -> Option<f32> {
    let q0x = a0.x - b0.x;
    let q0z = a0.z - b0.z;
    let q0y = a0.y - b0.y;
    let vx = da.x - db.x;
    let vz = da.z - db.z;
    let vy = da.y - db.y;
    let vv = vx * vx + vz * vz;
    let t = if vv > 1.0e-12 {
        -(q0x * vx + q0z * vz) / vv
    } else if vy.abs() > 1.0e-6 {
        -(q0y / vy)
    } else {
        return None;
    };
    (t > 0.0 && t < 1.0).then_some(t)
}

// The crossing pass only needs a later minimum below the penetration
// threshold. Initial overlaps go straight to projection. Compare rounded
// distances only for two actual hits, keeping endpoint priority on ties.
#[inline]
fn crossing_minimum(a: Vec3, da: Vec3, b: Vec3, db: Vec3) -> Option<f32> {
    if capsule_distance_sq(a, b) < CROSSING_SQ {
        return None;
    }
    let end = capsule_distance_sq(a + da, b + db);
    if let Some(t) = interior_time(a, da, b, db) {
        let middle = capsule_distance_sq(a + da * t, b + db * t);
        if middle < CROSSING_SQ && (end >= CROSSING_SQ || middle.sqrt() < end.sqrt()) {
            return Some(t);
        }
    }
    (end < CROSSING_SQ).then_some(1.0)
}

/// Minimum capsule distance along the linear motion `a0 -> a0 + da`,
/// `b0 -> b0 + db` for `t` in `[0, 1]`, and the time it occurs.
///
/// Test both endpoints and the interior sample chosen by `interior_time`.
pub fn swept_min_distance(a0: Vec3, da: Vec3, b0: Vec3, db: Vec3) -> (f32, f32) {
    let mut best_d = f32::MAX;
    let mut best_t = 0.0;
    for t in [0.0, 1.0].into_iter().chain(interior_time(a0, da, b0, db)) {
        let d = capsule_distance(a0 + da * t, b0 + db * t);
        if d < best_d {
            best_d = d;
            best_t = t;
        }
    }
    (best_d, best_t)
}

/// Deterministic unit XZ separation direction for two capsules at the same centre,
/// derived from the ordered identity pair `(i, j)` (`i` has the smaller rank).
fn coincident_normal(i: &ContactAgent, j: &ContactAgent) -> (f32, f32) {
    let mut h = ((i.id as u64) << 32) ^ (i.generation as u64);
    h = splitmix64(
        h ^ ((j.id as u64).rotate_left(17))
            ^ ((j.generation as u64).rotate_left(49))
            ^ 0x9E37_79B9_7F4A_7C15,
    );
    let u = ((h >> 40) as u32 as f32) / (1u32 << 24) as f32;
    let angle = u * std::f32::consts::TAU;
    let (s, c) = angle.sin_cos();
    (c, s)
}

/// SplitMix64 finaliser.
#[inline]
fn splitmix64(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn p115_residual_depth_counts_ticks_separately_from_pairs() {
        let mut totals = ContactTotals::default();
        for (pairs, depth) in [(0, 0.), (3, 0.005), (1, 0.05), (2, 0.051)] {
            totals.add(&ContactReport {
                residual_pairs: pairs, max_pen_after: depth, ..Default::default()
            }, 0.);
        }
        assert_eq!((totals.residual_pairs, totals.residual_ticks, totals.deep_ticks), (6, 3, 1));
    }

    fn agent(i: usize, id: u32, old: Vec3, proposed: Vec3) -> ContactAgent {
        ContactAgent {
            agent: i,
            id,
            generation: 1,
            character: CharacterId(id),
            old,
            proposed,
        }
    }

    #[test]
    fn seeded_cells_match_a_fresh_solver_after_edits_and_rebuilds() {
        let physics = gwe_physics_rapier::RapierPhysicsWorld::new();
        let spawns: Vec<_> = (0..32_768)
            .map(|i| Vec3::new((i % 256) as f32 * 1.1, 1., (i / 256) as f32 * 1.1))
            .collect();
        let mut seeded = AgentContacts::new();
        seeded.seed_grid(&spawns);
        assert_eq!(seeded.rectangles.len(), spawns.len());
        let mut rows: Vec<_> = spawns.iter().enumerate()
            .map(|(i, &p)| agent(i, i as u32, p, p + Vec3::X * 0.01))
            .collect();
        for change in 0..5 {
            match change {
                0 => rows[1].proposed = rows[0].old,
                1 => rows[257].old.z += 3.,
                2 => rows.swap(0, 257),
                3 => rows.truncate(8192),
                _ => rows.iter_mut().for_each(|a| a.proposed.x += 2.),
            }
            let mut actual: Vec<_> = rows.iter().map(|a| a.proposed).collect();
            let mut expected = actual.clone();
            let reference = AgentContacts::new().resolve_game(&physics, &rows, &mut expected);
            assert_eq!(seeded.resolve_game(&physics, &rows, &mut actual), reference);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn invalid_spawn_does_not_publish_a_partial_grid() {
        let mut seeded = AgentContacts::new();
        seeded.seed_grid(&[Vec3::ZERO, Vec3::splat(f32::NAN)]);
        assert!(seeded.rectangles.is_empty());
        assert!(seeded.used_cells.is_empty());
    }

    #[test]
    fn two_movers_can_cancel_a_joint_penetration_after_spending_their_budget() {
        use gwe_physics::{BodyDesc, ColliderShape};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let mut world = RapierPhysicsWorld::new();
        world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(2., 0.5, 2.))
            .at(Vec3::new(0., -0.5, 0.))).unwrap();
        world.step(1. / 60.);
        let at = |x| Vec3::new(x, 0.92, 0.);
        let agents = [agent(0, 0, at(-0.4), at(-0.2)), agent(1, 1, at(0.4), at(0.2))];
        let mut positions = [at(-0.2), at(0.2)];
        let mut report = ContactReport::default();
        let mut pass = Pass {
            watch: &[(0, 1)], moved: &[true, true],
            disp: &[at(0.2) - at(0.), at(-0.2) - at(0.)],
            budget: &mut [0., 0.], probes: None, writes: &mut [],
        };
        assert!(pass.project(&world, &agents, &mut positions, &mut report));
        assert_eq!(positions, [at(-0.4), at(0.4)]);

        // A preceding pair pushed the mover back into its neighbour.
        let mut pushed = agents;
        pushed[0].proposed = at(-0.45);
        positions = [at(-0.385), at(0.31)];
        pushed[1].old = at(0.31);
        pushed[1].proposed = at(0.31);
        assert!(pass.project(&world, &pushed, &mut positions, &mut report));
        assert_eq!(positions, [at(-0.4), at(0.31)]);

        // A descent onto an occupied step must restore the previous support.
        let mut down = agents;
        down[0].proposed.y -= 0.125;
        positions = [down[0].proposed, down[1].proposed];
        assert!(pass.project(&world, &down, &mut positions, &mut report));
        assert_eq!(positions, [at(-0.4), at(0.4)]);

        // An existing 10 mm overlap must not grow to 300 mm.
        let mut touching = agents;
        touching[0].old = at(-0.345);
        touching[1].old = at(0.345);
        positions = [at(-0.2), at(0.2)];
        assert!(pass.project(&world, &touching, &mut positions, &mut report));
        assert_eq!(positions, [at(-0.345), at(0.345)]);

        // A 32 cm step onto an occupied landing must be cancelled in Y too.
        let mut ascending = agents;
        ascending[0].proposed.y += 0.32;
        positions = [ascending[0].proposed, ascending[1].proposed];
        assert!(pass.project(&world, &ascending, &mut positions, &mut report));
        assert_eq!(positions, [at(-0.4), at(0.4)]);

        // Factory 6222 descends 33 mm per stride. Return to the supported
        // original position even when the height change exceeds the skin.
        let mut descending = agents;
        descending[0].old.y += 0.033;
        positions = [at(-0.2), at(0.2)];
        assert!(pass.project(&world, &descending, &mut positions, &mut report));
        assert_eq!(positions, [descending[0].old, at(0.4)]);

        // Never reinterpret a fall outside the torso envelope as a step.
        descending[0].old.y += 0.25;
        positions = [at(-0.2), at(0.2)];
        assert!(!pass.project(&world, &descending, &mut positions, &mut report));
        assert_eq!(positions, [at(-0.2), at(0.2)]);

        // The old position grazes a wall and the full stride hits the
        // stationary neighbour. Only the shortened stride clears both.
        world.add_body(&BodyDesc::static_body(ColliderShape::cuboid(0.1, 1., 1.))
            .at(Vec3::new(-0.84, 0.9, 0.))).unwrap();
        world.step(1. / 60.);
        let corner = [agent(0, 0, at(-0.4), at(-0.34)), agent(1, 1, at(0.33), at(0.33))];
        positions = [at(-0.34), at(0.33)];
        pass.moved = &[true, false];
        assert!(world.capsule_blocked(at(-0.4), 0.46, AGENT_RADIUS));
        assert!(pass.project(&world, &corner, &mut positions, &mut report));
        assert!(!world.capsule_blocked(positions[0], 0.46, AGENT_RADIUS));
        assert!(capsule_distance(positions[0], positions[1]) >= 2. * AGENT_RADIUS);
        assert_eq!(positions[1], at(0.33));
    }

    #[test]
    fn shift_probes_verify_all_coordinates_and_expire_between_solves() {
        let mut probes = ShiftProbes::default();
        probes.reset(511);
        let p = Vec3::new(1.0, 0.92, 3.0);
        // Same mixed hash as p, but different bits in two coordinates.
        let q = Vec3::new(
            f32::from_bits(p.x.to_bits() ^ 1 << 11),
            f32::from_bits(p.y.to_bits() ^ 1),
            p.z,
        );
        assert_ne!(p, q);
        assert_eq!(probes.get(p, || ShiftCheck::Clear), ShiftCheck::Clear);
        assert_eq!(probes.get(p, || panic!("exact repeat")), ShiftCheck::Clear);
        assert_eq!(probes.get(q, || ShiftCheck::Blocked), ShiftCheck::Blocked);
        assert_eq!(probes.get(q, || panic!("wall repeat")), ShiftCheck::Blocked);
        assert_eq!(probes.get(p, || panic!("conflicting repeat")), ShiftCheck::Clear);
        let r = Vec3::new(
            f32::from_bits(p.x.to_bits() ^ 2 << 11),
            f32::from_bits(p.y.to_bits() ^ 2),
            p.z,
        );
        // p was touched last, so this third colliding key must evict q.
        assert_eq!(probes.get(r, || ShiftCheck::Unsupported), ShiftCheck::Unsupported);
        assert_eq!(probes.get(p, || panic!("recent repeat")), ShiftCheck::Clear);
        assert_eq!(probes.get(q, || ShiftCheck::Blocked), ShiftCheck::Blocked);
        assert_eq!(probes.hits, 4);
        // Both ways must expire, even when reusing an identical set index.
        for edges in [1, 512, 512, 1, 1] {
            probes.reset(edges);
            assert_eq!(probes.get(p, || ShiftCheck::Blocked), ShiftCheck::Blocked);
            assert_eq!(probes.get(q, || ShiftCheck::Clear), ShiftCheck::Clear);
            assert_eq!(probes.hits, 0);
            assert_eq!(probes.get(p, || panic!("lost first way")), ShiftCheck::Blocked);
        }
        // Same position after a world edit may have lost its floor.
        probes.reset(512);
        assert_eq!(probes.entries.len(), 1024);
        assert_eq!(probes.hits, 0);
        assert_eq!(probes.get(p, || ShiftCheck::Unsupported), ShiftCheck::Unsupported);
        assert_eq!(probes.get(p, || panic!("floor repeat")), ShiftCheck::Unsupported);
        probes.reset(1);
        assert_eq!(probes.entries.len(), 256);
        assert_eq!(probes.get(p, || ShiftCheck::Clear), ShiftCheck::Clear);
    }

    #[test]
    fn squared_pair_thresholds_preserve_strict_rounded_distance_tests() {
        assert_eq!(SEPARATION_SQ.sqrt(), MIN_SEPARATION);
        for (limit, square) in [
            (CROSSING_LIMIT, CROSSING_SQ),
            (MIN_SEPARATION, SEPARATION_SQ),
            (MIN_SEPARATION + MAX_CORRECTION_M, WATCH_SQ),
            (MIN_SEPARATION + 2.0 * MAX_CORRECTION_M, EXTRA_SQ),
        ] {
            // Monotonicity then covers every finite nonnegative distance.
            assert!(f32::from_bits(square.to_bits() - 1).sqrt() < limit);
            assert!(square.sqrt() >= limit);
        }
    }

    #[test]
    fn short_sweep_cull_preserves_the_watch_shell_and_long_crossings() {
        let reach = MIN_SEPARATION + 2.0 * MAX_CORRECTION_M;
        let mut culled = 0;
        let mut end_only = 0;
        for x in [0., -1024., MAX_COORD_M - 10.] {
            for gap in [0., 0.72, 1.47, 1.7399, 1.74, 1.78, 2., reach - 0.0001, reach, reach + 0.002, 2.5, 5.] {
                for step in [0., 0.0625, -0.0625, 0.06251, 0.125, -0.125, 0.126, 3.] {
                    let end = [Vec3::new(x, 0., 1.), Vec3::new(x + gap, 0., 1.)];
                    let delta = Vec3::new(step, 0., step.min(0.125));
                    let old = [end[0] + delta, end[1] - delta];
                    let agents = [agent(0, 0, old[0], end[0]), agent(1, 1, old[1], end[1])];
                    let disp = [end[0] - old[0], end[1] - old[1]];
                    let (minimum, _) = swept_min_distance(old[0], disp[0], old[1], disp[1]);
                    match pair_distances(0, 1, &agents, &end, &disp) {
                        PairDistances::EndOnly => {
                            assert!(minimum >= MIN_SEPARATION + MAX_CORRECTION_M);
                            let mut extra = Vec::new();
                            let mut watch = Vec::new();
                            let mut report = ContactReport::default();
                            evaluate_pair(0, 1, &agents, &end, &disp, &mut [0.; 2],
                                &mut watch, &mut extra, &mut report);
                            assert_eq!(report.candidates, 1);
                            assert_eq!(report.colliding, 0);
                            assert!(watch.is_empty());
                            assert_eq!(extra.len(), usize::from(capsule_distance(end[0], end[1]) < reach));
                            end_only += 1;
                        }
                        PairDistances::Clear => {
                            assert!(minimum >= MIN_SEPARATION + MAX_CORRECTION_M);
                            assert!(capsule_distance(end[0], end[1]) >= reach);
                            culled += 1;
                        }
                        PairDistances::SweptSquared(start, swept) => {
                            let (start, swept) = (start.sqrt(), swept.sqrt());
                            assert_eq!(start, capsule_distance(old[0], old[1]));
                            assert_eq!(swept, minimum);
                        }
                    }
                }
            }
        }
        assert!(culled > 0 && end_only > 0);
    }

    #[test]
    fn capsule_distance_uses_vertical_gap() {
        let a = Vec3::new(0.0, 0.9, 0.0);
        let b = Vec3::new(0.5, 0.9, 0.0);
        assert!((capsule_distance(a, b) - 0.5).abs() < 1e-6);
        // Same XZ on a floor 3 m higher: vertical gap 3.0 - 1.1 = 1.9 m.
        let c = Vec3::new(0.0, 3.9, 0.0);
        assert!((capsule_distance(a, c) - 1.9).abs() < 1e-6);
    }

    #[test]
    fn crossing_filter_matches_rounded_sweep_in_dense_and_crossing_pairs() {
        for x in [0., 0.4, CROSSING_LIMIT, MIN_SEPARATION, 1., 1.5, 2.] {
            for y in [0., 1.1, 1.6, 3.] {
                for vx in [-1., 0., 0.125, 0.5, 1., 2., 4.] {
                    for vy in [0., 0.5, 3.] {
                        let a = Vec3::ZERO;
                        let b = Vec3::new(x, y, 0.);
                        let da = Vec3::new(vx, vy, 0.);
                        let db = -da;
                        let (d, t) = swept_min_distance(a, da, b, db);
                        let hit = t != 0. && d < CROSSING_LIMIT
                            && capsule_distance(a, b) >= CROSSING_LIMIT;
                        assert_eq!(crossing_minimum(a, da, b, db), hit.then_some(t));
                    }
                }
            }
        }
    }

    #[test]
    fn sweep_keeps_endpoint_ties_and_vertical_fallback() {
        let start = Vec3::new(0.0, 3.0, 0.0);
        let down = Vec3::new(0.0, -6.0, 0.0);
        let zero = Vec3::ZERO;
        assert_eq!(swept_min_distance(start, down, zero, zero), (0.0, 0.5));
        assert_eq!(swept_min_distance(zero, zero, zero, zero), (0.0, 0.0));
        // Horizontal motion selected a clamped endpoint. It must not
        // silently turn into a different vertical sweep.
        let moving = Vec3::new(1.0, -6.0, 0.0);
        assert_eq!(swept_min_distance(start, moving, zero, zero),
                   (capsule_distance(start, zero), 0.0));
    }

    #[test]
    fn swept_min_finds_head_on_contact() {
        let a0 = Vec3::new(0.0, 0.9, 0.0);
        let b0 = Vec3::new(0.78, 0.9, 0.0);
        let (d, t) = swept_min_distance(
            a0,
            Vec3::new(0.05, 0.0, 0.0),
            b0,
            Vec3::new(-0.05, 0.0, 0.0),
        );
        assert!((d - 0.68).abs() < 1e-5);
        assert!((t - 1.0).abs() < 1e-6);
        // High-speed exchange: the closest approach is in the middle of the step.
        let (d, t) = swept_min_distance(
            a0,
            Vec3::new(0.5, 0.0, 0.0),
            b0,
            Vec3::new(-0.5, 0.0, 0.0),
        );
        assert!(d.abs() < 1e-5);
        assert!((t - 0.78).abs() < 1e-4);
    }

    #[test]
    fn coincident_normal_is_deterministic_and_unit() {
        let a = agent(0, 3, Vec3::ZERO, Vec3::ZERO);
        let b = agent(1, 7, Vec3::ZERO, Vec3::ZERO);
        let (x, z) = coincident_normal(&a, &b);
        assert!((x * x + z * z - 1.0).abs() < 1e-5);
        let (x2, z2) = coincident_normal(&a, &b);
        assert_eq!((x, z), (x2, z2));
        // Identity order matters: the direction is tied to the ordered pair.
        let (xr, zr) = coincident_normal(&b, &a);
        assert!((xr * xr + zr * zr - 1.0).abs() < 1e-5);
    }
    #[test]
    fn fallback_pair_budget_is_exact_and_checked() {
        assert_eq!(fallback_pair_budget(0, 0), Some(0));
        assert_eq!(fallback_pair_budget(0, 10), Some(0), "no long agents: no fallback pairs");
        assert_eq!(fallback_pair_budget(1, 0), Some(0));
        assert_eq!(fallback_pair_budget(2, 3), Some(2 * 3 + 1));
        assert_eq!(fallback_pair_budget(128, 0), Some(128 * 127 / 2));
        assert_eq!(fallback_pair_budget(128, 31_186), Some(3_999_936));
        assert_eq!(fallback_pair_budget(128, 31_187), Some(4_000_064));
        assert_eq!(fallback_pair_budget(u64::MAX, 1), None, "overflow is refused");
        assert_eq!(fallback_pair_budget(u64::MAX, 0), None, "overflow is refused");
        assert_eq!(fallback_pair_budget(2, u64::MAX), None, "overflow is refused");
    }
}
