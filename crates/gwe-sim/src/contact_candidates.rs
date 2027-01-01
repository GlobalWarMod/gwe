//! MT3.1. Read-only grid search. No physics queries or positional writes
//! until all ranges have completed and their results have been committed.
use super::*;
use rayon::prelude::*;

const MAX_RANGES: usize = 32;
const COMPACT_RANGES: usize = 24;
const BLOCK_BUDGET: usize = 17 * 1024 * 1024;
const SMALL_MAX: usize = 32_768;
const MAX_AGENTS: usize = super::grid::MAX_CACHED;
const MAX_PAIRS_PER_RANGE: usize = 16_384;
const MIN_RANGE: usize = 256;
const AUTO_MIN: usize = 4096;
// A second Rayon dispatch costs more than a serial filter on small crowds.
const PARALLEL_EXTRA_MIN: usize = 65_536;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Serial,
    Parallel,
    Auto,
}

impl Default for Mode {
    fn default() -> Self {
        match std::env::var("GWE_MT_CONTACTS").as_deref() {
            Ok("parallel") => Self::Parallel,
            Ok("serial") => Self::Serial,
            Ok("auto") | Err(std::env::VarError::NotPresent) => Self::Auto,
            _ => {
                eprintln!("Invalid GWE_MT_CONTACTS (auto, parallel, serial), using serial");
                Self::Serial
            }
        }
    }
}

// Exact, ordered broad-phase neighbours. Only canonical complete grids
// qualify, so slots fit in 24 bits. Dense rows still run the full search.
// Bounded at 52 MiB per world including fixed poses, independent of
// the number of workers. Dense clusters benefit from longer rows.
const NEIGHBOURS: usize = 128;
// Twenty slots and the length fit in 82 bytes. Keep overflow separate so
// a scan of short rows does not stride over 108 unused slots each time.
const INLINE: usize = 20;
type Overflow = [Neighbour; NEIGHBOURS - INLINE];
const EMPTY_SLOT: Neighbour = Neighbour { slot: [0; 3], result: PairResult::Clear };
const INVALID: u16 = u16::MAX;

// A lookup reads the length, a slot and often the previous result. Keep
// the common short prefix together instead of touching three cache lines.
// The slot is always in memory only. Native bytes avoid a padding byte.
#[derive(Clone, Copy)]
struct Neighbour {
    slot: [u8; 3],
    result: PairResult,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Row {
    len: u16,
    neighbours: [Neighbour; INLINE],
}

const _: () = assert!(
    MAX_AGENTS * (size_of::<Row>() + size_of::<Overflow>()
        + size_of::<Vec3>() + size_of::<bool>()) <= 52 * 1024 * 1024
);

impl Row {
    const EMPTY: Self = Self {
        neighbours: [EMPTY_SLOT; INLINE],
        len: INVALID,
    };
}

#[derive(Default)]
pub(super) struct Workers {
    rows: Vec<Row>,
    overflow: Vec<Overflow>,
    fixed: Vec<Vec3>,
    unchanged: Vec<bool>,
    mode: Mode,
    blocks: Vec<Block>,
    // Previous canonical partition. The endpoints are exclusive.
    ends: [usize; MAX_RANGES],
    measured_ranges: usize,
    // Per-block arrays retain their capacity across changes in population.
    peak_slots: usize,
    compact: bool,
    #[cfg(test)]
    pub(super) forced_limit: Option<usize>,
    #[cfg(test)]
    pub(super) last_ranges: usize,
}

// Both lists and the dense arrays share one budget across all ranges.
// The final watch lists are owned by the serial solver.
fn next_stamp(local: usize, stamps: &mut [u16]) -> u16 {
    let stamp = (local % u16::MAX as usize + 1) as u16;
    if local != 0 && stamp == 1 {
        stamps.fill(0);
    }
    stamp
}

#[test]
fn stamps_clear_before_reusing_a_local_ordinal() {
    let mut stamps = [1, 2, u16::MAX];
    assert_eq!(next_stamp(65534, &mut stamps), u16::MAX);
    assert_eq!(stamps[0], 1);
    assert_eq!(next_stamp(65535, &mut stamps), 1);
    assert_eq!(stamps, [0; 3]);
}

fn block_limit(slots: usize) -> usize {
    let arrays = slots * (size_of::<u16>() + size_of::<f32>());
    let pairs = 2 * MAX_PAIRS_PER_RANGE * size_of::<(u32, u32)>();
    ({if slots > 65_536 {23 * 1024 * 1024} else {BLOCK_BUDGET}} / (arrays + pairs)).min(MAX_RANGES)
}

#[derive(Default)]
struct Block {
    timing: dispatch::Sample,
    work: u64,
    // Exclusive upper bound of all slots touched by a complete search.
    touched_end: usize,
    stamps: Vec<u16>,
    allowance: Vec<f32>,
    watch: Vec<(u32, u32)>,
    extra: Vec<(u32, u32)>,
    report: ContactReport,
}

struct Grid<'a> {
    cells: &'a CellMap,
    unchanged: &'a [bool],
    rectangles: &'a [[i32; 4]],
    rank: &'a [u32],
    valid: &'a [bool],
    long: &'a [bool],
    disp: &'a [Vec3],
    agents: &'a [ContactAgent],
    positions: &'a [Vec3],
}

fn prepare<T: Copy>(values: &mut Vec<T>, n: usize, first: usize, empty: T) -> bool {
    if values.capacity() >= n {
        values.truncate(n);
        let start = first.min(values.len());
        values[start..].fill(empty);
        values.resize(n, empty);
        return true;
    }
    // Avoid reallocating both dense arrays in every worker for one
    // extra arrival. Keep the existing range count and memory ceiling.
    let target = (n + grid::ARRIVAL_SLOTS).min(MAX_AGENTS);
    let capacity = if n >= SMALL_MAX && (n > 65_536 || target <= 65_536)
        && block_limit(n) == block_limit(target)
    {
        target
    } else {
        n
    };
    values.clear();
    if values.try_reserve_exact(capacity).is_err() {
        return false;
    }
    values.resize(n, empty);
    true
}

