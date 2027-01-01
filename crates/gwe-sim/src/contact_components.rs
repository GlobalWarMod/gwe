//! MT3.2-3. A worker owns disjoint mutable components of the final watch
//! list. Read-only neighbours can have local copies in several groups.
//! Disjoint writers can advance through all projection sweeps independently.
//! No mutable physics state leaves the owner.
use super::*;
use rayon::prelude::*;

const MAX_GROUPS: usize = 96;
const _: () = assert!(MAX_GROUPS <= u128::BITS as usize);
const MAX_VERTICES: usize = super::grid::MAX_CACHED;
// Bound two full lanes on local copies of shared anchors.
const MAX_LOCAL_SLOTS: usize = 2 * MAX_VERTICES;
const MAX_EDGES: usize = 262_144;

#[derive(Default)]
struct Group {
    timing: dispatch::Sample,
    slots: Vec<usize>,
    agents: Vec<ContactAgent>,
    moved: Vec<bool>,
    disp: Vec<Vec3>,
    budget: Vec<f32>,
    positions: Vec<Vec3>,
    writes: Vec<u64>,
    pairs: Vec<(u32, u32)>,
    report: ContactReport,
    probes: ShiftProbes,
    // Failed logical probes in the first sweep that changed nothing.
    settled: (u64, u64),
}

impl Group {
    fn clear(&mut self) {
        self.slots.clear();
        self.agents.clear();
        self.moved.clear();
        self.disp.clear();
        self.budget.clear();
        self.positions.clear();
        self.pairs.clear();
        self.report = ContactReport::default();
    }

    // Bounded worker scratch for small groups. At most two new slots
    // per edge, so even a group of disjoint pairs fills at most half.
    // Store both the global (high bits) and local index to check collisions.
    const WORKER_EDGES: usize = 1024;

    fn remap(&mut self) {
        if self.pairs.len() <= 64 {
            self.remap_in::<256>();
        } else if self.pairs.len() <= 256 {
            self.remap_in::<1024>();
        } else {
            self.remap_in::<{ Group::WORKER_EDGES * 4 }>();
        }
    }

    fn remap_in<const SIZE: usize>(&mut self) {
        const { assert!(SIZE.is_power_of_two() && SIZE <= 1 << 12) };
        debug_assert!(self.slots.is_empty() && self.pairs.len() <= SIZE / 4);
        let mut table = [u32::MAX; SIZE];
        for (i, j) in &mut self.pairs {
            for slot in [i, j] {
                let key = *slot;
                let mut k = (key.wrapping_mul(0x9e37_79b9) >> (32 - SIZE.ilog2())) as usize;
                while table[k] != u32::MAX && table[k] >> 12 != key {
                    k = (k + 1) & (SIZE - 1);
                }
                if table[k] == u32::MAX {
                    table[k] = (key << 12) | self.slots.len() as u32;
                    self.slots.push(key as usize);
                }
                *slot = table[k] & 0xfff;
            }
        }
    }

    fn project<P: PhysicsWorld>(&mut self, physics: &P) {
        let (mut pass, agents, positions, report) = self.pass();
        for sweep in 1..=MAX_ITERATIONS {
            let _zone = gwe_profiler::tracy_zone!(rayon, "worker/contacts/sweep");
            report.iterations = sweep;
            let blocked = report.wall_rejected;
            let unsupported = report.ground_rejected;
            if !pass.project(physics, agents, positions, report) {
                // A failed sweep writes neither positions nor budgets. Other
                // groups can only share immutable anchors with this one.
                self.settled = (
                    report.wall_rejected - blocked,
                    report.ground_rejected - unsupported,
                );
                return;
            }
        }
        self.settled = (0, 0);
    }

