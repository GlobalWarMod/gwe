//! Static level cover and a bounded snapshot of nearby moving rain blockers.

use glam::{Quat, Vec3, Vec4};

const MAX_BOXES: usize = 8;
pub(crate) const DYNAMIC_FLOATS: usize = 4 + 16 * MAX_BOXES;

#[derive(Default)]
pub(crate) struct DynamicCover {
    boxes: [(Vec3, Vec3, Quat); MAX_BOXES],
    count: usize,
}

impl DynamicCover {
    // Replace the entire list, including sleeping bodies. Rank by distance to
    // the actual box so a wide canopy above the viewer beats a distant prop.
    pub fn replace(&mut self, eye: Vec3, boxes: impl Iterator<Item = (Vec3, Vec3, Quat)>) {
        self.count = 0;
        let mut distances = [32.0f32.powi(2); MAX_BOXES];
        for (center, half, rotation) in boxes {
            if !center.is_finite()
                || !half.is_finite()
                || half.min_element() <= 0.
                || !rotation.is_normalized()
            {
                continue;
            }
            let local = rotation.conjugate() * (eye - center);
            let d2 = (local.abs() - half).max(Vec3::ZERO).length_squared();
            let slot = distances.partition_point(|d| *d <= d2);
            if slot < MAX_BOXES {
                distances.copy_within(slot..MAX_BOXES - 1, slot + 1);
                self.boxes.copy_within(slot..MAX_BOXES - 1, slot + 1);
                distances[slot] = d2;
                self.boxes[slot] = (center, half, rotation);
                self.count = (self.count + 1).min(MAX_BOXES);
            }
        }
    }

    // Each row maps world offsets into the unit box. All fragments cast
    // parallel rays, so their reciprocal local directions can be shared.
    pub fn pack(&self, out: &mut [f32], upwind: Vec3, gain: f32) {
        out.fill(0.);
        if gain <= 0. || !gain.is_finite() || !upwind.is_finite() {
            return;
        }
        out[0] = self.count as f32;
        out[1] = gain.min(1.);
        let slots = out[4..].chunks_exact_mut(16);
        for (&(center, half, q), dst) in self.boxes[..self.count].iter().zip(slots) {
            dst[..4].copy_from_slice(&center.extend(half.length()).to_array());
            for ((axis, h), row) in [Vec3::X, Vec3::Y, Vec3::Z].into_iter()
                .zip(half.to_array()).zip(dst[4..].chunks_exact_mut(4))
            {
                let basis = (q * axis) / h;
                let slope = upwind.dot(basis);
                let inv = slope.abs().max(1e-8).recip().copysign(slope);
                row.copy_from_slice(&basis.extend(inv).to_array());
            }
        }
    }
}

const MIN_CELL_METRES: f32 = 0.5;
const MAX_EDGE: u32 = 1024;
const MAX_CELL_TESTS: u64 = 32_000_000;
const NO_ROOF: f32 = -1.0e20;
const RAIN_DEPTH: f32 = 0.025;
const RUNOFF_PASSES: usize = 12;

// Equal-area cells hold depth in metres. Exchange water across each shared
// edge using surface head, so a filled pocket can spill over a shallow sill.
fn runoff_depths(floors: &[f32], shore: Option<&[u8]>, width: usize, cell: f32) -> Vec<f32> {
    let active = |i: usize| floors[i] > NO_ROOF && shore.is_none_or(|water| water[i] == 0);
    let mut depth: Vec<f32> = (0..floors.len())
        .map(|i| if active(i) { RAIN_DEPTH } else { 0.0 })
        .collect();
    let mut next = depth.clone();
    for _ in 0..RUNOFF_PASSES {
        next.copy_from_slice(&depth);
        for i in 0..floors.len() {
            if !active(i) { continue; }
            let right = (i % width + 1 < width).then_some(i + 1);
            let down = (i + width < floors.len()).then_some(i + width);
            for j in [right, down].into_iter().flatten() {
                if !active(j) { continue; }
                let rise = floors[i] - floors[j];
                // Large steps in the top-down height field usually separate
                // roofs, walkways and the ground beneath them.
                if rise.abs() > cell * 0.75 { continue; }
                let head = rise + depth[i] - depth[j];
                let flow = (0.25 * head).clamp(-0.25 * depth[j], 0.25 * depth[i]);
                next[i] -= flow;
                next[j] += flow;
            }
        }
        std::mem::swap(&mut depth, &mut next);
    }
    depth
}

const RUNOFF_STEP: f32 = 0.25;
const LIVE: u8 = 1;
const EAST: u8 = 2;
const SOUTH: u8 = 4;
const CANOPY: u8 = 8;
const ROOFED_GROUND: u8 = 16;

struct SpillEdge {
    upper: u32,
    lower: u32,
    drop: f32,
}

pub(crate) struct RunoffField {
    links: Vec<u8>,
    depth: Vec<f32>,
    exposure: Vec<f32>,
    sheltered: Vec<usize>,
    east: Vec<f32>,
    south: Vec<f32>,
    elapsed: f32,
    peak: f32,
    lower: Option<Box<RunoffField>>,
    spill_edges: Option<Vec<SpillEdge>>,
    spans: Vec<Vec<std::ops::Range<usize>>>,
    live_rows: std::ops::Range<usize>,
    pending: std::ops::Range<usize>,
    pub(crate) optimized: bool,
}

impl RunoffField {
    pub fn new(cover: &RainCover, level: f32) -> Self {
        Self::for_layer(cover, level, false, false)
    }

    pub(crate) fn layered(cover: &RainCover, level: f32, enabled: bool) -> Self {
        let Some(_) = cover.ground.as_ref().filter(|_| enabled) else {
            return Self::new(cover, level);
        };
        let mut upper = Self::for_layer(cover, level, false, true);
        upper.lower = Some(Box::new(Self::for_layer(cover, level, true, true)));
        upper
    }

    pub(crate) fn has_lower(&self) -> bool {
        self.lower.is_some()
    }

    fn for_layer(cover: &RainCover, level: f32, lower: bool, layered: bool) -> Self {
        let tops = cover.runoff_floors();
        let floors = if lower { cover.ground.as_deref().unwrap().as_slice() } else { tops };
        let width = cover.size[0] as usize;
        let active = |i: usize| {
            if floors[i] <= NO_ROOF { return false; }
            if layered {
                let ground = cover.ground.as_ref().unwrap();
                if !lower && ground[i] == tops[i] { return false; }
                let over_water = cover.shore.as_ref().is_some_and(|water| water[i] != 0);
                if over_water {
                    let run = cover.water_runs.partition_point(|&(start, _)| start <= i as u32);
                    return run.checked_sub(1).is_some_and(|r| floors[i] > cover.water_runs[r].1 + 0.025);
                }
                return true;
            }
            cover.shore.as_ref().is_none_or(|water| water[i] == 0)
        };
        let max_step = 0.75 / cover.grid[2];
        let connected = |i: usize, j: usize| active(j) && (floors[i] - floors[j]).abs() <= max_step;
        let mut links = vec![0; floors.len()];
        let mut depth = vec![0.0; floors.len()];
        let mut exposure = vec![0.0; floors.len()];
        // Disconnected edges carry a sentinel outside the range of valid rises.
        let mut east = vec![f32::INFINITY; floors.len()];
        let mut south = vec![f32::INFINITY; floors.len()];
        let peak = RAIN_DEPTH * level;
        for (i, flag) in links.iter_mut().enumerate() {
            if !active(i) { continue; }
            *flag = LIVE;
            if i % width + 1 < width && connected(i, i + 1) {
                *flag |= EAST;
                east[i] = floors[i] - floors[i + 1];
            }
            if i + width < floors.len() && connected(i, i + width) {
                *flag |= SOUTH;
                south[i] = floors[i] - floors[i + width];
            }
            if cover.heights[i] - floors[i] > cover.grid[3] { *flag |= CANOPY; }
            if lower && tops[i] - floors[i] > cover.grid[3] { *flag |= ROOFED_GROUND; }
            exposure[i] = static_exposure(*flag);
            depth[i] = peak * if *flag & ROOFED_GROUND != 0 { 0.0 } else { 1.0 };
        }
        let spans: Vec<_> = links.chunks_exact(width).map(live_spans).collect();
        let start = spans.iter().position(|row| !row.is_empty()).unwrap_or(0);
        let end = spans.iter().rposition(|row| !row.is_empty()).map_or(0, |y| y + 1);
        Self {
            live_rows: start..end,
            pending: 0..spans.len(),
            optimized: true,
            spans,
            links, depth, exposure, sheltered: Vec::new(), east, south, elapsed: 0.0, peak,
            lower: None, spill_edges: None,
        }
    }