impl Block {
    fn search(
        &mut self,
        grid: &Grid<'_>,
        order: &[u32],
        rows: &mut [Row],
        overflow: &mut [Overflow],
        limit: usize,
    ) -> bool {
        let _worker = gwe_profiler::tracy_zone!(rayon, "worker/contacts/candidates");
        let n = grid.rank.len();
        self.report = ContactReport::default();
        self.watch.clear();
        self.extra.clear();
        // In a canonical grid all neighbours follow their source.
        // Leave the unreachable prefix untouched, including on reuse
        // after a change of partition. The merge skips the same prefix.
        let first = if grid.rectangles.len() == n { order[0] as usize } else { 0 };
        if !prepare(&mut self.stamps, n, first, 0)
            || !prepare(&mut self.allowance, n, first, 0.)
            || self.watch.try_reserve_exact(limit).is_err()
            || self.extra.try_reserve_exact(limit).is_err()
        {
            return false;
        }
        // A skewed partition can span more than one stamp generation.
        let mut highest = 0u32;
        let mut reused = 0u64;
        let mut rebuilt = 0u64;
        for (local, &i) in order.iter().enumerate() {
            let stamp = next_stamp(local, &mut self.stamps);
            let idx = i as usize;
            if !grid.valid[idx] || grid.long[idx] {
                continue;
            }
            let mut row = rows.get_mut(local);
            if let Some(cached) = row.as_deref_mut().filter(|r| r.len != INVALID) {
                let fixed = grid.unchanged[idx];
                let len = cached.len as usize;
                let prefix = &mut cached.neighbours[..len.min(INLINE)];
                let tail = &mut overflow[local][..len.saturating_sub(INLINE)];
                for neighbour in prefix.iter_mut().chain(tail) {
                    let j = { let [a,b,c] = neighbour.slot; u32::from_le_bytes([a,b,c,0]) };
                    if self.watch.len() == limit || self.extra.len() == limit {
                        return false;
                    }
                    highest = highest.max(j);
                    self.stamps[j as usize] = stamp;
                    if fixed && grid.unchanged[j as usize] {
                        match neighbour.result {
                            PairResult::Clear => {
                                reused += 1;
                                continue;
                            }
                            PairResult::Watch => {
                                reused += 1;
                                self.watch.push((i, j as u32));
                                continue;
                            }
                            PairResult::Extra => {
                                reused += 1;
                                self.extra.push((i, j as u32));
                                continue;
                            }
                            PairResult::Overlap => {
                                // Both endpoints are unchanged stationary samples.
                                // The swept minimum is the start distance. Rebuild
                                // both allowances even if a deeper neighbour left.
                                let depth = MIN_SEPARATION - capsule_distance(
                                    grid.positions[idx], grid.positions[j as usize],
                                );
                                debug_assert!(depth > 0.0);
                                self.allowance[idx] = self.allowance[idx].max(depth);
                                self.allowance[j as usize] = self.allowance[j as usize].max(depth);
                                self.report.colliding += 1;
                                self.report.max_pen_before = self.report.max_pen_before.max(depth);
                                self.watch.push((i, j));
                                self.report.candidates += 1;
                                continue;
                            }
                        }
                    }
                    neighbour.result = evaluate_pair(
                        i,
                        j as u32,
                        grid.agents,
                        grid.positions,
                        grid.disp,
                        &mut self.allowance,
                        &mut self.watch,
                        &mut self.extra,
                        &mut self.report,
                    );
                }
                if cached.len != 0 {
                    self.stamps[idx] = stamp;
                }
                continue;
            }
            let [x0, x1, z0, z1] = if let Some(&rect) = grid.rectangles.get(idx) {
                rect
            } else {
                let old = grid.agents[idx].old;
                let new = grid.positions[idx];
                let (x0, x1) = cell_range(old.x.min(new.x) - GRID_REACH, old.x.max(new.x) + GRID_REACH);
                let (z0, z1) = cell_range(old.z.min(new.z) - GRID_REACH, old.z.max(new.z) + GRID_REACH);
                [x0, x1, z0, z1]
            };
            rebuilt += 1;
            let before = self.report.candidates;
            for x in x0..=x1 {
                for z in z0..=z1 {
                    let Some(bucket) = grid.cells.get(&cell_key(x, z)) else {
                        continue;
                    };
                    // Rebuild inserts in rank order. A cached rectangle also
                    // guarantees rank == slot, including patched buckets.
                    let start = if grid.rectangles.is_empty() {
                        bucket.partition_point(|&j| grid.rank[j as usize] <= grid.rank[idx])
                    } else {
                        bucket.partition_point(|&j| j <= i)
                    };
                    for &j in &bucket[start..] {
                        let other = j as usize;
                        if self.stamps[other] == stamp {
                            continue;
                        }
                        highest = highest.max(j);
                        self.stamps[other] = stamp;
                        // Both lists are bounded before the rule can push.
                        if self.watch.len() == limit || self.extra.len() == limit {
                            return false;
                        }
                        let result = evaluate_pair(
                            i,
                            j,
                            grid.agents,
                            grid.positions,
                            grid.disp,
                            &mut self.allowance,
                            &mut self.watch,
                            &mut self.extra,
                            &mut self.report,
                        );
                        if let Some(row) = &mut row {
                            let at = (self.report.candidates - before - 1) as usize;
                            if at < NEIGHBOURS {
                                let slot = if at < INLINE {
                                    &mut row.neighbours[at]
                                } else {
                                    &mut overflow[local][at - INLINE]
                                };
                                *slot = Neighbour {
                                    slot: { let [a,b,c,_] = (j as u32).to_le_bytes(); [a,b,c] },
                                    result,
                                };
                            }
                        }
                    }
                }
            }
            // Publish only complete rows. Cancellation and overflow leave
            // the invalid sentinel intact, never a partial neighbour list.
            if let Some(row) = row {
                let found = self.report.candidates - before;
                if found <= NEIGHBOURS as u64 {
                    row.len = found as u16;
                }
            }
            // The source cannot be a neighbour of any later source.
            // Nonzero stamps now also identify both ends of every pair.
            if self.report.candidates != before {
                self.stamps[idx] = stamp;
            }
        }
        // Estimate the cost of the next search from logical work only.
        // Rechecking a sweep costs more than reading a cached result. Give
        // empty rows a cost too, and charge bucket lookup on a cache miss.
        self.work = order.len() as u64 * 6 + rebuilt * 16 + self.report.candidates * 5 + reused;
        self.report.candidates += reused;
        // Only canonical grids guarantee that the neighbour slot is
        // greater than the source. Other layouts need the full span.
        self.touched_end = if self.report.candidates == 0 {
            0
        } else if grid.rectangles.len() == n {
            highest as usize + 1
        } else {
            n
        };
        true
    }
}

// Earlier sources have more higher-ranked neighbours to test. Grow
// successive slices from about 60% to 140% of the mean. Contiguous
// boundaries preserve encounter order even for non-dense identities.
fn boundary(n: usize, r: usize, ranges: usize) -> usize {
    if n < AUTO_MIN {
        return n * r / ranges;
    }
    n * r * (3 * ranges + 2 * r) / (5 * ranges * ranges)
}