    fn pass(&mut self) -> (Pass<'_>, &[ContactAgent], &mut [Vec3], &mut ContactReport) {
        (
            Pass {
                watch: &self.pairs,
                moved: &self.moved,
                disp: &self.disp,
                budget: &mut self.budget,
                probes: Some(&mut self.probes),
                writes: &mut self.writes,
            },
            &self.agents,
            &mut self.positions,
            &mut self.report,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Auto,
    Serial,
    Components,
    Movers,
}

impl Default for Mode {
    fn default() -> Self {
        match std::env::var("GWE_MT_PROJECTION").as_deref() {
            Ok("components") => Mode::Components,
            Ok("movers") => Mode::Movers,
            Ok("serial") => Mode::Serial,
            Ok("auto") | Err(std::env::VarError::NotPresent) => Mode::Auto,
            _ => {
                eprintln!(
                    "Invalid GWE_MT_PROJECTION (auto, components, movers, serial), using serial"
                );
                Mode::Serial
            }
        }
    }
}

impl Mode {
    fn eligible(self, n: usize, edges: usize, width: usize) -> bool {
        self != Self::Serial
            && n <= MAX_VERTICES
            && (2..=MAX_EDGES).contains(&edges)
            && width > 1
            && (self != Self::Auto || (n >= 8192 && width >= 4))
    }
}

#[derive(Default)]
pub(super) struct Components {
    mode: Mode,
    parent: Vec<i32>,
    weight: Vec<u32>,
    available: Vec<u128>,
    // Touched roots, including roots later merged into another component.
    touched: Vec<u64>,
    lane: Vec<usize>,
    local: Vec<u32>,
    groups: Vec<Group>,
    // In encounter order. Only these edges need a second visit to look
    // up their final component after all unions have been applied.
    movable: Vec<(u32, u32)>,
    // Each worker classifies both endpoints while their poses are hot.
    // The ordered union can then skip fixed pairs without fetching two
    // scattered movement flags again for every remaining edge.
    moving_masks: Vec<[u64; 2]>,
    prepared_words: usize,
    // Stationary endpoints cannot be corrected. Finish their diagnostics
    // while classifying the watch list, outside the projection tail.
    fixed_totals: Vec<(u64, f32)>,
    used: usize,
}

const WORDS: usize = 32;
const CLASSIFY_MIN: usize = 32_768;

fn classify(
    edges: &[(u32, u32)],
    moved: &[bool],
    positions: &[Vec3],
    masks: &mut [[u64; 2]],
    totals: &mut [(u64, f32)],
) {
    let process = |pairs: &[(u32, u32)], words: &mut [[u64; 2]], total: &mut (u64, f32)| {
        let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/classify");
        let mut report = ContactReport::default();
        for (chunk, word) in pairs.chunks(64).zip(words) {
            // Accumulate fixed residuals in encounter order as we
            // classify. Every word is replaced, even a partial tail.
            let mut masks = [0u64; 2];
            let fixed = chunk.iter().enumerate().filter_map(|(b, &(i, j))| {
                let (left, right) = (moved[i as usize], moved[j as usize]);
                masks[0] |= u64::from(left) << b;
                masks[1] |= u64::from(right) << b;
                (!(left | right)).then_some((i, j))
            });
            Pass::residual_pairs(fixed, positions, &mut report);
            *word = masks;
        }
        *total = (report.residual_pairs, report.max_pen_after);
    };
    if totals.len() == 1 {
        process(edges, masks, &mut totals[0]);
    } else if !edges.is_empty() {
        rayon::in_place_scope(|scope| {
            for ((pairs, words), total) in edges.chunks(64 * WORDS)
                .zip(masks.chunks_mut(WORDS))
                .zip(totals)
            {
                scope.spawn(move |_| process(pairs, words, total));
            }
        });
    }
}

impl Components {
    // The grid's watch list is an immutable prefix. Long sweeps and the
    // budget filter can only append. Keep the final partial word for them.
    pub(super) fn reset_prefix(&mut self) {
        self.prepared_words = 0;
    }

    pub(super) fn can_prepare(&self, len: usize) -> bool {
        matches!(self.mode, Mode::Auto | Mode::Movers)
            && (CLASSIFY_MIN..=MAX_EDGES).contains(&len)
    }

    pub(super) fn prepare_prefix(&mut self, moved: &[bool], edges: &[(u32, u32)], positions: &[Vec3]) {
        let _z = gwe_profiler::zone!("contacts/components/prefix");
        let words = edges.len() / 64;
        self.moving_masks.resize(words, [0; 2]);
        self.fixed_totals.resize(words.div_ceil(WORDS), (0, 0.));
        classify(&edges[..words * 64], moved, positions, &mut self.moving_masks, &mut self.fixed_totals);
        self.prepared_words = words;
    }
}

// Negative roots hold the number of vertices, all other entries are indices.
fn root(parent: &mut [i32], mut i: usize) -> usize {
    while parent[i] >= 0 {
        let next = parent[i] as usize;
        if parent[next] >= 0 {
            parent[i] = parent[next];
        }
        i = next;
    }
    i
}

impl Components {
    #[cfg(test)]
    fn partition(&mut self, moved: &[bool], edges: &[(u32, u32)], width: usize) -> usize {
        let count = self.distribute(moved, edges, width, &vec![Vec3::ZERO; moved.len()]);
        for g in &mut self.groups[..count] {
            if g.slots.is_empty() {
                g.remap();
            }
        }
        count
    }

    fn distribute(
        &mut self,
        moved: &[bool],
        edges: &[(u32, u32)],
        width: usize,
        positions: &[Vec3],
    ) -> usize {
        let n = moved.len();
        let split = self.mode != Mode::Components;
        // Use the same movement bit as crossing, shares and the remaining
        // correction handoff. Tiny nonzero displacements may still be read-only.
        let writable = |i: u32| !split || moved[i as usize];
        let union = gwe_profiler::zone!("contacts/components/union");
        self.parent.clear();
        self.parent.resize(n, -1);
        self.weight.clear();
        self.weight.resize(n, 0);
        self.touched.clear();
        self.touched.resize(n.div_ceil(64), 0);
        self.movable.clear();
        let mut visit = |(i, j), a_moves: bool, b_moves: bool| {
            // The residual workers read fixed pairs directly from watch.
            if !(a_moves | b_moves) {
                return;
            }
            self.movable.push((i, j));
            if !a_moves || !b_moves {
                let k = if a_moves { i } else { j };
                let a = root(&mut self.parent, k as usize);
                self.touched[a / 64] |= 1 << (a % 64);
                self.weight[a] += 1;
                return;
            }
            let mut a = root(&mut self.parent, i as usize);
            let mut b = root(&mut self.parent, j as usize);
            if a != b {
                if self.parent[a] > self.parent[b] {
                    std::mem::swap(&mut a, &mut b);
                }
                self.parent[a] += self.parent[b];
                self.parent[b] = a as i32;
                self.weight[a] += self.weight[b];
            }
            self.touched[a / 64] |= 1 << (a % 64);
            self.weight[a] += 1;
        };
        // Fixed pairs only contribute to the residual. Classify them on
        // workers before the ordered union, without changing edge order.
        if split && edges.len() >= CLASSIFY_MIN && width >= 4 {
            let _z = gwe_profiler::tracy_zone!("contacts/components/classify");
            let ready = std::mem::take(&mut self.prepared_words);
            let totals = ready.div_ceil(WORDS);
            let words = edges.len().div_ceil(64);
            self.moving_masks.resize(words, [0; 2]);
            self.fixed_totals.resize(totals + (words - ready).div_ceil(WORDS), (0, 0.));
            classify(
                &edges[ready * 64..], moved, positions,
                &mut self.moving_masks[ready..], &mut self.fixed_totals[totals..],
            );
            drop(_z);
            for (word, &[left, right]) in self.moving_masks.iter().enumerate() {
                let mut pending = left | right;
                while pending != 0 {
                    let k = word * 64 + pending.trailing_zeros() as usize;
                    let bit = pending & pending.wrapping_neg();
                    pending &= pending - 1;
                    visit(edges[k], left & bit != 0, right & bit != 0);
                }
            }
        } else {
            self.moving_masks.clear();
            self.fixed_totals.clear();
            for &(i, j) in edges {
                visit((i, j), writable(i), writable(j));
            }
        }
        drop(union);
        let assign = gwe_profiler::zone!("contacts/components/assign");
        // Keep more independent groups available for stealing during
        // long wall probes. Each connected component stays on one lane.
        // Split only crowded batches. Smaller groups reduce the tail of
        // geometry queries, but each group pays for a remap and scatter.
        let limit = if n <= 32_768 {
            let base = width.min(24);
            if self.movable.len() >= 48 * base { base * 2 } else { base }
        } else {
            let base = width.saturating_mul(3).min(MAX_GROUPS * 2 / 3);
            if self.movable.len() >= 96 * base { base + base / 2 } else { base }
        };
        let mut roots = 0usize;
        self.lane.resize(n, 0);
        // Schedule the largest connected components first. An unusually
        // dense component discovered late must not inherit a full lane.
        // Bucket by powers of two to avoid sorting or allocating per frame.
        // Until assigned, lane[root] links the next root of the same size
        // class. Reverse insertion preserves the root order within a class.
        let mut heads = [usize::MAX; MAX_EDGES.ilog2() as usize + 1];
        for (word, &bits) in self.touched.iter().enumerate().rev() {
            let mut pending = bits;
            while pending != 0 {
                let bit = 63 - pending.leading_zeros();
                pending ^= 1 << bit;
                let i = word * 64 + bit as usize;
                if self.parent[i] < 0 {
                    roots += 1;
                    let class = self.weight[i].ilog2() as usize;
                    self.lane[i] = heads[class];
                    heads[class] = i;
                }
            }
        }
        let count = roots.min(limit);
        if count < 2 {
            return 0;
        }
        // Until the last assignment the lightest group cannot exceed the
        // final mean. Heavier groups need no further queue entries. Each bit
        // represents one group, so ties still go to the lowest lane index.
        let levels = if roots == count { 1 } else { self.movable.len() / count + 1 };
        self.available.clear();
        self.available.resize(levels, 0);
        self.available[0] = u128::MAX >> (128 - count);
        let mut lightest = 0;
        for mut i in heads.iter().rev().copied() {
            while i != usize::MAX {
                while self.available[lightest] == 0 {
                    lightest += 1;
                }
                let lanes = self.available[lightest];
                let lane = lanes.trailing_zeros() as usize;
                self.available[lightest] = lanes & (lanes - 1);
                let next = lightest + self.weight[i] as usize;
                if next < levels {
                    self.available[next] |= 1 << lane;
                }
                i = std::mem::replace(&mut self.lane[i], lane);
            }
        }
        if self.groups.len() < count {
            self.groups.resize_with(count, Group::default);
        }
        for group in &mut self.groups[..count] {
            group.clear();
        }
        drop(assign);
        let distribute = gwe_profiler::zone!("contacts/components/distribute");
        // Keep the exact encounter order, including D3 and long sweeps.
        for &(i, j) in &self.movable {
            let k = if writable(i) { i } else { j };
            let lane = self.lane[root(&mut self.parent, k as usize)];
            self.groups[lane].pairs.push((i, j));
        }
        drop(distribute);
        let _remap = gwe_profiler::zone!("contacts/components/remap");
        let mut remaining = (n * 4).min(MAX_LOCAL_SLOTS);
        // When the worst case fits, workers can remap independently
        // during gather. Otherwise count unique copies exactly here
        // before any worker starts, retaining the original fallback.
        let defer = self.movable.len() * 2 <= remaining;
        self.local.clear();
        // The low 17 bits hold a group-local slot. A shared anchor may
        // appear in several groups. Tag it with the current lane instead
        // of sweeping all slots again to clear them after each group.
        const _: () = assert!(MAX_VERTICES <= 1 << 17 && MAX_GROUPS < 1 << 15);
        for (lane, group) in self.groups[..count].iter_mut().enumerate() {
            if defer && group.pairs.len() <= Group::WORKER_EDGES {
                continue;
            }
            self.local.resize(n, u32::MAX);
            for (i, j) in &mut group.pairs {
                for slot in [i, j] {
                    let idx = *slot as usize;
                    if self.local[idx] >> 17 != lane as u32 {
                        if remaining == 0 {
                            // No positions or budgets have been touched yet.
                            return 0;
                        }
                        remaining -= 1;
                        self.local[idx] = ((lane as u32) << 17) | group.slots.len() as u32;
                        group.slots.push(idx);
                    }
                    *slot = self.local[idx] & 0x1ffff;
                }
            }
        }
        count
    }
}

// Only stationary endpoints can share their original positions across
// groups. The components-only mode already includes every edge in a group.
fn fixed_pairs<'a>(
    edges: &'a [(u32, u32)],
    moved: &'a [bool],
) -> impl Iterator<Item = (u32, u32)> + 'a {
    edges.iter().copied().filter(|&(i, j)| !(moved[i as usize] | moved[j as usize]))
}