    pub fn advance(
        &mut self,
        cover: &RainCover,
        rain: f32,
        dt: f32,
        fill: f32,
        dry: f32,
        spill: bool,
        shelter: Option<(&DynamicCover, Vec3, f32)>,
    ) -> bool {
        let Some(mut lower) = self.lower.take() else {
            return self.advance_layer(cover, false, rain, dt, fill, dry, shelter);
        };
        let previous_phase = self.elapsed;
        lower.elapsed = previous_phase;
        // Only dispatch on fixed ticks. The layers do not exchange any
        // volume until both workers have finished routing their own grid.
        let parallel = self.optimized && self.depth.len() >= 65536 && dt > 0.0 && dt.is_finite()
            && previous_phase + dt.min(RUNOFF_STEP) >= RUNOFF_STEP
            && (rain > 0.0 || (self.peak > 0.0 && lower.peak > 0.0))
            && rayon::current_num_threads() > 1;
        let mut upper_step = || self.advance_layer(cover, false, rain, dt, fill, dry, shelter);
        let mut lower_step = || lower.advance_layer(cover, true, rain, dt, fill, dry, shelter);
        let (upper_changed, lower_changed) = if parallel {
            rayon::join(upper_step, lower_step)
        } else {
            (upper_step(), lower_step())
        };
        if rain <= 0.0 && !upper_changed && self.elapsed == previous_phase {
            self.elapsed = lower.elapsed;
        }
        if spill && upper_changed && self.peak > 0.0 {
            let edges = self.spill_edges.get_or_insert_with(|| {
                Self::spill_edges(cover, &self.links, &lower.links)
            });
            // Process only cached ledges, leaving full-grid routing to each layer.
            // The upper peak remains a conservative bound until its next step.
            for source in edges.chunk_by(|a, b| a.upper == b.upper) {
                let depth = &mut self.depth[source[0].upper as usize];
                let limit = *depth * 0.25 / source.len() as f32;
                if limit == 0.0 {
                    continue;
                }
                for edge in source {
                    let ground = &mut lower.depth[edge.lower as usize];
                    let head = edge.drop + *depth - *ground;
                    let flow = (head * 0.25).clamp(0.0, limit);
                    // Deposit the depth actually removed from the source.
                    let remaining = *depth - flow;
                    *ground += *depth - remaining;
                    if remaining != *depth && lower.pending.is_empty() {
                        lower.pending = lower.live_rows.clone();
                    }
                    *depth = remaining;
                    lower.peak = lower.peak.max(*ground);
                }
            }
        }
        self.lower = Some(lower);
        upper_changed || lower_changed
    }

    fn spill_edges(cover: &RainCover, upper: &[u8], lower: &[u8]) -> Vec<SpillEdge> {
        let tops = cover.runoff_floors();
        let ground = cover.ground.as_ref().unwrap();
        let width = cover.size[0] as usize;
        let mut edges = Vec::new();
        for (i, &flags) in upper.iter().enumerate() {
            if flags & LIVE == 0 {
                continue;
            }
            let x = i % width;
            let neighbours = [
                (x > 0).then(|| i - 1),
                (x + 1 < width).then_some(i + 1),
                i.checked_sub(width),
                (i + width < upper.len()).then_some(i + width),
            ];
            for j in neighbours.into_iter().flatten() {
                let drop = tops[i] - ground[j];
                if lower[j] & LIVE != 0 && tops[j] == ground[j] && drop > cover.grid[3] {
                    edges.push(SpillEdge { upper: i as u32, lower: j as u32, drop });
                }
            }
        }
        edges
    }

    fn advance_layer(
        &mut self,
        cover: &RainCover,
        lower: bool,
        rain: f32,
        dt: f32,
        fill: f32,
        dry: f32,
        shelter: Option<(&DynamicCover, Vec3, f32)>,
    ) -> bool {
        if dt <= 0.0 || !dt.is_finite() || (rain <= 0.0 && self.peak <= 0.0) {
            return false;
        }
        // Keep frame hitches from causing a burst of full-map passes.
        self.elapsed += dt.min(RUNOFF_STEP);
        if self.elapsed < RUNOFF_STEP { return false; }
        self.elapsed -= RUNOFF_STEP;
        for i in self.sheltered.drain(..) {
            self.exposure[i] = static_exposure(self.links[i]);
        }
        if let Some((moving, eye, gain)) = shelter {
            self.shade_moving(cover, lower, moving, eye, gain);
        }

        let supply = Vec4::splat(1.0 - (-RUNOFF_STEP / fill.max(0.05)).exp());
        let evaporation = Vec4::splat(1.0 - (-RUNOFF_STEP / dry.max(0.05)).exp());
        let rain = Vec4::splat(RAIN_DEPTH * rain.clamp(0.0, 1.0));
        self.route(cover.size[0] as usize, rain, supply, evaporation);
        if self.pending.is_empty() {
            self.pending = self.live_rows.clone();
        }
        true
    }

    fn shade_moving(&mut self, cover: &RainCover, lower: bool, moving: &DynamicCover, eye: Vec3, gain: f32) {
        let floors = if lower { cover.ground.as_deref().unwrap().as_slice() } else { cover.runoff_floors() };
        let [ox, oz, inv_cell, bias] = cover.grid;
        let width = cover.size[0] as usize;
        let to_cell = |p: Vec3| [(p.x - ox) * inv_cell, (p.z - oz) * inv_cell];
        for &(center, half, rotation) in &moving.boxes[..moving.count] {
            let extent = (rotation * Vec3::X).abs() * half.x
                + (rotation * Vec3::Y).abs() * half.y
                + (rotation * Vec3::Z).abs() * half.z;
            // Keep the 4 Hz update local even when a collider spans the map.
            let min = to_cell((center - extent).max(eye - Vec3::splat(24.0)));
            let max = to_cell((center + extent).min(eye + Vec3::splat(24.0)));
            let start = min.map(|v| (v - 0.5).ceil() as usize);
            let stop = [
                ((max[0] + 0.5).floor() as usize).min(width),
                ((max[1] + 0.5).floor() as usize).min(cover.size[1] as usize),
            ];
            let inverse = rotation.conjugate();
            let ray = inverse * Vec3::Y;
            let inv_ray = ray.abs().max(Vec3::splat(1e-8)).recip() * ray.signum();
            for z in start[1]..stop[1] {
                let pz = oz + (z as f32 + 0.5) / inv_cell;
                for x in start[0]..stop[0] {
                    let i = z * width + x;
                    let open = static_exposure(self.links[i]);
                    if self.links[i] & LIVE == 0 || self.exposure[i] < open
                        || floors[i] + bias >= center.y + extent.y
                    {
                        continue;
                    }
                    let px = ox + (x as f32 + 0.5) / inv_cell;
                    let local = inverse * (Vec3::new(px, floors[i], pz) - center);
                    let a = (-half - local) * inv_ray;
                    let b = (half - local) * inv_ray;
                    let enter = a.min(b).max_element();
                    let leave = a.max(b).min_element();
                    if enter > 0.005 && leave > enter {
                        // Positive exposure keeps an active cell drying in the SIMD pass.
                        self.exposure[i] = open * (1.0 - gain).max(f32::EPSILON);
                        self.sheltered.push(i);
                    }
                }
            }
        }
    }