// Interpolate equal-work cuts within the previous blocks. Never split a
// source row, reorder a pair, or leave a worker without at least one row.
// The first pass, non-canonical inputs and retries use the original cuts.
fn partition(
    blocks: &[Block],
    previous: &[usize],
    n: usize,
    ranges: usize,
) -> [usize; MAX_RANGES] {
    let mut ends = [0; MAX_RANGES];
    if previous.len() != ranges || previous[ranges - 1] != n {
        for (i, end) in ends[..ranges].iter_mut().enumerate() {
            *end = boundary(n, i + 1, ranges);
        }
        return ends;
    }

    let blocks = &blocks[..ranges];
    let total: u64 = blocks.iter().map(|b| b.work).sum();
    let (mut prev, mut block, mut base, mut cost) = (0, 0, 0, 0);
    for (i, end) in ends[..ranges - 1].iter_mut().enumerate() {
        let target = total * (i + 1) as u64 / ranges as u64;
        while cost + blocks[block].work < target {
            cost += blocks[block].work;
            base = previous[block];
            block += 1;
        }
        let len = previous[block] - base;
        let offset = len as u64 * (target - cost) / blocks[block].work;
        *end = (base + offset as usize).clamp(prev + 1, n - (ranges - i - 1));
        prev = *end;
    }
    ends[ranges - 1] = n;
    ends
}

fn range_count(mode: Mode, n: usize, width: usize) -> usize {
    if mode == Mode::Serial
        || n < 2
        || n > MAX_AGENTS
        || width < 2
        || (mode == Mode::Auto && n < AUTO_MIN)
    {
        return 0;
    }
    let ceiling = block_limit(n);
    let ranges = (width.min(ceiling) * 2).min(ceiling);
    ranges.min(if mode == Mode::Auto { n / MIN_RANGE } else { n })
}

/// Returns the number of blocks with pending D3 pairs (zero if copied
/// to the serial list). On scratch exhaustion return None without touching
/// any output so the caller can restart the ordinary scan.
pub(super) fn parallel_grid(
    solver: &mut AgentContacts,
    agents: &[ContactAgent],
    positions: &[Vec3],
    report: &mut ContactReport,
) -> Option<usize> {
    let workers = &mut solver.workers;
    let n = solver.order.len();
    if workers.mode == Mode::Serial
        || n < 2
        || n > MAX_AGENTS
        || (workers.mode == Mode::Auto && n < AUTO_MIN)
    {
        return None;
    }
    let width = rayon::current_num_threads();
    let ranges = range_count(workers.mode, n, width);
    if ranges < 2 {
        return None;
    }

    // Retire excess blocks before growing any dense arrays, even on a
    // cancelled pass. Smaller subsequent ticks can reuse this layout.
    workers.peak_slots = workers.peak_slots.max(n);
    // Smaller pools need the old, deeper lists: reducing their capacity
    // without enough extra ranges would force dense ticks back to serial.
    let compact = workers.peak_slots > SMALL_MAX && width < MAX_RANGES / 2;
    if compact != workers.compact {
        workers.blocks.clear();
        workers.measured_ranges = 0;
        workers.compact = compact;
    }
    let (ceiling, limit) = if compact {
        (COMPACT_RANGES, MAX_PAIRS_PER_RANGE * MAX_RANGES / COMPACT_RANGES)
    } else {
        (block_limit(workers.peak_slots), MAX_PAIRS_PER_RANGE)
    };
    workers.blocks.truncate(ceiling);
    let ranges = ranges.min(ceiling);
    let order = &solver.order;
    #[cfg(test)]
    let limit = workers.forced_limit.unwrap_or(limit);
    if workers.blocks.len() < ranges {
        if workers
            .blocks
            .try_reserve_exact(ranges - workers.blocks.len())
            .is_err()
        {
            let _fallback = gwe_profiler::zone!("contacts/grid_fallback");
            gwe_profiler::plot("contacts/fallback", 1.0);
            return None;
        }
        workers.blocks.resize_with(ranges, Block::default);
    }
    let search = gwe_profiler::zone!("contacts/grid_search");
    let prepared = solver.next_rectangles.len() == n && workers.fixed.len() == n;
    let mut remaining = if n >= 8192
        && solver.rectangles.len() == n
        && workers.prepare_rows(n)
    {
        // The large-motion pass already refreshed these exact poses unless
        // patching failed and clear_rows discarded the cache.
        // Only exact old == proposed on BOTH steps is reusable. The movement
        // epsilon is unsuitable here, as is equality of cell coordinates.
        if !prepared {
            let _z = gwe_profiler::tracy_zone!("contacts/poses");
            for (i, (prev, flag)) in workers.fixed.iter_mut().zip(&mut workers.unchanged).enumerate() {
                update_pose(prev, flag, agents[i].old, positions[i]);
            }
        }
        &mut workers.rows[..]
    } else {
        &mut [][..]
    };
    let cached = !remaining.is_empty();
    let previous = if cached { workers.measured_ranges } else { 0 };
    let ends = partition(&workers.blocks, &workers.ends[..previous], n, ranges);
    let start_of = |r: usize| if r == 0 { 0 } else { ends[r - 1] };
    let grid = Grid {
        cells: &solver.cells,
        unchanged: &workers.unchanged,
        rectangles: &solver.rectangles,
        rank: &solver.rank,
        valid: &solver.valid,
        long: &solver.in_long,
        disp: &solver.disp,
        agents,
        positions,
    };
    let mut overflow = &mut workers.overflow[..remaining.len()];
    let mut slices: [(&mut [Row], &mut [Overflow]); MAX_RANGES] =
        std::array::from_fn(|_| (&mut [][..], &mut [][..]));
    for (r, (rows, tails)) in slices[..ranges].iter_mut().enumerate() {
        let count = (ends[r] - start_of(r)).min(remaining.len());
        (*rows, remaining) = remaining.split_at_mut(count);
        (*tails, overflow) = overflow.split_at_mut(count);
    }
    let blocks = &mut workers.blocks[..ranges];
    let timer = dispatch::Dispatch::begin();
    // Keep individual heavy ranges stealable until a worker starts them.
    let ok = dispatch::all_ranges(
        blocks.par_iter_mut().zip(slices).enumerate(),
        n > SMALL_MAX,
        |(r, (b, (rows, tails)))| {
            let start = timer.now();
            let slice = start_of(r)..ends[r];
            let result = b.search(&grid, &order[slice], rows, tails, limit);
            b.timing = timer.end(start);
            result
        },
    );
    drop(search);
    workers.measured_ranges = if ok && cached { ranges } else { 0 };
    workers.ends = ends;
    if !ok {
        // Some rows still describe the previous poses after cancellation.
        workers.fixed.clear();
    }
    // A failed range can cancel siblings, leaving stale samples in those slots.
    if ok {
        solver.grid_times = timer.finish(
            blocks.iter().map(|b| b.timing),
            dispatch::batch_names!("mt/grid"),
        );
        gwe_profiler::plot("contacts/input", n as f64);
        let longest = (0..ranges)
            .map(|r| ends[r] - start_of(r))
            .max()
            .unwrap_or(0);
        gwe_profiler::plot("contacts/max_range", longest as f64);
    }
    let watch = blocks.iter().map(|b| b.watch.len()).sum::<usize>();
    let extra = blocks.iter().map(|b| b.extra.len()).sum::<usize>();
    let parallel_extra = extra >= PARALLEL_EXTRA_MIN;
    if !ok
        || solver.watch.try_reserve_exact(watch).is_err()
        || (!parallel_extra && solver.watch_extra.try_reserve_exact(extra).is_err())
    {
        let _fallback = gwe_profiler::zone!("contacts/grid_fallback");
        gwe_profiler::plot("contacts/fallback", 1.0);
        return None;
    }
    #[cfg(test)]
    {
        workers.last_ranges = ranges;
    }
    gwe_profiler::plot("contacts/fallback", 0.0);
    gwe_profiler::plot("contacts/ranges", ranges as f64);
    let _merge = gwe_profiler::zone!("contacts/merge");
    for block in blocks.iter() {
        report.candidates += block.report.candidates;
        report.colliding += block.report.colliding;
        report.max_pen_before = report.max_pen_before.max(block.report.max_pen_before);
        solver.watch.extend_from_slice(&block.watch);
        if !parallel_extra {
            solver.watch_extra.extend_from_slice(&block.extra);
        }
    }
    // Each lane owns its destination slots. Fold the blocks in encounter
    // order, including for agents that occurred only as a neighbour.
    let canonical = grid.rectangles.len() == n;
    let reduce = |base: usize, allowance: &mut [f32], active: &mut [bool], budget: &mut [f32]| {
        let span = base..base + allowance.len();
        for (r, b) in blocks.iter().enumerate() {
            // Complete grids guarantee slot == rank. Each pair visits its
            // source and a strictly later neighbour, never an earlier slot.
            let first = if canonical { start_of(r).max(base) } else { base };
            if first >= span.end {
                break;
            }
            let end = b.touched_end.min(span.end);
            if end <= first {
                continue;
            }
            let local = first - base..end - base;
            for (dst, &x) in allowance[local.clone()].iter_mut().zip(&b.allowance[first..end]) {
                if x > *dst {
                    *dst = x;
                }
            }
            for (dst, &x) in active[local].iter_mut().zip(&b.stamps[first..end]) {
                *dst |= x != 0;
            }
        }
        if solver.long_agents.is_empty() {
            fill_budgets(&solver.disp[span], allowance, budget);
        }
    };
    const CHUNK: usize = 2048;
    if n >= 8192 {
        let lanes = solver
            .allowance
            .par_chunks_mut(CHUNK)
            .zip(solver.in_pair.par_chunks_mut(CHUNK))
            .zip(solver.budget.par_chunks_mut(CHUNK))
            .enumerate();
        let merge = |(i, ((a, v), budget))| {
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/merge");
            reduce(i * CHUNK, a, v, budget);
        };
        // Keep individual output ranges stealable. Each range still visits
        // the input blocks in the original floating-point reduction order.
        if n > SMALL_MAX && width >= 8 {
            // Classify stationary endpoints while other workers merge
            // allowances. Neither job changes a pose or the watch prefix.
            if solver.components.can_prepare(solver.watch.len()) {
                rayon::join(
                    || solver.components.prepare_prefix(&solver.moved, &solver.watch, positions),
                    || dispatch::scoped_lanes(lanes, 1, merge),
                );
            } else {
                dispatch::scoped_lanes(lanes, 1, merge);
            }
        } else {
            lanes.for_each(merge);
        }
    } else {
        reduce(0, &mut solver.allowance, &mut solver.in_pair, &mut solver.budget);
    }
    // Keep ordered pairs separate from extra pairs until budgets are ready.
    Some(if parallel_extra { ranges } else { 0 })
}