fn proposals_clear(watch: &[(u32, u32)], positions: &[Vec3]) -> bool {
    watch.iter().all(|&(i, j)| {
        let a = positions[i as usize];
        let b = positions[j as usize];
        let dx = a.x - b.x;
        let dz = a.z - b.z;
        let h2 = dx * dx + dz * dz;
        let limit = MIN_SEPARATION * MIN_SEPARATION;
        if h2 >= limit {
            return true;
        }
        let dy = ((a.y - b.y).abs() - 2.0 * AGENT_HALF_HEIGHT).max(0.0);
        // Include both projection and residual rounding at the boundary.
        (h2 + dy * dy).sqrt() >= MIN_SEPARATION
            && (dy >= MIN_SEPARATION || h2.sqrt() >= (limit - dy * dy).sqrt())
    })
}

// Keep the first two waves independently stealable. For large batches
// pair the remaining lanes to reduce task publication on the owner thread.
fn project_lanes(groups: &mut [Group], process: impl Fn((usize, &mut Group)) + Sync) {
    let width = rayon::current_num_threads();
    let singles = if width >= 8 { groups.len().min(2 * width) } else { groups.len() };
    let (front, tail) = groups.split_at_mut(singles);
    let Some((first, rest)) = front.split_first_mut() else { return };
    let process = &process;
    rayon::in_place_scope(|scope| {
        for (i, g) in rest.iter_mut().enumerate() {
            scope.spawn(move |_| process((i + 1, g)));
        }
        for (i, pair) in tail.chunks_mut(2).enumerate() {
            scope.spawn(move |_| {
                for (j, group) in pair.iter_mut().enumerate() {
                    process((singles + 2 * i + j, group));
                }
            });
        }
        process((0, first));
    });
}