    fn route(&mut self, width: usize, rain: Vec4, supply: Vec4, evaporation: Vec4) {
        // The current and following rows are replenished before computing
        // their shared flows. Once those flows are saved, overwrite the
        // current row; the next iteration needs only its saved south flows.
        let mut east_flow = [0.0; MAX_EDGE as usize + 1];
        let mut north_buffer = [0.0; MAX_EDGE as usize];
        let mut south_buffer = [0.0; MAX_EDGE as usize];
        let mut north_flow = &mut north_buffer[..width];
        let mut south_flow = &mut south_buffer[..width];
        let mut peak = Vec4::ZERO;
        let cutoff = Vec4::splat(if rain.x == 0.0 { 0.00005 } else { 0.0 });
        let mut rows = self.depth.chunks_exact_mut(width).zip(self.exposure.chunks_exact(width));
        let Some((mut row, exposure)) = rows.next() else { return; };
        for span in &self.spans[0] {
            replenish_row(&mut row[span.clone()], &exposure[span.clone()], rain, supply, evaporation);
        }
        for (y, (east, south)) in self.east.chunks_exact(width).zip(self.south.chunks_exact(width)).enumerate()
        {
            let mut below = rows.next();
            south_flow.fill(0.0);
            if let Some((below, exposure)) = &mut below {
                for span in &self.spans[y + 1] {
                    replenish_row(&mut below[span.clone()], &exposure[span.clone()], rain, supply, evaporation);
                }
            }
            for span in &self.spans[y] {
                let row = &mut row[span.clone()];
                let width = row.len();
                let north_flow = &north_flow[span.clone()];
                let south_flow = &mut south_flow[span.clone()];
                if let Some((below, _)) = &below {
                    runoff_flows(south_flow, row, &below[span.clone()], &south[span.clone()]);
                }
                // Span ends are disconnected. Clear the reused east sentinel.
                east_flow[width] = 0.0;
                let east_edges = width - 1;
                runoff_flows(&mut east_flow[1..width], &row[..east_edges], &row[1..],
                             &east[span.start..span.end - 1]);
                let (dst, tail) = row.as_chunks_mut::<4>();
                let north = north_flow.as_chunks::<4>().0;
                let west = east_flow[..width].as_chunks::<4>().0;
                let east = east_flow[1..=width].as_chunks::<4>().0;
                let south = south_flow.as_chunks::<4>().0;
                let vector_end = dst.len() * 4;
                for ((((dst, &north), &west), &east), &south) in
                    dst.iter_mut().zip(north).zip(west).zip(east).zip(south)
                {
                    // Match the original accumulation order for each cell.
                    let depth = Vec4::from_array(*dst) + Vec4::from_array(north) + Vec4::from_array(west)
                        - Vec4::from_array(east) - Vec4::from_array(south);
                    let depth = Vec4::select(depth.cmplt(cutoff), Vec4::ZERO, depth);
                    *dst = depth.to_array();
                    peak = peak.max(depth);
                }
                for (x, dst) in (vector_end..width).zip(tail) {
                    let depth = *dst + north_flow[x] + east_flow[x] - east_flow[x + 1] - south_flow[x];
                    *dst = if depth < cutoff.x { 0.0 } else { depth };
                    peak = peak.max(Vec4::splat(*dst));
                }
            }
            std::mem::swap(&mut north_flow, &mut south_flow);
            let Some((below, _)) = below else { break; };
            row = below;
        }
        self.peak = peak.max_element();
    }
    pub fn film(&self) -> f32 {
        let peak = self.lower.as_ref().map_or(self.peak, |lower| self.peak.max(lower.peak));
        0.08 * (peak / RAIN_DEPTH).clamp(0.0, 1.0)
    }
}

// Keep short gaps inside SIMD runs. No flow can cross an inactive cell.
fn live_spans(links: &[u8]) -> Vec<std::ops::Range<usize>> {
    let mut spans = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for (x, flags) in links.iter().enumerate() {
        if flags & LIVE == 0 { continue; }
        if end == 0 || x - end >= 32 {
            if end != 0 { spans.push(start..end); }
            start = x;
        }
        end = x + 1;
    }
    if end != 0 { spans.push(start..end); }
    spans
}

fn static_exposure(flags: u8) -> f32 {
    if flags & ROOFED_GROUND != 0 { f32::EPSILON }
    else if flags & CANOPY != 0 { 0.68 }
    else { 1.0 }
}

#[inline]
fn replenish_row(row: &mut [f32], exposure: &[f32], rain: Vec4, supply: Vec4, evaporation: Vec4) {
    let (depth, last_depth) = row.as_chunks_mut::<4>();
    let (exposure, last_exposure) = exposure.as_chunks::<4>();
    for (depth, &exposure) in depth.iter_mut().zip(exposure) {
        *depth = replenish(Vec4::from_array(*depth), Vec4::from_array(exposure), rain,
                           supply, evaporation).to_array();
    }
    for (depth, &exposure) in last_depth.iter_mut().zip(last_exposure) {
        *depth = replenish(Vec4::splat(*depth), Vec4::splat(exposure), rain, supply, evaporation).x;
    }
}

#[inline]
fn replenish(depth: Vec4, exposure: Vec4, rain: Vec4, supply: Vec4, evaporation: Vec4) -> Vec4 {
    let target = exposure * rain;
    let rate = Vec4::select(depth.cmplt(target), supply, evaporation);
    Vec4::select(exposure.cmpgt(Vec4::ZERO), depth + (target - depth) * rate, depth)
}

#[inline]
fn runoff_flows(dst: &mut [f32], from: &[f32], to: &[f32], rise: &[f32]) {
    let (dst, dst_tail) = dst.as_chunks_mut::<4>();
    let (from, from_tail) = from.as_chunks::<4>();
    let (to, to_tail) = to.as_chunks::<4>();
    let (rise, rise_tail) = rise.as_chunks::<4>();
    for (((dst, &from), &to), &rise) in dst.iter_mut().zip(from).zip(to).zip(rise) {
        *dst = runoff_flow(Vec4::from_array(from), Vec4::from_array(to), Vec4::from_array(rise))
            .to_array();
    }
    for (((dst, &from), &to), &rise) in dst_tail.iter_mut().zip(from_tail).zip(to_tail).zip(rise_tail) {
        *dst = runoff_flow(Vec4::splat(from), Vec4::splat(to), Vec4::splat(rise)).x;
    }
}

#[inline]
fn runoff_flow(from: Vec4, to: Vec4, rise: Vec4) -> Vec4 {
    let head = (rise + from - to) * 0.25;
    let flow = head.max(to * -0.25).min(from * 0.25);
    Vec4::select(rise.cmplt(Vec4::splat(f32::INFINITY)), flow, Vec4::ZERO)
}
/// The highest static obstruction over each column of the map. This models
/// vertical rain on static materials. It remains valid without camera data.
#[derive(Clone)]
pub struct RainCover {
    pub(crate) size: [u32; 2],
    /// XZ grid origin, inverse cell size, and surface bias in metres.
    pub(crate) grid: [f32; 4],
    pub(crate) heights: std::sync::Arc<Vec<f32>>,
    // Optional second plane excludes leaves, never solid roofs below them.
    solid: Option<std::sync::Arc<Vec<f32>>>,
    runoff: std::sync::Arc<Vec<f32>>,
    ground: Option<std::sync::Arc<Vec<f32>>>,
    foliage_batches: Vec<u32>,
    // Chamfer distance from the edge of authored water, one byte per cell.
    shore: Option<std::sync::Arc<Vec<u8>>>,
    // First wet cell of each run of equal surface height. Dry cells are
    // rejected by the distance field, so flat ponds need only one entry.
    water_runs: std::sync::Arc<Vec<(u32, f32)>>,
}