#[inline]
pub(super) fn update_pose(previous: &mut Vec3, unchanged: &mut bool, old: Vec3, pos: Vec3) {
    let current = if old == pos { pos } else { Vec3::splat(f32::NAN) };
    *unchanged = *previous == current;
    *previous = current;
}

impl Workers {
    pub(super) fn prepare_rows(&mut self, n: usize) -> bool {
        // Keep space for arrivals without reallocating the entire row cache.
        let capacity = if n > self.overflow.capacity() { n.saturating_add(grid::ARRIVAL_SLOTS).min(MAX_AGENTS) } else { n };
        if self.fixed.try_reserve_exact(capacity.saturating_sub(self.fixed.len())).is_err()
            || self.unchanged.try_reserve_exact(capacity.saturating_sub(self.unchanged.len())).is_err()
            || self.rows.try_reserve_exact(capacity.saturating_sub(self.rows.len())).is_err()
            || self.overflow.try_reserve_exact(capacity.saturating_sub(self.overflow.len())).is_err()
        {
            return false;
        }
        self.rows.resize(n, Row::EMPTY);
        self.overflow.resize(n, [EMPTY_SLOT; NEIGHBOURS - INLINE]);
        let invalid = Vec3::splat(f32::NAN);
        self.fixed.resize(n, invalid);
        self.unchanged.resize(n, false);
        true
    }

    pub(super) fn motion_poses(&mut self, n: usize) -> Option<(&mut [Vec3], &mut [bool])> {
        (self.fixed.len() == n && self.unchanged.len() == n)
            .then_some((&mut self.fixed, &mut self.unchanged))
    }

    pub(super) fn compact_departures(&mut self, map: &[u32], n: usize) {
        self.measured_ranges = 0;
        // Patch disjoint rows before shifting any storage. Rebuild only
        // lists that actually referenced a departed slot.
        self.rows.par_iter_mut().zip(self.overflow.par_iter_mut())
            .with_min_len(512)
            .for_each(|(row, overflow)| {
                if row.len == INVALID { return; }
                let len = row.len as usize;
                for entry in row.neighbours.iter_mut().chain(overflow).take(len) {
                    let [a, b, c] = entry.slot;
                    let mapped = map[u32::from_le_bytes([a, b, c, 0]) as usize];
                    if mapped == u32::MAX {
                        row.len = INVALID;
                        break;
                    }
                    let [a, b, c, _] = mapped.to_le_bytes();
                    entry.slot = [a, b, c];
                }
            });
        // Overflow storage is 432 bytes per source but only the live
        // suffix of a long row is meaningful. A single departure near
        // the front used to copy up to 42 MiB of mostly unused tails.
        // Destinations precede sources, so walk forward before shifting
        // the row lengths. Stale bytes are never read beyond row.len.
        let mut start = 0;
        for end in 0..=map.len() {
            if end < map.len() && map[end] != u32::MAX { continue; }
            if start < end && map[start] as usize != start {
                let to = map[start] as usize;
                for (offset, row) in self.rows[start..end].iter().enumerate() {
                    let len = row.len as usize;
                    if len > INLINE && row.len != INVALID {
                        let from = start + offset;
                        let (before, src) = self.overflow.split_at_mut(from);
                        let used = len - INLINE;
                        before[to + offset][..used].copy_from_slice(&src[0][..used]);
                    }
                }
                self.fixed.copy_within(start..end, to);
                self.rows.copy_within(start..end, to);
            }
            start = end + 1;
        }
        self.rows.truncate(n);
        self.overflow.truncate(n);
        self.fixed.truncate(n);
        self.unchanged.truncate(n);
    }