pub(super) fn solve<P: PhysicsWorld + Sync>(
    solver: &mut AgentContacts,
    physics: &P,
    agents: &[ContactAgent],
    positions: &mut [Vec3],
    report: &mut ContactReport,
) -> bool {
    let scratch = &mut solver.components;
    let n = solver.moved.len();
    scratch.used = 0;
    if scratch.mode == Mode::Serial || (scratch.mode == Mode::Auto && n < 8192) {
        return false;
    }
    let width = rayon::current_num_threads();
    if !scratch.mode.eligible(n, solver.watch.len(), width) {
        return false;
    }
    // The candidate pass already checked the same swept samples as
    // crossing. Also test the actual proposals (old + disp may round
    // differently). A clear first sweep never changes a later pair.
    if report.colliding == 0
        && report.invalid_inputs == 0
        && proposals_clear(&solver.watch, positions)
    {
        report.iterations = 1;
        solver.corrected.resize(n.div_ceil(64), 0);
        return true;
    }
    let components = gwe_profiler::zone!("contacts/components");
    let count = scratch.distribute(&solver.moved, &solver.watch, width, positions);
    if count == 0 {
        return false;
    }
    scratch.used = count;
    // On a serial fallback the caller accounts for all edges itself.
    for &(pairs, depth) in &scratch.fixed_totals {
        report.residual_pairs += pairs;
        report.max_pen_after = report.max_pen_after.max(depth);
    }
    let groups = &mut scratch.groups[..count];
    let scan_fixed = scratch.mode != Mode::Components && scratch.moving_masks.is_empty();
    drop(components);
    if gwe_profiler::enabled() {
        let largest = groups.iter().map(|g| g.pairs.len()).max().unwrap_or(0);
        gwe_profiler::plot("contacts/groups", count as f64);
        gwe_profiler::plot("contacts/max_group_edges", largest as f64);
        gwe_profiler::plot("contacts/watch_edges", solver.watch.len() as f64);
    }
    // Every writable slot belongs to exactly one group. No group reads
    // another's corrections, and the original anchors stay immutable until
    // scatter. Keep a group's scratch on one worker across all three passes.
    let solve = gwe_profiler::zone!("contacts/solve_groups");
    let timer = dispatch::Dispatch::begin();
    let original = &*positions;
    let process = |(i, g): (usize, &mut Group)| {
        let start = timer.now();
        {
            // The input arrays are immutable until scatter. Capture each
            // lane on the worker that immediately consumes those rows.
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/gather");
            if g.slots.is_empty() {
                let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/remap");
                g.remap();
            }
            g.probes.reset(g.pairs.len());
            g.writes.clear();
            g.writes.resize(g.slots.len().div_ceil(64), 0);
            for &idx in &g.slots {
                g.agents.push(agents[idx]);
                g.moved.push(solver.moved[idx]);
                g.disp.push(solver.disp[idx]);
                g.budget.push(solver.budget[idx]);
                g.positions.push(original[idx]);
            }
        }
        {
            let _zone = gwe_profiler::tracy_zone!(rayon, "worker/contacts/crossing");
            let (mut pass, a, p, r) = g.pass();
            pass.crossing(physics, a, p, r);
        }
        {
            let _zone = gwe_profiler::tracy_zone!(rayon, "worker/contacts/project");
            g.project(physics);
        }
        {
            let _zone = gwe_profiler::tracy_zone!(rayon, "worker/contacts/residual");
            let (pass, _, p, r) = g.pass();
            pass.residual(p, r);
            if scan_fixed {
                let edges = &solver.watch;
                let range = edges.len() * i / count..edges.len() * (i + 1) / count;
                let fixed = fixed_pairs(&edges[range], &solver.moved);
                Pass::residual_pairs(fixed, original, &mut g.report);
            }
        }
        g.timing = timer.end(start);
    };
    // Publish medium batches directly too when a wide pool could otherwise
    // wait on a descheduled parent holding several independent groups.
    // The global lane index must survive every split for fixed-pair ranges.
    if count > 48 || (width >= 8 && count >= 16) {
        project_lanes(groups, process);
    } else {
        groups.par_iter_mut().enumerate().for_each(process);
    }
    drop(solve);
    solver.solve_times = timer.finish(
        groups.iter().map(|g| g.timing),
        dispatch::batch_names!("mt/solve_groups"),
    );
    report.iterations = groups.iter().map(|g| g.report.iterations).max().unwrap_or(0);
    let _scatter = gwe_profiler::zone!("contacts/scatter");
    // A writable slot belongs to a single group. Compare the final
    // value before overwriting the proposal, even if several shifts
    // cancelled each other. Invalid proposals require the full scan
    // because NaN differs from itself even in an untouched slot.
    if report.invalid_inputs == 0 {
        solver.corrected.resize(n.div_ceil(64), 0);
    }
    let mut reused = 0;
    let mut busiest = 0;
    for g in groups {
        reused += g.probes.hits;
        busiest = busiest.max(g.report.wall_checks - g.probes.hits);
        // A correction can spend budget even if the final position
        // rounds or moves back to the proposal. Scatter every written
        // slot once, but only publish actual position changes.
        for (word, &bits) in g.writes.iter().enumerate() {
            let mut pending = bits;
            while pending != 0 {
                let k = word * 64 + pending.trailing_zeros() as usize;
                pending &= pending - 1;
                let idx = g.slots[k];
                debug_assert!(solver.moved[idx]);
                if !solver.corrected.is_empty() && positions[idx] != g.positions[k] {
                    solver.corrected[idx / 64] |= 1 << (idx % 64);
                }
                positions[idx] = g.positions[k];
                solver.budget[idx] = g.budget[k];
            }
        }
        let r = g.report;
        report.crossing += r.crossing;
        report.corrections += r.corrections;
        // Preserve the serial report: every remaining global sweep would
        // repeat exactly these failed checks on the same immutable scene.
        let skipped = u64::from(report.iterations - r.iterations);
        let (blocked, unsupported) = g.settled;
        report.wall_checks += r.wall_checks + skipped * (blocked + unsupported);
        report.wall_rejected += r.wall_rejected + skipped * blocked;
        report.ground_rejected += r.ground_rejected + skipped * unsupported;
        report.residual_pairs += r.residual_pairs;
        report.max_pen_after = report.max_pen_after.max(r.max_pen_after);
    }
    gwe_profiler::plot("contacts/reused_probes", reused as f64);
    gwe_profiler::plot("contacts/max_group_probes", busiest as f64);
    true
}