impl RainCover {
    pub fn from_triangles(
        bounds: [f32; 6],
        triangles: impl IntoIterator<Item = [[f32; 3]; 3]>,
    ) -> Option<Self> {
        Self::from_classified_triangles(bounds, triangles.into_iter().map(|t| (t, false)))
    }

    /// The boolean indicates foliage, not trunks, fences or glass.
    pub fn from_classified_triangles(
        bounds: [f32; 6],
        triangles: impl IntoIterator<Item = ([[f32; 3]; 3], bool)>,
    ) -> Option<Self> {
        Self::from_surface_triangles(bounds, triangles.into_iter().map(|(tri, leaf)| (tri, leaf, false)))
    }

    /// The two flags identify canopy and water independently of draw order.
    pub fn from_surface_triangles(
        bounds: [f32; 6],
        triangles: impl IntoIterator<Item = ([[f32; 3]; 3], bool, bool)>,
    ) -> Option<Self> {
        let origin = [bounds[0], bounds[2]];
        let span = [bounds[3] - origin[0], bounds[5] - origin[1]];
        if !bounds.iter().all(|v| v.is_finite() && v.abs() < 1e8) || span.iter().any(|&v| v <= 0.0)
        {
            return None;
        }
        let cell = MIN_CELL_METRES.max(span[0].max(span[1]) / MAX_EDGE as f32);
        let size = span.map(|v| ((v / cell).ceil() as u32).clamp(1, MAX_EDGE));
        let inv_cell = cell.recip();
        let mut heights = vec![NO_ROOF; (size[0] * size[1]) as usize];
        let mut solid_plane: Option<Vec<f32>> = None;
        let mut cover = Self {
            size,
            grid: [origin[0], origin[1], inv_cell, cell * 0.65],
            solid: None,
            runoff: Default::default(),
            ground: None,
            shore: None,
            water_runs: Default::default(),
            foliage_batches: Vec::new(),
            heights: Default::default(),
        };
        let mut tests = 0;
        let mut water: Option<Vec<f32>> = None;
        let mut ground = vec![f32::INFINITY; heights.len()];
        for (tri, foliage, liquid) in triangles {
            let [a, b, c] = tri.map(Vec3::from_array);
            let normal = (b - a).cross(c - a);
            if !normal.is_finite()
                || normal.y.abs() <= 1e-6
                || normal.y * normal.y < 0.04 * normal.length_squared()
            {
                continue;
            }
            let min = a.min(b).min(c);
            let max = a.max(b).max(c);
            let start = [
                (min.x - origin[0]) * inv_cell,
                (min.z - origin[1]) * inv_cell,
            ];
            let end = [
                (max.x - origin[0]) * inv_cell,
                (max.z - origin[1]) * inv_cell,
            ];
            let first = start.map(|v| (v - 0.5).ceil() as u32);
            let last = [
                ((end[0] - 0.5).floor() as u32).min(size[0] - 1),
                ((end[1] - 0.5).floor() as u32).min(size[1] - 1),
            ];
            if first[0] > last[0] || first[1] > last[1] {
                continue;
            }
            tests += u64::from(last[0] - first[0] + 1) * u64::from(last[1] - first[1] + 1);
            if tests > MAX_CELL_TESTS {
                return None;
            }
            let inv_area = normal.y.recip();
            for z in first[1]..=last[1] {
                let dz = origin[1] + (z as f32 + 0.5) * cell - a.z;
                for x in first[0]..=last[0] {
                    let dx = origin[0] + (x as f32 + 0.5) * cell - a.x;
                    let u = (dx * (a.z - c.z) + dz * (c.x - a.x)) * inv_area;
                    let v = (dx * (b.z - a.z) + dz * (a.x - b.x)) * inv_area;
                    if u >= -1e-5 && v >= -1e-5 && (u + v) <= 1.0 + 1e-5 {
                        let y = a.y + u * (b.y - a.y) + v * (c.y - a.y);
                        let slot = (z * size[0] + x) as usize;
                        if !foliage && !liquid {
                            ground[slot] = ground[slot].min(y);
                        }
                        if liquid {
                            let mask = water.get_or_insert_with(|| vec![NO_ROOF; heights.len()]);
                            mask[slot] = mask[slot].max(y);
                        }
                        if foliage {
                            if solid_plane.is_none() {
                                solid_plane = Some(heights.clone());
                            }
                        } else if let Some(solid) = &mut solid_plane {
                            solid[slot] = solid[slot].max(y);
                        }
                        heights[slot] = heights[slot].max(y);
                    }
                }
            }
        }
        if let Some(levels) = water {
            // Water polygons often extend into a bank. Exclude submerged
            // margins covered by ground, but leave the channel under bridges.
            let tops = solid_plane.as_ref().unwrap_or(&heights);
            let mut field: Vec<u8> = levels.iter().zip(tops).map(|(&y, &top)| {
                if y <= NO_ROOF || (0.025..1.0).contains(&(top - y)) { 0 } else { 255 }
            }).collect();
            shore_distance(&mut field, size[0] as usize);
            let mut runs = Vec::new();
            for (i, (&y, d)) in levels.iter().zip(&mut field).enumerate() {
                if *d == 0 { continue; }
                if runs.last().map(|&(_, prev)| prev) != Some(y) {
                    runs.push((i as u32, y));
                }
                // Encode shelter in bit 0 without allocating another map.
                // The remaining seven bits have a resolution of 1/8 cell.
                *d = (*d & !1) | u8::from(tops[i] > y + cover.grid[3]);
            }
            cover.water_runs = runs.into();
            cover.shore = Some(field.into());
        }
        if !heights.iter().any(|&h| h > NO_ROOF) {
            return None;
        }
        let tops = solid_plane.as_deref().unwrap_or(&heights);
        let mut overlapping = false;
        for (ground, &top) in ground.iter_mut().zip(tops) {
            if ground.is_finite() && top - *ground > cover.grid[3] {
                overlapping = true;
            } else {
                *ground = top;
            }
        }
        cover.ground = overlapping.then(|| ground.into());
        cover.runoff = runoff_depths(
            tops,
            cover.shore.as_deref().map(Vec::as_slice),
            size[0] as usize,
            cell,
        ).into();
        cover.heights = heights.into();
        cover.solid = solid_plane.map(Into::into);
        Some(cover)
    }

    /// Start indices survive sorting opaque and cutout batches for upload.
    pub fn set_foliage_batches(&mut self, mut starts: Vec<u32>) {
        starts.sort_unstable();
        self.foliage_batches = starts;
    }

    pub(crate) fn is_foliage(&self, start: u32) -> bool {
        self.foliage_batches.binary_search(&start).is_ok()
    }

    /// Gameplay samples the baked planes once per foot contact. Never use
    /// the artistic canopy gain or the camera-dependent rain mask here.
    pub fn snow_exposure(&self, [x, y, z]: [f32; 3]) -> f32 {
        let [ox, oz, inv, bias] = self.grid;
        let u = ((x - ox) * inv).floor();
        let v = ((z - oz) * inv).floor();
        if !(0.0..self.size[0] as f32).contains(&u) || !(0.0..self.size[1] as f32).contains(&v) {
            return 0.;
        }
        let i = (v as usize) * self.size[0] as usize + u as usize;
        let top = self.heights[i];
        let floor = self.solid.as_ref().map_or(top, |s| s[i]);
        if floor <= NO_ROOF || (y - floor).abs() > bias.max(0.35) {
            return 0.;
        }
        if top > y + bias { 0.68 } else { 1. }
    }

    fn runoff_floors(&self) -> &[f32] {
        self.solid.as_deref().unwrap_or(&self.heights)
    }