    pub(super) fn clear_rows(&mut self) {
        self.measured_ranges = 0;
        self.rows.clear();
        self.overflow.clear();
        self.fixed.clear();
    }

    // Only earlier sources can observe a changed slot in their scans.
    // The slot's own row changes even if the new cells are empty.
    pub(super) fn changed_cell(&mut self, slot: u32, earlier: &[u32]) {
        if !self.rows.is_empty() {
            self.rows[slot as usize].len = INVALID;
            for &i in earlier {
                self.rows[i as usize].len = INVALID;
            }
        }
    }

    pub(super) fn allows_parallel_motion(&self) -> bool {
        self.mode != Mode::Serial
    }

    // All allowances, including the long-motion fallback, must be final
    // before filtering. Keep each block in encounter order and append
    // survivors only after all regular watch pairs have been emitted.
    pub(super) fn append_extra(
        &mut self,
        ranges: usize,
        positions: &[Vec3],
        budget: &[f32],
        watch: &mut Vec<(u32, u32)>,
    ) {
        let _z = gwe_profiler::zone!("contacts/filter_extra");
        let blocks = &mut self.blocks[..ranges];
        dispatch::for_each_lane(blocks.par_iter_mut(), |b| {
            let _z = gwe_profiler::tracy_zone!(rayon, "worker/contacts/filter_extra");
            b.extra.retain(|&pair| can_close(pair, positions, budget));
        });
        for block in blocks {
            watch.extend_from_slice(&block.extra);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_physics::{BodyDesc, ColliderShape};
    use gwe_physics_rapier::RapierPhysicsWorld;

    fn world() -> RapierPhysicsWorld {
        let mut world = RapierPhysicsWorld::new();
        for (center, half) in [
            (Vec3::new(0., -0.5, 0.), Vec3::new(120., 0.5, 120.)),
            (Vec3::new(3., 1., 0.), Vec3::new(0.1, 1., 1.5)),
        ] {
            world
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(half.x, half.y, half.z))
                        .at(center),
                )
                .unwrap();
        }
        world.step(1. / 60.);
        world
    }

    #[test]
    fn arrival_reuses_dense_worker_arrays() {
        for n in [50_000, 100_030] {
            let mut values = Vec::new();
            assert!(prepare(&mut values, n, 0, 0u16));
            let capacity = values.capacity();
            values.fill(1);
            assert!(prepare(&mut values, n + 1, n / 2, 0));
            assert_eq!(values.capacity(), capacity);
            assert_eq!(values.len(), n + 1);
            assert!(values[n / 2..].iter().all(|&x| x == 0));
        }
    }

    #[test]
    fn arrival_after_prime_preserves_exact_pairs() {
        let n = 32_768;
        let mut rows = scene(n + 2, 1.8);
        for (i, row) in rows.iter_mut().enumerate() {
            row.id = i as u32;
            row.proposed = row.old;
        }
        let world = world();
        let mut cached = AgentContacts::new();
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let poses: Vec<_> = rows[..n].iter().map(|r| r.old).collect();
        pool.install(|| cached.prime(&rows[..n], &poses));
        let ptr = cached.workers.overflow.as_ptr();
        assert!(cached.next_rectangles.capacity() >= n + 2);
        assert!(cached.order.capacity() >= n + 2);
        assert!(cached.rank.capacity() >= n + 2);
        assert!(cached.stamp.capacity() >= n + 2);
        for block in &cached.workers.blocks {
            assert!(block.stamps.capacity() >= n + 2);
            assert!(block.allowance.capacity() >= n + 2);
        }
        rows[n].old = rows[0].old + Vec3::X;
        rows[n].proposed = rows[0].old + Vec3::X * 0.1;
        rows[n+1].old = rows[1].old + Vec3::Z;
        rows[n+1].proposed = rows[1].old + Vec3::Z * 0.15;
        let expected = solve(&mut reference, &rows, &world);
        let got = pool.install(|| solve(&mut cached, &rows, &world));
        assert_eq!(cached.workers.overflow.as_ptr(), ptr);
        assert_eq!(expected, got);
        assert_eq!(reference.watch, cached.watch);
    }

    #[test]
    fn departures_copy_only_live_overflow_and_remap_in_order() {
        let n = NEIGHBOURS + 12;
        let mut workers = Workers::default();
        assert!(workers.prepare_rows(n));
        let mut map: Vec<_> = (0..n as u32).collect();
        let mut removed = 0;
        for (i, dst) in map.iter_mut().enumerate() {
            if matches!(i, 0 | 4 | 9) {
                *dst = u32::MAX;
                removed += 1;
            } else {
                *dst -= removed;
            }
        }
        let sentinel = [0xff; 3];
        workers.overflow[0].iter_mut().for_each(|entry| entry.slot = sentinel);
        for (i, len) in [(1, INLINE + 1), (2, NEIGHBOURS), (3, INLINE), (5, INLINE + 4)] {
            let row = &mut workers.rows[i];
            row.len = len as u16;
            for (k, entry) in row.neighbours.iter_mut()
                .chain(&mut workers.overflow[i]).take(len).enumerate()
            {
                entry.slot = [(k + 10) as u8, 0, 0];
            }
        }
        // Referencing a removed neighbour invalidates the entire row.
        workers.overflow[5][2].slot = [9, 0, 0];
        workers.compact_departures(&map, n - 3);
        assert_eq!(workers.overflow[0][1].slot, sentinel);
        assert_eq!(workers.rows[3].len, INVALID);
        for (i, len) in [(0, INLINE + 1), (1, NEIGHBOURS), (2, INLINE)] {
            assert_eq!(workers.rows[i].len as usize, len);
            for (k, entry) in workers.rows[i].neighbours.iter()
                .chain(&workers.overflow[i]).take(len).enumerate()
            {
                assert_eq!(entry.slot, [(k + 7) as u8, 0, 0]);
            }
        }
    }