impl AgentContacts {
    pub(crate) fn slow_contacts(&self) -> SlowContacts {
        let mut data = SlowContacts {
            grid: self.grid_times,
            solve: self.solve_times,
            ..Default::default()
        };
        // A serial or empty tick can still have last tick's group scratch.
        if self.solve_times.is_some() {
            let groups = &self.components.groups[..self.components.used];
            if let Some(g) = groups.iter().max_by_key(|g| g.timing.end - g.timing.start) {
                data.group_start = g.timing.start;
                data.group_edges = g.pairs.len();
                data.group_probes = g.report.wall_checks - g.probes.hits;
                data.groups = groups.len();
                data.started_later = groups.iter().filter(|h| h.timing.start > g.timing.start).count();
            }
        }
        data
    }
}

#[cfg(test)]
impl AgentContacts {
    pub(crate) fn test_component_mode(&mut self, enabled: bool) {
        self.components.mode = if enabled {
            Mode::Components
        } else {
            Mode::Serial
        };
    }

    pub(crate) fn test_group_count(&self) -> usize {
        self.components.used
    }

    pub(crate) fn test_movers(&mut self) {
        self.components.mode = Mode::Movers;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scoped_groups_keep_global_indices_and_join_every_lane_once() {
        for width in [1, 4, 8, 21] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(width).build().unwrap();
            for count in [1, 15, 16, 21, 48, 49, 63, 94, MAX_GROUPS] {
                let mut groups: Vec<_> = (0..count).map(|_| Group::default()).collect();
                let process = |(index, group): (usize, &mut Group)| group.slots.push(index);
                pool.install(|| project_lanes(&mut groups, process));
                for (i, group) in groups.iter().enumerate() {
                    assert_eq!(group.slots, [i]);
                }
            }
        }
    }

    #[test]
    fn clear_sweep_checks_real_endpoints_and_preserves_residuals() {
        let edges = [(0, 1), (0, 2)];
        let mut positions = [Vec3::ZERO, Vec3::X * MIN_SEPARATION, Vec3::Y * 4.0];
        assert!(proposals_clear(&edges, &positions));
        positions[1].x = f32::from_bits(MIN_SEPARATION.to_bits() - 1);
        assert!(!proposals_clear(&edges, &positions));
        positions[1].x = 2.0;
        positions[2].y = 2.0 * AGENT_HALF_HEIGHT;
        assert!(!proposals_clear(&edges, &positions));
    }

    #[test]
    fn auto_skips_small_inputs_serial_pools_and_oversized_scratch() {
        for n in [8191, 8192, 8193] {
            assert_eq!(Mode::Auto.eligible(n, 9000, 24), n >= 8192);
            assert!(!Mode::Auto.eligible(n, 9000, 2));
            assert!(!Mode::Serial.eligible(n, 9000, 24));
            assert!(!Mode::Components.eligible(n, 9000, 1));
            assert!(Mode::Components.eligible(n, 9000, 2));
        }
        for n in [32_769, 50_000, MAX_VERTICES] {
            assert!(Mode::Auto.eligible(n, MAX_EDGES, 24));
            assert!(!Mode::Auto.eligible(n, MAX_EDGES + 1, 24));
        }
        assert!(!Mode::Components.eligible(MAX_VERTICES + 1, 50, 24));
        assert!(!Mode::Components.eligible(12, MAX_EDGES + 1, 24));
    }

    #[test]
    fn worker_remap_handles_collisions_last_slot_and_reuse() {
        let mut group = Group::default();
        for _ in 0..2 {
            group.clear();
            let edges: Vec<_> = (0..Group::WORKER_EDGES as u32)
                .map(|i| (i * 3, 65535 - i))
                .collect();
            group.pairs.extend_from_slice(&edges);
            group.remap();
            assert_eq!(group.slots.len(), edges.len() * 2);
            for (&(a, b), &(i, j)) in group.pairs.iter().zip(&edges) {
                assert_eq!((group.slots[a as usize], group.slots[b as usize]), (i as usize, j as usize));
            }
        }
        group.clear();
        group.pairs.extend([(65535, 0), (0, 65535), (8, 65535)]);
        group.remap();
        assert_eq!(group.slots, [65535, 0, 8]);
        assert_eq!(group.pairs, [(0, 1), (1, 0), (2, 0)]);
    }