    pub(crate) fn update_runoff(
        &self,
        device: &dyn gwe_rhi::Device,
        texture: &gwe_rhi::TextureResource,
        field: Option<&mut RunoffField>,
    ) -> Result<(), gwe_rhi::RhiError> {
        let [width, height] = self.size;
        let Some(field) = field else {
            return device.write_texture_rows(texture, 2 * height, height, bytemuck::cast_slice(&self.runoff));
        };
        // Full upload on creation/restore clears any stale cells from a
        // previous field. Inactive border rows stay zero until replacement.
        let optimized = field.optimized;
        let upload = |plane: u32, layer: &mut RunoffField| -> Result<(), gwe_rhi::RhiError> {
            let rows = if optimized { layer.pending.clone() } else { 0..height as usize };
            if rows.is_empty() { return Ok(()); }
            let data = &layer.depth[rows.start * width as usize..rows.end * width as usize];
            device.write_texture_rows(texture, plane * height + rows.start as u32,
                rows.len() as u32, bytemuck::cast_slice(data))?;
            layer.pending = 0..0;
            Ok(())
        };
        upload(2, field)?;
        if let Some(lower) = field.lower.as_deref_mut() {
            upload(4, lower)?;
        }
        Ok(())
    }

    pub(crate) fn has_runoff_layers(&self) -> bool {
        self.ground.is_some()
    }

    pub fn dimensions(&self) -> [u32; 2] {
        self.size
    }

    /// Highest authored water plane and distance inland from the water's
    /// edge in metres. Match the four taps in water_ice.wgsl at cell centres.
    pub fn water_surface(&self, x: f32, z: f32) -> Option<(f32, f32)> {
        let field = self.shore.as_ref()?;
        let [ox, oz, inv, _] = self.grid;
        let [w, h] = self.size;
        let (u, v) = ((x - ox) * inv, (z - oz) * inv);
        if !(0.0..w as f32).contains(&u) || !(0.0..h as f32).contains(&v) {
            return None;
        }
        let idx = v as u32 * w + u as u32;
        if field[idx as usize] == 0 { return None; }
        let n = self.water_runs.partition_point(|&(start, _)| start <= idx);
        let y = self.water_runs[n.checked_sub(1)?].1;
        let (u, v) = (u - 0.5, v - 0.5);
        if u < 0. || v < 0. || u >= (w - 1) as f32 || v >= (h - 1) as f32 {
            return Some((y, 2.6));
        }
        let i = (v as u32 * w + u as u32) as usize;
        let get = |j: usize| f32::from(field[j] & !1);
        let row = |j| get(j) + u.fract() * (get(j + 1) - get(j));
        let cells = (row(i) + v.fract() * (row(i + w as usize) - row(i))) / 16.;
        Some((y, (cells - 0.5).max(0.) / inv))
    }

    pub fn shore_bytes(&self) -> usize {
        self.shore.as_ref().map_or(0, |v| v.len())
    }