    #[test]
    fn middle_departures_preserve_order_and_contacts() {
        let n = 32_800;
        // A uniformly packed lattice overflows the bounded worker pair lists
        // and exercises the serial fallback. Keep a few close pairs instead.
        let mut rows = scene(n, 1.8);
        for i in [3, 10, 53, 1024, 21000] {
            rows[i + 1].old = rows[i].old + Vec3::X * 0.65;
        }
        for (i, row) in rows.iter_mut().enumerate() {
            row.id = i as u32;
            row.proposed = row.old;
        }
        let world = world();
        let mut cached = AgentContacts::new();
        cached.workers.mode = Mode::Parallel;
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let poses: Vec<_> = rows.iter().map(|r| r.old).collect();
        pool.install(|| cached.prime(&rows, &poses));
        rows[10].proposed = rows[10].proposed + Vec3::X * 0.2;
        pool.install(|| solve(&mut cached, &rows, &world));
        for removed in [[0, 54, 21000], [10, 1024, 32796]] {
            for i in removed.into_iter().rev() {
                rows.remove(i);
            }
            rows[2].proposed = rows[2].proposed + Vec3::Z * 0.12;
            let expected = solve(&mut reference, &rows, &world);
            let got = pool.install(|| solve(&mut cached, &rows, &world));
            assert_eq!(expected, got);
            assert_eq!(reference.watch, cached.watch);
            assert_eq!(cached.previous_agents.len(), rows.len());
        }
    }

    fn scene(n: usize, spacing: f32) -> Vec<ContactAgent> {
        (0..n)
            .map(|k| {
                let old = Vec3::new((k % 41) as f32 * spacing, 0.92, (k / 41) as f32 * spacing);
                ContactAgent {
                    agent: k,
                    id: (k * 73 % n) as u32,
                    generation: (k % 7) as u32,
                    character: CharacterId(k as u32),
                    old,
                    proposed: old + Vec3::new(if k % 3 == 0 { 0.17 } else { -0.03 }, 0., 0.01),
                }
            })
            .collect()
    }

    fn solve(
        solver: &mut AgentContacts,
        input: &[ContactAgent],
        world: &RapierPhysicsWorld,
    ) -> (ContactReport, Vec<[u32; 3]>) {
        let mut end: Vec<_> = input.iter().map(|a| a.proposed).collect();
        let report = solver.resolve_game(world, input, &mut end);
        let mask = solver.corrected_slots();
        if !mask.is_empty() {
            assert_eq!(report.invalid_inputs, 0);
            for (slot, (a, &pos)) in input.iter().zip(&end).enumerate() {
                let changed = mask[slot / 64] & (1 << (slot % 64)) != 0;
                assert_eq!(changed, a.proposed != pos);
            }
        }
        (
            report,
            end.iter()
                .map(|p| [p.x.to_bits(), p.y.to_bits(), p.z.to_bits()])
                .collect(),
        )
    }