    #[test]
    fn late_heavy_component_does_not_inherit_small_components() {
        let mut scratch = Components {
            mode: Mode::Movers,
            ..Default::default()
        };
        let mut moved = [false; 17];
        moved[..9].fill(true);
        let mut edges: Vec<_> = (0..8).map(|i| (i, 9)).collect();
        edges.extend((9..17).map(|j| (8, j)));
        for width in [4, 2, 4] {
            assert_eq!(scratch.partition(&moved, &edges, width), width);
            let groups = &scratch.groups[..width];
            assert_eq!(groups.iter().map(|g| g.pairs.len()).sum::<usize>(), 16);
            assert_eq!(groups.iter().map(|g| g.pairs.len()).max(), Some(8));
            let heavy = groups.iter().find(|g| g.slots.contains(&8)).unwrap();
            assert_eq!(heavy.slots, (8..17).collect::<Vec<_>>());
        }
    }

    #[test]
    fn shared_obstacle_never_joins_writers_or_loses_a_fixed_residual() {
        let mut scratch = Components {
            mode: Mode::Movers,
            ..Default::default()
        };
        let edges = [(0, 1), (1, 2), (1, 3), (3, 0), (2, 3)];
        assert_eq!(scratch.partition(&[true, false, true, false], &edges, 4), 2);
        let groups = &scratch.groups[..2];
        for g in groups {
            assert!(g.slots.contains(&1) && g.slots.contains(&3));
            assert_ne!(g.slots.contains(&0), g.slots.contains(&2));
            assert_eq!(g.pairs.len(), 2);
        }
        let fixed: Vec<_> = fixed_pairs(&edges, &[true, false, true, false]).collect();
        assert_eq!(fixed, [(1, 3)]);
        assert_eq!(scratch.partition(&[false; 4], &edges, 4), 0);
        assert_eq!(scratch.partition(&[true; 4], &edges, 4), 0);
        scratch.mode = Mode::Components;
        assert_eq!(scratch.partition(&[true, false, true, false], &edges, 4), 0);
    }

    #[test]
    fn large_crowds_expose_more_groups_without_splitting_components() {
        let mut scratch = Components {
            mode: Mode::Movers,
            ..Default::default()
        };
        let mut moved = vec![false; 50_000];
        moved[..96].fill(true);
        let edges: Vec<_> = (0..96).map(|i| (i, 96)).collect();
        for (n, width, expected) in [(50_000, 24, 64), (10_000, 24, 24), (50_000, 8, 24)] {
            let count = scratch.partition(&moved[..n], &edges, width);
            assert_eq!(count, expected);
            for (lane, group) in scratch.groups[..count].iter().enumerate() {
                let sources: Vec<_> = group.pairs.iter().map(|p| group.slots[p.0 as usize]).collect();
                assert_eq!(sources, (lane..96).step_by(count).collect::<Vec<_>>());
            }
        }
    }

    #[test]
    fn dense_lanes_expand_and_shrink_at_the_movable_edge_threshold() {
        let mut scratch = Components {
            mode: Mode::Movers,
            ..Default::default()
        };
        let mut moved = vec![false; 50_000];
        moved[..6144].fill(true);
        let edges: Vec<_> = (0..6144).map(|i| (i, 8192)).collect();
        for (n, width, threshold, base, extra) in
            [(50_000, 24, 6144, 64, 96), (10_000, 4, 192, 4, 8)]
        {
            for (len, count) in [(threshold, extra), (threshold - 1, base), (threshold, extra)] {
                assert_eq!(scratch.partition(&moved[..n], &edges[..len], width), count);
                for (lane, group) in scratch.groups[..count].iter().enumerate() {
                    let actual = group.pairs.iter().map(|&(a, _)| group.slots[a as usize]);
                    assert!(actual.eq((lane..len).step_by(count)));
                }
            }
        }
    }

    #[test]
    fn prepared_grid_prefix_matches_classification_after_appending_edges() {
        let edges: Vec<_> = (0..40_003u32).map(|i| (i, i + 1)).collect();
        let moved: Vec<_> = (0..=edges.len()).map(|i| i % 7 == 0).collect();
        let positions = vec![Vec3::ZERO; moved.len()];
        let mut scratch = Components::default();
        scratch.mode = Mode::Movers;
        for (prefix, len) in [(32_768, 32_768), (32_829, 40_003), (39_997, 40_003), (32_769, 32_770)] {
            scratch.reset_prefix();
            scratch.prepare_prefix(&moved, &edges[..prefix], &positions);
            let mut plain = Components::default();
            plain.mode = Mode::Movers;
            assert_eq!(
                scratch.distribute(&moved, &edges[..len], 4, &positions),
                plain.distribute(&moved, &edges[..len], 4, &positions)
            );
            assert_eq!(scratch.movable, plain.movable);
            assert_eq!(scratch.moving_masks, plain.moving_masks);
            let totals = |c: &Components| c.fixed_totals.iter().fold(
                (0u64, 0f32), |(n, d), &(count, depth)| (n + count, d.max(depth)),
            );
            assert_eq!(totals(&scratch), totals(&plain));
        }
    }