    pub(crate) fn upload_shore(
        &self,
        device: &dyn gwe_rhi::Device,
    ) -> Result<(gwe_rhi::TextureResource, gwe_rhi::Buffer), gwe_rhi::RhiError> {
        use gwe_rhi::{BufferDesc, BufferUsage, Format, TextureDesc, TextureUsage};
        let pixels = self.shore.as_ref().expect("checked non-empty shore");
        let texture = device.create_texture_with_data(
            &TextureDesc::new("water-shore", self.size[0], self.size[1], Format::R8Unorm,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST),
            pixels,
        )?;
        let buffer = device.create_buffer(&BufferDesc::new(
            "water-shore-grid", 16, BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        // Zero Z disables rain sampling if the material takes the opaque path.
        let grid = [self.grid[0], self.grid[1], 0., self.grid[2]];
        let packed: Vec<_> = grid.iter().flat_map(|v| v.to_le_bytes()).collect();
        device.write_buffer(&buffer, 0, &packed);
        Ok((texture, buffer))
    }

    pub(crate) fn upload(
        cover: Option<&Self>,
        device: &dyn gwe_rhi::Device,
    ) -> Result<(gwe_rhi::TextureResource, gwe_rhi::Buffer), gwe_rhi::RhiError> {
        use gwe_rhi::{BufferDesc, BufferUsage, Format, TextureDesc, TextureUsage};
        let size = cover.map_or([1, 1], |c| c.size);
        let heights = cover.map_or(&[NO_ROOF][..], |c| c.heights.as_slice());
        let solid = cover.and_then(|c| c.solid.as_deref().map(Vec::as_slice)).unwrap_or_default();
        let runoff = cover.map_or(&[0.0][..], |c| c.runoff.as_slice());
        let ground = cover.and_then(|c| c.ground.as_deref().map(Vec::as_slice));
        let lower_heights = ground.unwrap_or(heights);
        let lower_disabled = std::iter::repeat_n(&-1.0_f32, heights.len());
        let solid_plane = if solid.is_empty() { heights } else { solid };
        let pixels: Vec<_> = heights.iter().chain(solid_plane).chain(runoff).chain(lower_heights)
            .chain(lower_disabled).flat_map(|h| h.to_le_bytes()).collect();
        let texture = device.create_texture_with_data(
            &TextureDesc::new(
                "rain-cover",
                size[0],
                size[1] * 5,
                Format::R32Float,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &pixels,
        )?;
        let buffer = device.create_buffer(&BufferDesc::new(
            "rain-cover-grid",
            16,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let mut grid = cover.map_or([0.0; 4], |c| c.grid);
        // Negative bias marks an extra solid plane before the runoff plane.
        if !solid.is_empty() { grid[3] = -grid[3]; }
        let packed: Vec<_> = grid.iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        device.write_buffer(&buffer, 0, &packed);
        Ok((texture, buffer))
    }
}

// Two sweeps, 16 units per axial cell. Boundaries outside the map
// represent unknown water, never a new artificial coastline.
fn shore_distance(field: &mut [u8], width: usize) {
    for _ in 0..2 {
        for i in 0..field.len() {
            if field[i] == 0 { continue; }
            let x = i % width;
            let mut d = field[i];
            if x != 0 { d = d.min(field[i - 1].saturating_add(16)); }
            if i >= width {
                let j = i - width;
                d = d.min(field[j].saturating_add(16));
                if x != 0 { d = d.min(field[j - 1].saturating_add(23)); }
                if x + 1 < width { d = d.min(field[j + 1].saturating_add(23)); }
            }
            field[i] = d;
        }
        field.reverse();
    }
}

/// Per-cell water and fixed-step phase for a local slot.
#[derive(Debug)]
pub struct RunoffSnapshot {
    pub size: [u32; 2],
    pub grid: [f32; 4],
    pub geometry: u64,
    pub elapsed: f32,
    pub depth: Vec<f32>,
}

impl RunoffField {
    pub(crate) fn snapshot(&self, cover: &RainCover) -> RunoffSnapshot {
        let mut depth = self.depth.clone();
        if let Some(lower) = &self.lower {
            depth.extend_from_slice(&lower.depth);
        }
        RunoffSnapshot {
            size: cover.size,
            grid: cover.grid,
            geometry: cover.runoff_geometry(self.has_lower()),
            elapsed: self.elapsed,
            depth,
        }
    }

    #[cfg(test)]
    fn from_snapshot(cover: &RainCover, snapshot: RunoffSnapshot) -> Result<Self, &'static str> {
        Self::restore(cover, snapshot, false)
    }

    pub(crate) fn restore(
        cover: &RainCover,
        mut snapshot: RunoffSnapshot,
        enabled: bool,
    ) -> Result<Self, &'static str> {
        let count = cover.runoff_floors().len();
        let layered = snapshot.depth.len() == 2 * count;
        if snapshot.size != cover.size
            || snapshot.grid.map(f32::to_bits) != cover.grid.map(f32::to_bits)
            || (layered && !(enabled && cover.has_runoff_layers()))
            || (!layered && snapshot.depth.len() != count)
            || snapshot.geometry != cover.runoff_geometry(layered)
        {
            return Err("saved runoff grid does not match the level");
        }
        let mut field = Self::layered(cover, 0.0, layered);
        if let Some(lower) = &mut field.lower {
            lower.restore_layer(snapshot.depth.split_off(count), snapshot.elapsed)?;
        }
        field.restore_layer(snapshot.depth, snapshot.elapsed)?;
        Ok(field)
    }

    fn restore_layer(&mut self, depth: Vec<f32>, elapsed: f32) -> Result<(), &'static str> {
        if !(0.0..=RUNOFF_STEP).contains(&elapsed)
            || depth.iter().zip(&self.links).any(|(&depth, &flags)| {
                !depth.is_finite() || depth < 0.0 || (depth > 0.0 && flags & LIVE == 0)
            })
        {
            return Err("saved runoff cells or step phase are invalid");
        }
        self.elapsed = elapsed;
        self.peak = depth.iter().copied().fold(0.0_f32, f32::max);
        self.depth = depth;
        Ok(())
    }
}

impl RainCover {
    fn runoff_geometry(&self, layered: bool) -> u64 {
        // FNV-1a over the two height planes and whether each cell contains
        // authored water. Hash the stable input geometry, not solver flags.
        let mut hash = 0xcbf2_9ce4_8422_2325_u64;
        let legacy = [self.runoff_floors(), self.heights.as_slice()];
        let extra = layered.then(|| self.ground.as_ref().unwrap().as_slice());
        for plane in legacy.into_iter().chain(extra) {
            for value in plane {
                for byte in value.to_le_bytes() {
                    hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
                }
            }
        }
        for i in 0..self.heights.len() {
            let wet = self.shore.as_ref().is_some_and(|shore| shore[i] != 0);
            hash = (hash ^ wet as u64).wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_runoff_matches_full_grid_through_rain_and_drying() {
        let cover = RainCover::from_triangles(
            [0., 0., 0., 60., 3., 12.],
            [0., 25., 49.].into_iter().flat_map(|x| {
                [[[x, 0., 1.], [x + 9., 0.2, 1.], [x, 0., 10.]],
                 [[x, 0., 1.], [x, 0., 10.], [x + 9., 0.2, 1.]]]
            }),
        ).unwrap();
        let mut sparse = RunoffField::new(&cover, 0.1);
        let mut full = RunoffField::new(&cover, 0.1);
        assert!(sparse.spans.iter().any(|row| row.len() > 1));
        assert!(sparse.spans.iter().any(Vec::is_empty));
        let width = cover.size[0] as usize;
        for row in &mut full.spans { row.clear(); row.push(0..width); }
        for rain in [1., 0.7, 0.4, 0., 0., 0.] {
            for field in [&mut sparse, &mut full] {
                field.advance(&cover, rain, RUNOFF_STEP, 0.2, 0.4, false, None);
            }
            assert_eq!(sparse.depth, full.depth);
            assert_eq!(sparse.peak, full.peak);
        }
    }

    #[test]
    fn layered_runoff_parallel_matches_serial_and_limits_upload_rows() {
        let slab = |z, end, y| {
            let a = [0., y, z];
            let b = [128., y, z];
            let c = [128., y, end];
            let d = [0., y, end];
            [[a, b, c], [a, c, d]]
        };
        let cover = RainCover::from_triangles(
            [0., 0., 0., 128., 3., 128.],
            slab(4., 124., 0.).into_iter().chain(slab(40., 80., 2.)),
        ).unwrap();
        let simulate = |threads, optimized| {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            let mut field = RunoffField::layered(&cover, 0.0, true);
            field.optimized = optimized;
            assert_eq!(field.pending, 0..256);
            assert_eq!(field.lower.as_ref().unwrap().pending, 0..256);
            field.pending = 0..0;
            field.lower.as_mut().unwrap().pending = 0..0;
            for (rain, dt) in [(1., 0.125), (1., 0.125), (0.8, 0.25), (0., 0.25)] {
                let changed = pool.install(|| field.advance(&cover, rain, dt, 0.2, 0.4, true, None));
                if !changed {
                    assert!(field.pending.is_empty());
                    assert!(field.lower.as_ref().unwrap().pending.is_empty());
                }
            }
            assert_eq!(field.pending, 80..160);
            assert_eq!(field.lower.as_ref().unwrap().pending, 8..248);
            let snapshot = field.snapshot(&cover);
            let restored = RunoffField::restore(&cover, snapshot, true).unwrap();
            assert_eq!(restored.pending, 0..256);
            assert_eq!(restored.lower.as_ref().unwrap().pending, 0..256);
            field.snapshot(&cover).depth
        };
        assert_eq!(simulate(1, true), simulate(2, true));
        assert_eq!(simulate(2, false), simulate(2, true));
    }

    fn deck_cover() -> RainCover {
        let strip = |left, right, y| {
            let a = [left, y, 0.0];
            let b = [right, y, 0.0];
            let c = [right, y, 0.5];
            let d = [left, y, 0.5];
            [[a, b, c], [a, c, d]]
        };
        RainCover::from_triangles(
            [0., 0., 0., 2., 2., 0.5],
            strip(0., 2., 0.).into_iter().chain(strip(0.5, 1.5, 2.)),
        ).unwrap()
    }

    #[test]
    fn layered_runoff_keeps_deck_water_separate_from_sheltered_ground() {
        let cover = deck_cover();
        assert_eq!(cover.runoff_floors(), [0., 2., 2., 0.]);
        assert_eq!(cover.ground.as_deref().unwrap().as_slice(), [0.; 4]);
        let mut field = RunoffField::layered(&cover, 0.0, true);
        assert!(field.advance(&cover, 1.0, RUNOFF_STEP, 0.05, 2.0, false, None));
        let ground = field.lower.as_ref().unwrap();
        assert_eq!(field.depth[0], 0.0);
        assert_eq!(field.depth[3], 0.0);
        assert!(field.depth[1] > ground.depth[1]);
        assert!(ground.depth[0] > ground.depth[1] && ground.depth[1] > 0.0);

        let snapshot = field.snapshot(&cover);
        let restored = RunoffField::restore(&cover, snapshot, true).unwrap();
        assert_eq!(restored.depth, field.depth);
        assert_eq!(restored.lower.unwrap().depth, ground.depth);
        assert!(!RunoffField::layered(&cover, 0.0, false).has_lower());
    }

    #[test]
    fn layered_runoff_spills_at_ledges_on_fixed_steps_and_conserves_depth() {
        let cover = deck_cover();
        let mut field = RunoffField::layered(&cover, 1.0, true);
        let saved = field.snapshot(&cover);
        let mut control = RunoffField::restore(&cover, field.snapshot(&cover), true).unwrap();
        let advance = |field: &mut RunoffField, dt, spill| {
            field.advance(&cover, 0.0, dt, f32::INFINITY, f32::INFINITY, spill, None)
        };

        assert!(!advance(&mut field, RUNOFF_STEP / 2.0, true));
        assert_eq!(field.snapshot(&cover).depth, saved.depth);
        assert!(advance(&mut control, RUNOFF_STEP, false));
        assert!(advance(&mut field, RUNOFF_STEP / 2.0, true));
        assert!(control.spill_edges.is_none());
        assert_eq!(field.spill_edges.as_ref().unwrap().len(), 2);

        let routed = field.snapshot(&cover).depth;
        let uncoupled = control.snapshot(&cover).depth;
        assert!(routed[1] < uncoupled[1] && routed[2] < uncoupled[2]);
        assert!(routed[4] > uncoupled[4] && routed[7] > uncoupled[7]);
        assert_eq!(&routed[5..7], &uncoupled[5..7]);
        let total = saved.depth.iter().sum::<f32>();
        assert!((routed.iter().sum::<f32>() - total).abs() < 1e-6);
        assert!(routed.iter().all(|&depth| depth >= 0.0));

        let mut restored = RunoffField::restore(&cover, field.snapshot(&cover), true).unwrap();
        assert!(advance(&mut restored, RUNOFF_STEP, true));
        assert!(advance(&mut field, RUNOFF_STEP, true));
        assert_eq!(restored.snapshot(&cover).depth, field.snapshot(&cover).depth);
    }

    #[test]
    fn runoff_snapshot_restores_cell_depths_and_phase_for_matching_geometry() {
        let mut cover = RainCover::from_triangles(
            [0., 0., 0., 1.5, 1., 0.5],
            [[[0., 0., 0.], [1.5, 0., 0.], [1.5, 0., 0.5]]],
        ).unwrap();
        cover.heights = vec![0.06, 0.0, NO_ROOF].into();
        let mut field = RunoffField::new(&cover, 1.0);
        assert!(field.advance(&cover, 1.0, RUNOFF_STEP, 1.0, f32::INFINITY, false, None));
        assert!(!field.advance(&cover, 1.0, RUNOFF_STEP / 2.0, 1.0, f32::INFINITY, false, None));
        assert_ne!(field.depth[0], field.depth[1]);
        let restored = RunoffField::from_snapshot(&cover, field.snapshot(&cover)).ok().unwrap();
        assert_eq!(restored.depth, field.depth);
        assert_eq!(restored.film(), field.film());
        assert_eq!(restored.elapsed, RUNOFF_STEP / 2.0);

        let mut bad = field.snapshot(&cover);
        bad.depth[2] = 0.01;
        assert!(RunoffField::from_snapshot(&cover, bad).is_err());
        let snapshot = field.snapshot(&cover);
        cover.heights = vec![0.05, 0.0, NO_ROOF].into();
        assert!(RunoffField::from_snapshot(&cover, snapshot).is_err());
    }

    #[test]
    fn runoff_drains_high_ground_and_conserves_water_across_a_sill() {
        let ground = [0.09, 0.01, 0.019, 0.0, 0.04];
        let depth = runoff_depths(&ground, None, ground.len(), 0.5);
        assert!(depth[0] < RAIN_DEPTH * 0.1);
        assert!(depth[3] > depth[1]);
        assert!((depth.iter().sum::<f32>() - RAIN_DEPTH * 5.0).abs() < 1e-6);
        assert!(depth.iter().all(|&d| d >= 0.0));
    }

    #[test]
    fn runoff_keeps_flat_depth_and_respects_missing_ground_water_and_roof_steps() {
        let ground = [0.0, 0.0, NO_ROOF, 1.0, 0.0, 0.0];
        let water = [0, 0, 0, 0, 0, 16];
        assert_eq!(
            runoff_depths(&ground, Some(&water), 3, 0.5),
            [RAIN_DEPTH, RAIN_DEPTH, 0.0, RAIN_DEPTH, RAIN_DEPTH, 0.0]
        );
    }

    #[test]
    fn runoff_simd_matches_scalar_exchange_across_row_boundaries() {
        for width in 1usize..=17 {
            let mut cover = RainCover::from_triangles(
                [0., 0., 0., 2., 1., 2.],
                [[[0., 0., 0.], [2., 0., 0.], [2., 0., 2.]]],
            ).unwrap();
            cover.size = [width as u32, 7];
            let floors: Vec<_> = (0..width * 7).map(|i| {
                if i % 13 == 4 { NO_ROOF } else { (i * 17 % 23) as f32 * 0.003 }
            }).collect();
            cover.solid = Some(floors.clone().into());
            cover.heights = floors.iter().enumerate()
                .map(|(i, &floor)| if i % 3 == 0 { floor + 0.75 } else { floor })
                .collect::<Vec<_>>().into();
            let mut field = RunoffField::new(&cover, 0.75);
            for step in 0..8 {
                let rain = if step < 4 { 0.8 } else { 0.0 };
                let fill: f32 = 1.0;
                let dry: f32 = 0.2;
                let supplied = 1.0 - (-RUNOFF_STEP / fill).exp();
                let evaporated = 1.0 - (-RUNOFF_STEP / dry).exp();
                let replenished: Vec<_> = field.depth.iter().zip(&field.exposure)
                    .map(|(&depth, &exposure)| {
                        if exposure == 0.0 { return depth; }
                        let target = exposure * (RAIN_DEPTH * rain);
                        let rate = if depth < target { supplied } else { evaporated };
                        depth + (target - depth) * rate
                    })
                    .collect();
                let mut expected = replenished.clone();
                for (i, &links) in field.links.iter().enumerate() {
                    let mut transfer = |j: usize| {
                        let head = floors[i] - floors[j] + replenished[i] - replenished[j];
                        let flow = (0.25 * head).clamp(-0.25 * replenished[j], 0.25 * replenished[i]);
                        expected[i] -= flow;
                        expected[j] += flow;
                    };
                    if links & EAST != 0 { transfer(i + 1); }
                    if links & SOUTH != 0 { transfer(i + width); }
                }
                assert!(field.advance(&cover, rain, RUNOFF_STEP, fill, dry, false, None));
                let cutoff = if rain == 0.0 { 0.00005 } else { 0.0 };
                for depth in &mut expected {
                    if *depth < cutoff { *depth = 0.0; }
                }
                assert_eq!(field.depth, expected, "width {width}");
                assert_eq!(field.peak, expected.into_iter().fold(0., f32::max));
            }
        }
    }

    #[test]
    fn dynamic_runoff_transfers_water_over_successive_fixed_steps() {
        let floors = [0.09, 0.01, 0.019, 0.0, 0.04];
        let mut cover = RainCover::from_triangles(
            [0., 0., 0., 2.5, 1., 0.5],
            [[[0., 0., 0.], [2.5, 0., 0.], [2.5, 0., 0.5]]],
        ).unwrap();
        cover.heights = floors.to_vec().into();
        let mut runoff = RunoffField::new(&cover, 1.0);
        assert!(!runoff.advance(&cover, 1.0, RUNOFF_STEP / 2.0, 1.0, f32::INFINITY, false, None));
        assert_eq!(runoff.depth, [RAIN_DEPTH; 5]);
        assert!(runoff.advance(&cover, 1.0, RUNOFF_STEP / 2.0, 1.0, f32::INFINITY, false, None));
        let first = runoff.depth.clone();
        assert!(first[0] < RAIN_DEPTH && first[3] > RAIN_DEPTH);
        assert!((first.iter().sum::<f32>() - 5.0 * RAIN_DEPTH).abs() < 1e-6);
        for _ in 0..16 {
            assert!(runoff.advance(&cover, 1.0, RUNOFF_STEP, f32::INFINITY, f32::INFINITY, false, None));
        }
        assert!(runoff.depth[3] > first[3]);
        assert!(runoff.depth.iter().all(|&d| d >= 0.0));
        assert!((runoff.depth.iter().sum::<f32>() - 5.0 * RAIN_DEPTH).abs() < 1e-6);
    }

    #[test]
    fn moving_shelter_blocks_fill_and_clears_after_relocation() {
        let cover = RainCover::from_triangles(
            [0.0, 0.0, 0.0, 3.0, 4.0, 0.5],
            [[[0.0, 0.0, -1.0], [3.0, 0.0, -1.0], [1.5, 0.0, 3.0]]],
        ).unwrap();
        // Keep this test focused on local supply, without transfer from neighbours.
        let mut field = RunoffField::new(&cover, 0.0);
        field.east.fill(f32::INFINITY);
        field.south.fill(f32::INFINITY);
        let eye = Vec3::new(1.25, 0.0, 0.25);
        let mut moving = DynamicCover::default();
        moving.replace(eye, [(eye + Vec3::Y, Vec3::new(0.2, 0.1, 0.2), Quat::IDENTITY)].into_iter());
        assert!(field.advance(&cover, 1.0, RUNOFF_STEP, 0.1, 1.0, false, Some((&moving, eye, 1.0))));
        assert!(field.depth[2] < 0.00001);
        assert!(field.depth[3] > 0.01);
        moving.replace(eye, [(eye + Vec3::new(0.5, 1.0, 0.0), Vec3::new(0.2, 0.1, 0.2), Quat::IDENTITY)].into_iter());
        assert!(field.advance(&cover, 1.0, RUNOFF_STEP, 0.1, 1.0, false, Some((&moving, eye, 1.0))));
        assert!(field.depth[2] > 0.01);
    }

    #[test]
    fn dynamic_runoff_fills_evaporates_and_skips_dry_updates() {
        let mut cover = RainCover::from_triangles(
            [0., 0., 0., 1.5, 1., 0.5],
            [[[0., 0., 0.], [1.5, 0., 0.], [1.5, 0., 0.5]]],
        ).unwrap();
        cover.solid = Some(vec![0., 0., 0.].into());
        cover.heights = vec![0., 0.75, 0.].into();
        cover.shore = Some(vec![0, 0, 16].into());
        let mut runoff = RunoffField::new(&cover, 0.0);
        assert!(!runoff.advance(&cover, 0.0, RUNOFF_STEP, 1.0, 0.1, false, None));
        assert!(runoff.advance(&cover, 1.0, RUNOFF_STEP, 1.0, 0.1, false, None));
        assert!(runoff.depth[0] > runoff.depth[1] && runoff.depth[1] > 0.0);
        assert_eq!(runoff.depth[2], 0.0);
        let wet_film = runoff.film();
        assert!(runoff.advance(&cover, 0.0, RUNOFF_STEP, 1.0, 0.1, false, None));
        assert!(runoff.film() < wet_film);
        for _ in 0..4 {
            runoff.advance(&cover, 0.0, RUNOFF_STEP, 1.0, 0.1, false, None);
        }
        assert_eq!(runoff.film(), 0.0);
        assert!(!runoff.advance(&cover, 0.0, RUNOFF_STEP, 1.0, 0.1, false, None));
    }

    #[test]
    fn shore_is_metric_symmetric_and_does_not_wrap_rows() {
        let mut field = [255; 15];
        field[5] = 0;
        shore_distance(&mut field, 5);
        assert_eq!(&field[..5], &[16, 23, 39, 55, 71]);
        assert_eq!(&field[5..10], &[0, 16, 32, 48, 64]);
        assert_eq!(&field[..5], &field[10..]);
    }

    #[test]
    fn water_surface_tracks_disjoint_heights_and_interpolates_shore() {
        let tri = |x, y| ([[x, y, 0.], [x + 4., y, 0.], [x, y, 4.]], false, true);
        let c = RainCover::from_surface_triangles(
            [0., -5., 0., 10., 4., 4.], [tri(5., -3.), tri(0., 0.15)]
        ).unwrap();
        assert_eq!(c.water_surface(0.5, 0.5).unwrap().0, 0.15);
        assert_eq!(c.water_surface(5.25, 0.75), Some((-3., 0.25)));
        assert_eq!(c.water_surface(5.50, 0.75), Some((-3., 0.50)));
        for x in [-1., 4.75, 10., f32::NAN] {
            assert_eq!(c.water_surface(x, 0.75), None);
        }
        assert_eq!(c.shore.unwrap()[0] & 1, 0);
    }

    #[test]
    fn ramp_cuts_the_shore_but_a_bridge_preserves_the_channel() {
        let tri = |y| [[0., y, 0.], [6., y, 0.], [0., y, 6.]];
        for (y, wet) in [(0.2, false), (2., true)] {
            let water = (tri(0.), false, true);
            let solid = (tri(y), false, false);
            for order in [[solid, water], [water, solid]] {
                let c = RainCover::from_surface_triangles([0.,0.,0.,3.,5.,3.], order).unwrap();
                assert_eq!(c.shore_bytes(), 36);
                assert_eq!(c.water_surface(0.75, 0.75).map(|p| p.0), wet.then_some(0.));
                assert_eq!(c.shore.unwrap()[0] == 255, wet);
                assert_eq!(c.heights[0], y);
            }
        }
        let dry = RainCover::from_triangles([0.,0.,0.,3.,5.,3.], [tri(0.)]).unwrap();
        assert_eq!(dry.shore_bytes(), 0);
    }

    #[test]
    fn canopy_does_not_replace_a_solid_roof_in_either_draw_order() {
        let triangle = |y| [[0., y, 0.], [4., y, 0.], [0., y, 4.]];
        for order in [[(triangle(3.), false), (triangle(8.), true)],
                      [(triangle(8.), true), (triangle(3.), false)]] {
            let grid = RainCover::from_classified_triangles([0.,0.,0.,4.,8.,4.], order).unwrap();
            assert_eq!(grid.heights[0], 8.);
            assert_eq!(grid.solid.unwrap()[0], 3.);
        }
        let no_leaves = RainCover::from_triangles([0.,0.,0.,4.,8.,4.], [triangle(3.)]).unwrap();
        assert!(no_leaves.solid.is_none());
    }

    #[test]
    fn moving_rain_cover_caps_nearest_and_replaces_the_snapshot() {
        assert_eq!(crate::weather_visual::DYNAMIC_COVER_START, 596);
        let mut cover = DynamicCover::default();
        let mut data = [0.; DYNAMIC_FLOATS];
        let body = |x: f32| (Vec3::X * x, Vec3::ONE, Quat::IDENTITY);
        cover.replace(Vec3::ZERO, (1..=48).rev().map(|x| body(x as f32)));
        cover.pack(&mut data, Vec3::Y, 0.5);
        assert_eq!(&data[..2], &[8., 0.5]);
        for (i, slot) in data[4..].chunks_exact(16).enumerate() {
            assert_eq!(slot[0], (i + 1) as f32);
        }

        let door = (
            Vec3::new(0., 2., 1.),
            Vec3::new(1., 2., 0.05),
            Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
        );
        cover.replace(Vec3::ZERO, [body(35.), body(f32::NAN), door].into_iter());
        cover.pack(&mut data, Vec3::new(-0.1, 1., 0.), 1.);
        assert_eq!(data[0], 1.);
        assert!(data.iter().all(|v| v.is_finite()));
        assert!(data[20..].iter().all(|&v| v == 0.));
        // The narrow axis turned toward +X. Its normalized slope is -2.
        assert!((data[16] - 20.).abs() < 1e-4);
        assert!((data[19] + 0.5).abs() < 1e-5);

        cover.replace(Vec3::ZERO, std::iter::empty());
        cover.pack(&mut data, Vec3::Y, 1.);
        assert_eq!(data[0], 0.);
        assert!(data[4..].iter().all(|&v| v == 0.));
    }

    #[test]
    fn height_field_interpolates_slopes_and_preserves_a_hole_between_roofs() {
        let low = [[0.0, 1.0, 0.0], [1.0, 2.0, 0.0], [0.0, 1.0, 1.0]];
        let high = low.map(|[x, y, z]| [x, y + 3.0, z]);
        let other = low.map(|[x, y, z]| [x + 2.0, y, z]);
        let vertical = [[1.0, 0.0, 0.0], [1.0, 5.0, 0.0], [1.0, 5.0, 1.0]];
        let cover =
            RainCover::from_triangles([0., 0., 0., 3., 6., 1.], [high, low, other, vertical])
                .unwrap();
        assert_eq!(cover.size, [6, 2]);
        assert_eq!(
            &cover.heights[..6],
            &[4.25, 4.75, NO_ROOF, NO_ROOF, 1.25, 1.75]
        );
        assert_eq!(
            &cover.heights[6..],
            &[4.25, NO_ROOF, NO_ROOF, NO_ROOF, 1.25, NO_ROOF]
        );
        assert!(RainCover::from_triangles([0., 0., 0., 3., 6., 1.], [vertical]).is_none());
    }
}