    #[test]
    fn stable_watch_order_and_positions_across_widths_and_reused_scratch() {
        let world = world();
        let mut cases = Vec::new();
        let mut mixed = scene(317, 0.53);
        mixed[4].proposed.x += 12000.;
        mixed[21].proposed.z -= 12000.;
        mixed[30].proposed.x = f32::NAN;
        mixed[34].old.y += 15.;
        mixed[34].proposed.y += 15.;
        cases.push(mixed.clone());
        mixed.reverse();
        cases.push(mixed);
        cases.push(scene(2049, 0.93));
        // Last lane has a single slot. Fold partial neighbour lists and
        // per-agent maxima in exactly the same order as the scalar pass.
        cases.push(scene(8193, 1.21));
        cases.push(scene(43, 0.23));
        let mut obstacles = scene(121, 0.31);
        for (i, a) in obstacles.iter_mut().enumerate() {
            if i % 5 != 0 {
                a.proposed = a.old;
            }
        }
        cases.push(obstacles);
        for width in [1, 2, 4, 8] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(width)
                .build()
                .unwrap();
            let mut reference = AgentContacts::new();
            reference.workers.mode = Mode::Serial;
            reference.test_component_mode(false);
            let mut actual = AgentContacts::new();
            actual.workers.mode = Mode::Parallel;
            actual.test_component_mode(true);
            let mut movers = AgentContacts::new();
            movers.workers.mode = Mode::Parallel;
            movers.test_movers();
            for input in &cases {
                let serial = solve(&mut reference, input, &world);
                assert_eq!(serial, pool.install(|| solve(&mut movers, input, &world)));
                reference.test_grid_equivalence(&movers);
                let result = pool.install(|| solve(&mut actual, input, &world));
                assert_eq!(actual.workers.last_ranges > 0, width > 1);
                assert_eq!(serial, result);
                assert_eq!(reference.watch, actual.watch);
                assert_eq!(reference.allowance, actual.allowance);
                assert_eq!(reference.in_pair, actual.in_pair);
                assert_eq!(reference.budget, actual.budget);
                let mut unique = std::collections::BTreeSet::new();
                for &(i, j) in &actual.watch {
                    assert!(actual.rank[i as usize] < actual.rank[j as usize]);
                    assert!(unique.insert((i, j)));
                }
            }
            solve(&mut actual, &[], &world);
            let cleared = actual.scratch_stats();
            assert_eq!((cleared.active_cells, cleared.watch_len), (0, 0));
            assert_eq!(actual.workers.last_ranges, 0);
        }
    }

    #[test]
    fn large_extra_filter_keeps_stable_order_with_long_sweeps_and_reuse() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(8).build().unwrap();
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let mut actual = AgentContacts::new();
        actual.workers.mode = Mode::Parallel;
        let mut crowded = scene(12_000, 0.8);
        // Long fallback pairs also contribute to the final per-agent budgets.
        crowded[42].old.x -= 12000.;
        for input in [&crowded[..], &crowded[..213], &crowded[..]] {
            let positions: Vec<_> = input.iter().map(|a| a.proposed).collect();
            let expected = reference.collect_pairs(input, &positions);
            let result = pool.install(|| actual.collect_pairs(input, &positions));
            assert_eq!(expected.long_moves, 1);
            assert_eq!(expected, result);
            assert!(actual.workers.last_ranges > 0);
            assert_eq!(reference.watch, actual.watch);
            assert_eq!(reference.budget, actual.budget);
            assert_eq!(reference.in_pair, actual.in_pair);
            if input.len() == crowded.len() {
                assert!(reference.watch_extra.capacity() >= PARALLEL_EXTRA_MIN);
                assert!(actual.watch_extra.capacity() < PARALLEL_EXTRA_MIN);
            }
        }
    }

    #[test]
    fn aborted_ranges_restart_before_any_output_is_committed() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let world = world();
        let input = scene(117, 0.31);
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let expected = solve(&mut reference, &input, &world);
        let mut actual = AgentContacts::new();
        actual.workers.mode = Mode::Parallel;
        actual.workers.forced_limit = Some(8);
        let replay = pool.install(|| solve(&mut actual, &input, &world));
        assert_eq!(actual.workers.last_ranges, 0);
        assert_eq!(replay, expected);
        assert_eq!(reference.watch, actual.watch);
        actual.workers.forced_limit = None;
        assert_eq!(
            pool.install(|| solve(&mut actual, &input, &world)),
            expected
        );
        assert!(actual.workers.last_ranges > 0);
    }

    #[test]
    fn large_grid_reuses_bounded_scratch_across_population_changes() {
        let world = world();
        let pool = rayon::ThreadPoolBuilder::new().num_threads(16).build().unwrap();
        let small = rayon::ThreadPoolBuilder::new().num_threads(12).build().unwrap();
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let mut actual = AgentContacts::new();
        actual.workers.mode = Mode::Auto;
        for (n, expected) in [
            (SMALL_MAX, 32),
            (SMALL_MAX + 1, 32),
            (50_000, 31),
            (50_000, 24),
            (50_000, 31),
            (MAX_AGENTS, 24),
            (MAX_AGENTS, 27),
            (MAX_AGENTS + 1, 0),
            (SMALL_MAX - 1, 27),
            (50_000, 27),
        ] {
            let pool = if expected == 24 { &small } else { &pool };
            let input = scene(n, 2.0);
            let serial = solve(&mut reference, &input, &world);
            let parallel = pool.install(|| solve(&mut actual, &input, &world));
            assert_eq!(serial, parallel, "population {n}");
            let (ranges, bytes) = reference.test_grid_equivalence(&actual);
            assert_eq!(ranges, expected, "population {n}");
            assert!(bytes <= 23 * 1024 * 1024, "{bytes} bytes at {n}");
        }
    }

    #[test]
    fn neighbour_prefix_and_overflow_follow_the_same_source_across_rebuilds() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let mut actual = AgentContacts::new();
        actual.workers.mode = Mode::Parallel;
        let mut input = scene(8192, 4.);
        for (i, a) in input.iter_mut().enumerate() {
            a.id = i as u32;
        }
        let start = Vec3::new(-50., 0.92, 0.);
        for count in [INLINE, INLINE + 1, NEIGHBOURS, NEIGHBOURS + 1, INLINE - 1] {
            for (i, agent) in input[..=NEIGHBOURS + 1].iter_mut().enumerate() {
                agent.old = if i <= count { start } else { start - Vec3::X * (i as f32 * 4.) };
            }
            // First rebuild and then reuse. Exercise motion on both sides
            // of the boundary, including the last slot of a full row.
            for k in [0, INLINE, count] {
                let mut ends: Vec<_> = input.iter().map(|a| a.old).collect();
                ends[k].z += 0.1;
                let expected = reference.collect_pairs(&input, &ends);
                let result = pool.install(|| actual.collect_pairs(&input, &ends));
                assert_eq!(expected, result);
                reference.test_grid_equivalence(&actual);
                assert!(actual.workers.last_ranges > 0);
                let len = if count > NEIGHBOURS { INVALID } else { count as u16 };
                assert_eq!(actual.workers.rows[0].len, len);
            }
        }
    }

    #[test]
    fn neighbour_rows_follow_cell_changes_and_discard_partial_results() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let mut actual = AgentContacts::new();
        actual.workers.mode = Mode::Parallel;
        let mut input = scene(SMALL_MAX, 3.);
        for (i, a) in input.iter_mut().enumerate() {
            a.id = i as u32;
        }
        let last = input.len() - 1;
        let origin = input[0].old;
        for step in 0..10 {
            match step {
                // Add and remove a later neighbour of an unchanged source.
                1 => input[last].old = origin,
                2 => input[last].old = origin + Vec3::new(100., 0., 0.),
                3 => input[0].old = input[last].old,
                4 => {
                    let group = input[last].old;
                    for a in &mut input[1..=NEIGHBOURS + 1] {
                        a.old = group;
                    }
                }
                5 => actual.workers.forced_limit = Some(2),
                6 => actual.workers.forced_limit = None,
                7 => input.swap(0, last),
                8 => input.swap(0, last),
                _ => {}
            }
            let ends: Vec<_> = input
                .iter()
                .map(|a| a.old + Vec3::new(0., 0., 0.1))
                .collect();
            let expected = reference.collect_pairs(&input, &ends);
            let result = pool.install(|| actual.collect_pairs(&input, &ends));
            assert_eq!(expected, result, "step {step}");
            reference.test_grid_equivalence(&actual);
            assert_eq!(actual.workers.last_ranges == 0, step == 5);
            if step == 7 {
                assert!(actual.workers.rows.is_empty());
            } else {
                assert_eq!(actual.workers.rows.len(), input.len());
                assert_eq!(actual.workers.rows[0].len == INVALID, step >= 4);
            }
        }
    }

    #[test]
    fn reduction_keeps_earlier_slots_when_rank_differs_from_slot() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(8).build().unwrap();
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let mut actual = AgentContacts::new();
        actual.workers.mode = Mode::Parallel;
        let mut input = scene(8193, 5.);
        // An overlap in the first chunk and a neighbour in the short tail.
        // On the second pass the first two slots belong to the last block.
        input[1].old = input[0].old;
        input[8192].old = input[2047].old;
        for reverse in [false, true, false, false] {
            // Poison even the unreachable prefix. Cuts can move across
            // reduction chunks, and a non-canonical pass must reset all of it.
            for b in &mut actual.workers.blocks {
                b.stamps.fill(u16::MAX);
                b.allowance.fill(f32::MAX);
            }
            for (i, a) in input.iter_mut().enumerate() {
                a.id = if reverse { 8192 - i } else { i } as u32;
            }
            let ends: Vec<_> = input.iter().map(|a| a.old + Vec3::X * 0.1).collect();
            let expected = reference.collect_pairs(&input, &ends);
            let result = pool.install(|| actual.collect_pairs(&input, &ends));
            assert_eq!(expected, result);
            reference.test_grid_equivalence(&actual);
            assert!(actual.workers.last_ranges > 1);
            assert_eq!(actual.rectangles.is_empty(), reverse);
            assert!(actual.allowance[0] > 0. && actual.allowance[8192] > 0.);
        }
    }

    #[test]
    fn cached_overlaps_rebuild_allowances_across_inline_and_overflow_slots() {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        let mut serial = AgentContacts::new();
        serial.workers.mode = Mode::Serial;
        let mut cached = AgentContacts::new();
        cached.workers.mode = Mode::Parallel;
        let mut agents = scene(8192, 4.);
        for (i, a) in agents.iter_mut().enumerate() {
            a.id = i as u32;
            if i <= INLINE + 4 {
                a.old = Vec3::new(i as f32 * 0.01, 0., 0.);
            }
        }
        let last = INLINE + 4;
        // Put the deepest penetration at the end of the overflow slice.
        agents[last].old = agents[0].old;
        for tick in 0..6 {
            if tick == 2 {
                agents[last].old.y = 5.;
            }
            if tick == 4 {
                agents[1].old.x = 0.4;
            }
            let mut ends: Vec<_> = agents.iter().map(|a| a.old).collect();
            ends[100].z += 0.1;
            let expected = serial.collect_pairs(&agents, &ends);
            let actual = pool.install(|| cached.collect_pairs(&agents, &ends));
            assert_eq!(expected, actual);
            serial.test_grid_equivalence(&cached);
            assert!(cached.workers.last_ranges > 0);
            assert!(cached.workers.rows[0].len as usize > INLINE);
            if tick > 0 {
                assert!(cached.workers.unchanged[0] && cached.workers.unchanged[2]);
            }
            assert_eq!(cached.allowance[0], MIN_SEPARATION - match tick {
                0 | 1 => 0.,
                2 | 3 => 0.01,
                _ => 0.02,
            });
        }
    }

    #[test]
    fn exact_stationary_pairs_recheck_sub_epsilon_moves_and_budget_changes() {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        let mut reference = AgentContacts::new();
        reference.workers.mode = Mode::Serial;
        let mut actual = AgentContacts::new();
        actual.workers.mode = Mode::Parallel;
        let mut agents = scene(8192, 4.);
        for (i, a) in agents.iter_mut().enumerate() {
            a.id = i as u32;
        }
        let edge = MIN_SEPARATION + MAX_CORRECTION_M;
        let x = f32::from_bits(edge.to_bits() - 1);
        assert!(edge - x < MOVED_EPS);
        agents[1].old.x = edge;
        agents[2].old.x = 0.1;
        agents[3].old.x = 1.65;
        agents[4].old.x = 0.;
        agents[4].old.y = 5.;
        for step in 0..10 {
            if step == 3 {
                agents[1].old.x = x;
            }
            if step == 5 {
                agents[4].old.y = agents[0].old.y;
                agents[2].old.x = 1.2;
                actual.workers.forced_limit = Some(1);
            }
            if step == 6 {
                actual.workers.forced_limit = None;
            }
            let mut ends: Vec<_> = agents.iter().map(|a| a.old).collect();
            ends[20].z += 0.1; // keep the grid active
            if step == 2 {
                ends[1].x = x;
            }
            if step == 8 {
                ends[0].x += 0.12;
            }
            let expected = reference.collect_pairs(&agents, &ends);
            let result = pool.install(|| actual.collect_pairs(&agents, &ends));
            assert_eq!(expected, result, "step {step}");
            reference.test_grid_equivalence(&actual);
            assert_eq!(actual.workers.last_ranges == 0, step == 5);
            if step == 1 || step == 2 {
                assert_eq!(actual.workers.unchanged[1], step == 1);
            }
            if step == 6 {
                assert!(!actual.workers.unchanged.iter().any(|&v| v));
            }
        }
    }

    #[test]
    fn work_cuts_stay_ordered_across_skew_and_layout_changes() {
        let n = MAX_AGENTS;
        let ranges = block_limit(n);
        let mut blocks: Vec<_> = (0..ranges).map(|_| Block::default()).collect();
        let initial = partition(&blocks, &[], n, ranges);
        for heavy in [0, ranges / 2, ranges - 1] {
            for (i, b) in blocks.iter_mut().enumerate() {
                b.work = if i == heavy { 1_000_000_000 } else { 6 };
            }
            let ends = partition(&blocks, &initial[..ranges], n, ranges);
            assert_eq!(ends[ranges - 1], n);
            assert!(ends[0] > 0);
            assert!(ends[..ranges].windows(2).all(|p| p[0] < p[1]));
            assert!(ends[..ranges].iter().all(|&end| end <= n));
            let start = if heavy == 0 { 0 } else { initial[heavy - 1] };
            assert!(ends[ranges / 2] > start && ends[ranges / 2] < initial[heavy]);
            assert_eq!(partition(&blocks, &ends[..ranges - 1], n, ranges), initial);
            assert_eq!(
                partition(&blocks, &ends[..ranges], n - 1, ranges),
                partition(&blocks, &[], n - 1, ranges)
            );
        }
    }

    #[test]
    fn weighted_ranges_cover_population_and_keep_the_last_slot() {
        for n in [2, AUTO_MIN - 1, AUTO_MIN, SMALL_MAX, 50_000, MAX_AGENTS] {
            for ranges in 2..=MAX_RANGES.min(n) {
                let mut start = boundary(n, 0, ranges);
                assert_eq!(start, 0);
                for r in 1..=ranges {
                    let end = boundary(n, r, ranges);
                    assert!(end > start && end - start <= MAX_AGENTS);
                    start = end;
                }
                assert_eq!(start, n);
            }
        }
    }

    #[test]
    fn auto_and_hard_limits() {
        assert_eq!(range_count(Mode::Auto, AUTO_MIN - 1, 24), 0);
        assert_eq!(range_count(Mode::Auto, AUTO_MIN, 24), AUTO_MIN / MIN_RANGE);
        assert_eq!(range_count(Mode::Parallel, MAX_AGENTS + 1, 24), 0);
        assert_eq!(
            range_count(Mode::Parallel, SMALL_MAX, usize::MAX),
            MAX_RANGES
        );
        assert_eq!(range_count(Mode::Auto, SMALL_MAX + 1, 24), 32);
        assert_eq!(range_count(Mode::Auto, 50_000, 24), 31);
        assert_eq!(range_count(Mode::Parallel, MAX_AGENTS, usize::MAX), 27);
        assert_eq!(range_count(Mode::Auto, MAX_AGENTS + 1, 24), 0);
        assert_eq!(range_count(Mode::Serial, 10000, 24), 0);
    }
}

#[cfg(test)]
impl AgentContacts {
    pub(crate) fn test_grid_mode(&mut self, parallel: bool) {
        self.workers.mode = if parallel {
            Mode::Parallel
        } else {
            Mode::Serial
        };
    }

    pub(crate) fn test_grid_equivalence(&self, other: &Self) -> (usize, usize) {
        assert_eq!(self.watch, other.watch);
        assert_eq!(self.in_pair, other.in_pair);
        assert_eq!(self.allowance, other.allowance);
        assert_eq!(self.budget, other.budget);
        let bytes = other
            .workers
            .blocks
            .iter()
            .map(|b| {
                b.stamps.capacity() * 2
                    + b.allowance.capacity() * 4
                    + (b.watch.capacity() + b.extra.capacity()) * 8
            })
            .sum();
        (other.workers.last_ranges, bytes)
    }
}