    #[test]
    fn large_watch_masks_keep_encounter_order_after_reuse() {
        let mut scratch = Components {
            mode: Mode::Movers,
            ..Default::default()
        };
        let mut moved = vec![false; 50_000];
        let positions: Vec<_> = (0..moved.len())
            .map(|i| Vec3::X * ((i * 13) % 17) as f32 * 0.0625).collect();
        let edges: Vec<_> = (0..40_003u32).map(|i| (i, i + 1)).collect();
        for (len, stride) in [(40_003, 64), (32_768, 2), (63, 3), (32_769, 1), (35_005, 67)] {
            moved.fill(false);
            for slot in (0..=len).step_by(stride) {
                moved[slot] = true;
            }
            scratch.distribute(&moved, &edges[..len], 4, &positions);
            let expected: Vec<_> = edges[..len]
                .iter()
                .copied()
                .filter(|&(i, j)| moved[i as usize] || moved[j as usize])
                .collect();
            assert_eq!(scratch.movable, expected);
            if len < 32_768 {
                assert!(scratch.moving_masks.is_empty());
                assert!(scratch.fixed_totals.is_empty());
            } else {
                let mut expected = ContactReport::default();
                Pass::residual_pairs(fixed_pairs(&edges[..len], &moved), &positions, &mut expected);
                let mut actual = ContactReport::default();
                for &(pairs, depth) in &scratch.fixed_totals {
                    actual.residual_pairs += pairs;
                    actual.max_pen_after = actual.max_pen_after.max(depth);
                }
                assert_eq!(expected, actual);
                for (idx, &(i, j)) in edges[..len].iter().enumerate() {
                    let [left, right] = scratch.moving_masks[idx / 64];
                    let bit = 1u64 << (idx % 64);
                    assert_eq!((left & bit != 0, right & bit != 0), (moved[i as usize], moved[j as usize]));
                }
                if len % 64 != 0 {
                    let [left, right] = *scratch.moving_masks.last().unwrap();
                    assert_eq!((left | right) >> (len % 64), 0);
                }
            }
        }
        moved.fill(false);
        assert_eq!(scratch.distribute(&moved, &edges, 4, &positions), 0);
        assert!(scratch.movable.is_empty());
    }

    #[test]
    fn weighted_lanes_match_scalar_assignment_and_keep_pair_order() {
        let mut scratch = Components {
            mode: Mode::Movers,
            ..Default::default()
        };
        let mut moved = vec![false; 50_000];
        // Force multiple full unit-weight rounds and an incomplete last
        // round, including ties above lane 63.
        let weights: Vec<usize> = (0..256)
            .map(|i| 1 + (i * 43) % 97)
            .chain(std::iter::repeat_n(1, 237))
            .collect();
        moved[..weights.len()].fill(true);
        // Every writer has its own component, but many share anchors.
        let edges: Vec<_> = weights.iter().enumerate().flat_map(|(i, &weight)| {
            (0..weight).map(move |j| (i as u32, 500 + j as u32))
        }).collect();
        for width in [24, 3, 16] {
            let count = scratch.partition(&moved, &edges, width);
            let base = (width * 3).min(64);
            assert_eq!(count, base + base / 2);
            let mut ids: Vec<_> = (0..weights.len()).collect();
            ids.sort_by_key(|&i| std::cmp::Reverse(weights[i].ilog2()));
            let mut loads = vec![0; count];
            let mut lane = vec![0; weights.len()];
            for id in ids {
                let chosen = (0..count).min_by_key(|&g| loads[g]).unwrap();
                lane[id] = chosen;
                loads[chosen] += weights[id];
            }
            for (g, group) in scratch.groups[..count].iter().enumerate() {
                let actual = group.pairs.iter().map(|&(i, j)| {
                    (group.slots[i as usize] as u32, group.slots[j as usize] as u32)
                });
                let expected = edges.iter().copied().filter(|&(i, _)| lane[i as usize] == g);
                assert!(actual.eq(expected));
            }
        }
    }

    #[test]
    fn dense_shared_anchors_keep_their_lane_local_indices() {
        let mut scratch = Components {
            mode: Mode::Movers,
            ..Default::default()
        };
        let mut moved = vec![false; MAX_VERTICES];
        moved[..2].fill(true);
        // Two independent movers see every anchor in opposite order.
        let mut edges = Vec::new();
        for j in 2..MAX_VERTICES as u32 {
            edges.push((0, j));
            edges.push((1, MAX_VERTICES as u32 + 1 - j));
        }
        for width in [24, 2] {
            assert_eq!(scratch.partition(&moved, &edges, width), 2);
            for g in &scratch.groups[..2] {
                assert_eq!(g.slots.len(), MAX_VERTICES - 1);
                let actual = g.pairs.iter().map(|&(i, j)| {
                    (g.slots[i as usize] as u32, g.slots[j as usize] as u32)
                });
                let expected = edges.iter().copied().filter(|&(i, _)| i == g.slots[0] as u32);
                assert!(actual.eq(expected));
            }
            edges.reverse();
        }
    }

    #[test]
    fn large_groups_partition_fixed_and_shared_edges_on_reuse() {
        let mut scratch = Components {
            mode: Mode::Movers,
            ..Default::default()
        };
        let mut moved = vec![false; 50_000];
        moved[..24].fill(true);
        let edges: Vec<_> = (0..24)
            .flat_map(|i| [(i, 30), (30, i + 31), (60, i)])
            .collect();
        for (n, width, expected) in [(50_000, 24, 24), (10_000, 16, 16), (50_000, 8, 24)] {
            let count = scratch.partition(&moved[..n], &edges, width);
            assert_eq!(count, expected);
            let fixed: Vec<_> = fixed_pairs(&edges, &moved[..n]).collect();
            assert_eq!(fixed.len(), 24);
            assert_eq!(scratch.movable.len(), 48);
            assert_eq!(fixed[23], (30, 54));
            assert_eq!(scratch.movable[47], (60, 23));
            assert_eq!(scratch.groups[..count].iter().map(|g| g.pairs.len()).sum::<usize>(), 48);
        }
    }

    #[test]
    fn scattered_writes_keep_cancelled_shifts_and_crossings_across_reuse() {
        use gwe_physics::{BodyDesc, ColliderShape};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let mut scene = RapierPhysicsWorld::new();
        scene
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(4., 0.5, 80.))
                    .at(Vec3::new(0., -0.5, 0.)),
            )
            .unwrap();
        scene.step(1. / 60.);
        let pool = rayon::ThreadPoolBuilder::new().num_threads(2).build().unwrap();
        let mut reference = AgentContacts::new();
        let mut actual = AgentContacts::new();
        actual.test_movers();
        for pinned in [true, false, true] {
            let mut input = Vec::new();
            let mut add = |z, from, to| {
                let i = input.len();
                input.push(ContactAgent {
                    agent: i,
                    id: i as u32,
                    generation: 1,
                    character: CharacterId(i as u32),
                    old: Vec3::new(from, 0.92, z),
                    proposed: Vec3::new(to, 0.92, z),
                });
            };
            // Both groups span two words. The left anchor pushes the mover
            // away, the right one puts it exactly back on its proposal.
            let left = if pinned { -0.6875 } else { -0.875 };
            for row in 0..46 {
                let z = (row - 23) as f32 * 3.;
                add(z, -0.5, 0.);
                add(z, left, left);
                add(z, MIN_SEPARATION, MIN_SEPARATION);
            }
            add(69., 0., 0.5);
            add(69., 0.875, 0.375);
            let mut expected: Vec<_> = input.iter().map(|a| a.proposed).collect();
            let mut end = expected.clone();
            let report = reference.resolve(&scene, &input, &mut expected);
            let result = pool.install(|| actual.resolve_game(&scene, &input, &mut end));
            assert_eq!(report.crossing, 1);
            assert_eq!(result, report);
            assert_eq!(actual.test_group_count(), 2);
            assert_eq!(end, expected);
            assert_eq!(actual.budget, reference.budget);
            assert_eq!(actual.budget[0] < MAX_CORRECTION_M, pinned);
            let written: u32 = actual.components.groups[..2]
                .iter()
                .flat_map(|g| &g.writes)
                .map(|w| w.count_ones())
                .sum();
            assert_eq!(written, if pinned { 48 } else { 2 });
            // Only the two crossing positions differ (slots 138 and 139).
            assert_eq!(actual.corrected_slots(), &[0, 0, 3 << 10]);
        }
    }

    #[test]
    fn settled_groups_preserve_failed_probes_while_other_groups_advance() {
        use gwe_physics::{BodyDesc, ColliderShape};
        use gwe_physics_rapier::RapierPhysicsWorld;
        let mut scene = RapierPhysicsWorld::new();
        // Three independent movers. One has a floor, one has no support,
        // and the third is blocked by a wall.
        for (center, half) in [
            (Vec3::new(0., -0.5, 0.), Vec3::new(2., 0.5, 2.)),
            (Vec3::new(19.7, 1., 0.), Vec3::new(0.1, 1., 1.)),
        ] {
            scene
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(half.x, half.y, half.z))
                        .at(center),
                )
                .unwrap();
        }
        scene.step(1. / 60.);
        let input: Vec<_> = (0..6)
            .map(|k| {
                let x = (k / 2) as f32 * 10.;
                let fixed = k % 2 == 1;
                let old = Vec3::new(if fixed { x + 0.8 } else { x }, 0.92, 0.);
                ContactAgent {
                    agent: k,
                    id: k as u32,
                    generation: 1,
                    character: CharacterId(k as u32),
                    old,
                    proposed: if fixed { old } else { old + Vec3::new(0.2, 0., 0.) },
                }
            })
            .collect();
        let initial: Vec<_> = input.iter().map(|a| a.proposed).collect();
        let mut expected = initial.clone();
        let mut reference = AgentContacts::new();
        let report = reference.resolve(&scene, &input, &mut expected);
        assert_eq!(report.iterations, 2);
        // Each sweep checks both normal separation and retreat to the old XZ.
        assert_eq!((report.wall_rejected, report.ground_rejected), (4, 4));
        assert_eq!(&expected[2..], &initial[2..]);
        let mut actual = AgentContacts::new();
        actual.test_movers();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        for _ in 0..2 {
            let mut end = initial.clone();
            let result = pool.install(|| actual.resolve_game(&scene, &input, &mut end));
            let mask = actual.corrected_slots();
            assert_eq!(mask.len(), 1);
            for (slot, &p) in initial.iter().enumerate() {
                assert_eq!(mask[0] & (1 << slot) != 0, expected[slot] != p);
            }
            assert_eq!(actual.test_group_count(), 3);
            assert_eq!(result, report);
            assert_eq!(end, expected);
            assert_eq!(actual.budget, reference.budget);
            assert_eq!(
                actual.components.groups[..3]
                    .iter()
                    .filter(|g| g.report.iterations == 1)
                    .count(),
                2
            );
        }
    }

    #[test]
    fn grouping_preserves_edge_order_and_falls_back_on_one_component() {
        let mut scratch = Components::default();
        let edges = [(7, 1), (3, 4), (1, 5), (2, 0), (5, 7), (6, 3)];
        assert_eq!(scratch.partition(&[true; 8], &edges, 24), 3);
        for lane in 0..3 {
            let group = &scratch.groups[lane];
            let recovered: Vec<_> = group
                .pairs
                .iter()
                .map(|&(i, j)| {
                    (
                        group.slots[i as usize] as u32,
                        group.slots[j as usize] as u32,
                    )
                })
                .collect();
            let expected: Vec<_> = edges
                .iter()
                .copied()
                .filter(|&(i, _)| group.slots.contains(&(i as usize)))
                .collect();
            assert_eq!(recovered, expected);
        }
        assert_eq!(
            scratch.partition(&[true; 4], &[(0, 1), (1, 2), (2, 3)], 24),
            0
        );
        assert_eq!(scratch.partition(&[true; 4], &[(3, 1), (0, 2)], 24), 2);
        assert_eq!(scratch.groups[0].slots.len(), 2);
        assert_eq!(scratch.groups[1].slots.len(), 2);
    }
}
