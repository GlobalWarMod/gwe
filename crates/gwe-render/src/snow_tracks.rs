//! Bounded local snow compaction. Physics writes once per step, the renderer
//! consumes a quantized snapshot. No per-step mesh, texture or draw call.
use crate::ice_support::IceSupport;
use crate::rain_cover::RainCover;
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard,
};

const LIMIT: usize = 64;
pub const MAX_HISTORY: usize = 1024;
const GRID: usize = 16;
pub(crate) const GPU_BYTES: usize = GRID * GRID * 4 + LIMIT * 32;

/// Local depth before a foot lands, including the denser packed bed.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct SnowFooting {
    pub depth_cm: f32,
    pub packed_fraction: f32,
}

impl SnowFooting {
    fn new(total: f32, packed: f32) -> Self {
        if total <= 0. {
            return Self::default();
        }
        let bed = packed.min(total);
        Self {
            depth_cm: total - bed * (2. / 3.),
            packed_fraction: bed / total,
        }
    }
}

/// Copy the controls once per simulation tick. No CVar reads inside the contact loop.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WaterMotion {
    pub npc_exit: Option<[f32; 2]>,
    pub current: [f32; 2],
    pub swim: Option<[f32; 3]>,
    /// NPC minimum depth, horizontal speed and vertical speed.
    pub npc_swim: Option<[f32; 3]>,
    /// Time to climb and reach of the player at a stable ice edge.
    pub ice_exit: Option<[f32; 2]>,
    /// Effective density scale and linear/angular drag rates for free bodies.
    pub buoyancy: Option<[f32; 3]>,
    pub npc_kg: f32,
    pub npc_budget: usize,
    pub prop_scale: f32,
}

#[derive(Default, Clone)]
pub struct SnowTracks(Arc<Shared>);

#[derive(Default)]
struct Shared {
    active: AtomicBool,
    travelled: AtomicBool,
    state: Mutex<State>,
    ice: IceSupport,
    water_motion: Mutex<WaterMotion>,
    water_enabled: AtomicBool,
}

#[derive(Default)]
struct State {
    cover: Option<Arc<RainCover>>,
    submerged: Option<Box<dyn Fn([f32; 3]) -> bool + Send>>,
    stamps: Vec<Stamp>,
    pages: BTreeMap<Page, Vec<usize>>,
    level: u64,
    sequence: u64,
    players: usize,
    capacity: usize,
    npc_radius: f32,
    npc_budget: usize,
    npc_count: u64,
    underground: bool,
    anchor: [f32; 3],
    candidates: Vec<(u32, u64, usize)>,
    previous: Vec<(u64, u8, u16)>,
    previous_strength: f32,
    depth: f32,
    compaction: f32,
    drag: f32,
    strength: f32,
    dirty: bool,
    contacts: u64,
    updates: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Stamp {
    level: u64,
    order: u64,
    npc: bool,
    canopy: bool,
    p: [f32; 3],
    yaw: f32,
    side: f32,
    packed: f32,
    fill: f32,
}

impl Stamp {
    fn near(&self, p: [f32; 3], radius: f32) -> bool {
        (self.p[1] - p[1]).abs() < 0.18
            && (self.p[0] - p[0]).powi(2) + (self.p[2] - p[2]).powi(2) < radius * radius
    }

    // Millimetres of displaced snow. Unlike the shading response, the
    // geometry must keep changing for depressions deeper than 4 cm.
    fn relief_mm(&self) -> u16 {
        ((self.packed * (2. / 3.) - self.fill).max(0.) * 10.).round() as u16
    }

    fn gpu_key(&self) -> (u64, u8, u16) {
        (self.order, self.visibility(), self.relief_mm())
    }

    fn visibility(&self) -> u8 {
        // Fresh snow fills a depression from the bottom. Quantize only the
        // lighting response, preserving the mass and sub-frame increments.
        let cm = (self.packed * (2. / 3.) - self.fill).max(0.);
        (255. * (cm / 4.).min(1.).sqrt()).round() as u8
    }
}

type Page = (u64, i32, i32, i32);
fn page(level: u64, [x, y, z]: [f32; 3]) -> Page {
    (
        level,
        (x * 0.25).floor() as i32,
        (y * 0.25).floor() as i32,
        (z * 0.25).floor() as i32,
    )
}

impl State {
    fn exposure(&self, p: [f32; 3]) -> f32 {
        if self.underground || self.submerged.as_ref().is_some_and(|wet| wet(p)) {
            return 0.;
        }
        self.cover.as_ref().map_or(0., |c| c.snow_exposure(p))
    }

    fn clear(&mut self) {
        self.dirty |= !self.stamps.is_empty();
        self.stamps.clear();
        self.pages.clear();
        self.players = 0;
    }

    /// Keep a dense array for weather updates. Motion and contacts query
    /// only the intersected 4 m cells, including neighbours at cell seams.
    fn nearby(&self, p: [f32; 3], radius: f32, newest: bool) -> Option<usize> {
        if self.stamps.is_empty() {
            return None;
        }
        let (_, lx, ly, lz) = page(self.level, [p[0] - radius, p[1] - 0.18, p[2] - radius]);
        let (_, hx, hy, hz) = page(self.level, [p[0] + radius, p[1] + 0.18, p[2] + radius]);
        let mut found: Option<usize> = None;
        for x in lx..=hx {
            for y in ly..=hy {
                for z in lz..=hz {
                    if let Some(indices) = self.pages.get(&(self.level, x, y, z)) {
                        for &i in indices {
                            let m = &self.stamps[i];
                            if m.near(p, radius)
                                && found.is_none_or(|j| {
                                    let old = &self.stamps[j];
                                    if newest {
                                        m.order > old.order
                                    } else {
                                        m.packed > old.packed
                                    }
                                })
                            {
                                found = Some(i);
                            }
                        }
                    }
                }
            }
        }
        found
    }

    fn remove(&mut self, i: usize) {
        let m = self.stamps.swap_remove(i);
        self.players -= usize::from(!m.npc);
        let key = page(m.level, m.p);
        let bucket = self.pages.get_mut(&key).unwrap();
        let k = bucket.iter().position(|&slot| slot == i).unwrap();
        bucket.swap_remove(k);
        if bucket.is_empty() {
            self.pages.remove(&key);
        }
        if let Some(swapped) = self.stamps.get(i) {
            let from = self.stamps.len();
            let moved = self.pages.get_mut(&page(swapped.level, swapped.p)).unwrap();
            *moved.iter_mut().find(|slot| **slot == from).unwrap() = i;
        }
        self.dirty = true;
    }

    fn evict(&mut self, npc: bool) -> bool {
        // NPCs cannot evict the last quarter reserved for the local player.
        let protected = self.players <= self.capacity.max(LIMIT) / 4;
        let victim = self
            .stamps
            .iter()
            .enumerate()
            .filter(|(_, m)| m.npc || !protected || !npc)
            .min_by_key(|(_, m)| (protected && !m.npc, m.order))
            .map(|(i, _)| i);
        if let Some(i) = victim {
            self.remove(i);
            true
        } else {
            false
        }
    }

    fn insert(&mut self, mut stamp: Stamp) -> bool {
        if self.stamps.len() >= self.capacity.max(LIMIT) && !self.evict(stamp.npc) {
            return false;
        }
        self.sequence += 1;
        stamp.order = self.sequence;
        self.pages
            .entry(page(stamp.level, stamp.p))
            .or_default()
            .push(self.stamps.len());
        self.players += usize::from(!stamp.npc);
        self.stamps.push(stamp);
        self.dirty = true;
        true
    }

    fn advance(&mut self, depth: f32, reset: bool) {
        let delta = depth - self.depth;
        if reset || depth <= 0. {
            self.clear();
        } else if delta != 0. {
            for i in (0..self.stamps.len()).rev() {
                let step = &mut self.stamps[i];
                let exposure = if step.canopy { 0.68 } else { 1. };
                let prev = step.gpu_key();
                step.packed = step.packed.min(depth * exposure);
                step.fill = (step.fill + delta * exposure).max(0.);
                self.dirty |= prev != step.gpu_key();
                if step.visibility() == 0 {
                    self.remove(i);
                }
            }
        }
        self.depth = depth;
    }
}

#[derive(Clone, Copy)]
pub struct TrackConfig {
    pub capacity: usize,
    pub npc_radius: f32,
    pub npc_budget: usize,
    pub underground: bool,
    pub compaction: f32,
    pub drag: f32,
    pub strength: f32,
}

impl SnowTracks {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn active(&self) -> bool {
        self.0.active.load(Ordering::Acquire)
    }

    pub fn npc_radius(&self) -> f32 {
        if self.active() {
            self.lock().npc_radius
        } else {
            0.
        }
    }

    pub fn npc_budget(&self) -> usize {
        if self.active() {
            self.lock().npc_budget
        } else {
            0
        }
    }

    /// Use a stable key per level so matching world coordinates on different maps never collide.
    pub fn set_level(&self, name: &str) {
        let mut s = self.lock();
        s.level = name
            .bytes()
            .map(|b| b.to_ascii_lowercase())
            .fold(0xcbf29ce484222325u64, |acc, b| {
                (acc ^ u64::from(b)).wrapping_mul(0x100000001b3)
            });
        s.dirty = true;
        self.0.ice.set_level(s.level);
    }

    /// Reuse the level's static water grid without coupling the renderer to the session crate.
    pub fn set_water_test(&self, submerged: impl Fn([f32; 3]) -> bool + Send + 'static) {
        self.lock().submerged = Some(Box::new(submerged));
    }

    // A worker visits only the newly exposed strip. Never hold the
    // contact-history lock across a terrain query or a grid rebuild.
    pub(crate) fn mesh_exposure(&self, p: [f32; 3]) -> f32 {
        self.lock().exposure(p)
    }

    pub(crate) fn set_cover(&self, cover: Option<RainCover>) {
        let mut s = self.lock();
        s.cover = cover.map(Arc::new);
        self.0.ice.change_scene(s.level, s.cover.clone());
        s.clear();
        s.dirty = true;
    }

    /// Called only at the world switch barrier. The state and player keep
    /// their handle, only the active scene's read-only exposure planes move.
    pub(crate) fn exchange_cover(&self, staged: &Self) {
        let mut current = self.lock();
        let mut target = staged.lock();
        std::mem::swap(&mut current.cover, &mut target.cover);
        std::mem::swap(&mut current.submerged, &mut target.submerged);
        std::mem::swap(&mut current.level, &mut target.level);
        self.0.ice.change_scene(current.level, current.cover.clone());
        staged.0.ice.change_scene(target.level, target.cover.clone());
        current.previous.clear();
        target.previous.clear();
        self.0.travelled.store(true, Ordering::Release);
        current.dirty = true;
        target.dirty = true;
        self.0.active.store(false, Ordering::Release);
    }

    pub fn travel_pending(&self) -> bool {
        self.0.travelled.load(Ordering::Acquire)
    }

    pub fn take_travel(&self) -> bool {
        self.0.travelled.swap(false, Ordering::AcqRel)
    }

    /// Set thickness in the three thermal bands and advance repairs in game time.
    pub fn configure_ice(
        &self,
        cm: [f32; 3],
        air_c: f32,
        elapsed_game_s: f32,
        min_cm: f32,
        load_kg: f32,
        radius: f32,
    ) {
        self.configure_ice_with_snow(cm, air_c, elapsed_game_s, min_cm, load_kg, radius, 0.);
    }

    /// Apply a distributed snow load in kilograms per square metre.
    pub fn configure_ice_with_snow(
        &self,
        cm: [f32; 3],
        air_c: f32,
        elapsed_game_s: f32,
        min_cm: f32,
        load_kg: f32,
        radius: f32,
        snow_kg_m2: f32,
    ) {
        self.0.ice.configure(cm, air_c, elapsed_game_s, min_cm, load_kg, radius, snow_kg_m2);
    }

    pub fn ice_active(&self) -> bool {
        self.0.ice.active()
    }

    /// The feature can filter the base liquid collision even when the water is thawed.
    pub fn ice_enabled(&self) -> bool {
        self.0.ice.enabled()
    }

    /// Candidate water plane for the controller's downward sweep.
    pub fn ice_surface(&self, x: f32, z: f32) -> Option<f32> {
        self.0.ice.surface(x, z)
    }

    /// Commit a confirmed downward or resting contact at the water plane.
    /// Returns the absolute height of the support if the ice holds.
    pub fn ice_contact(&self, feet: [f32; 3], down_speed: f32, dt: f32) -> Option<f32> {
        self.0.ice.contact(feet, down_speed, dt, None)
    }

    pub fn ice_contact_mass(&self, feet: [f32; 3], down_speed: f32, dt: f32, kg: f32) -> Option<f32> {
        self.0.ice.contact(feet, down_speed, dt, Some(kg))
    }

    /// Authored water plane including open water before the first freezing tick.
    pub fn water_height_at(&self, x: f32, z: f32) -> Option<f32> {
        self.lock().cover.as_ref()?.water_surface(x, z).map(|p| p.0)
    }

    pub fn ice_closed(&self, x: f32, z: f32) -> bool {
        self.0.ice.closed(x, z)
    }

    pub fn configure_water_motion(&self, cfg: WaterMotion) {
        let enabled = cfg != WaterMotion::default();
        if !enabled && !self.0.water_enabled.load(Ordering::Acquire) {
            return;
        }
        *self.0.water_motion.lock().unwrap_or_else(|e| e.into_inner()) = cfg;
        self.0.water_enabled.store(enabled, Ordering::Release);
    }

    pub fn water_motion(&self) -> WaterMotion {
        if !self.0.water_enabled.load(Ordering::Acquire) {
            return WaterMotion::default();
        }
        *self.0.water_motion.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn swim_settings(&self) -> Option<[f32; 3]> {
        self.water_motion().swim
    }

    /// Current level's [world X, world Z, radius in metres, damage] for rendering.
    pub fn ice_damage(&self) -> Vec<[f32; 4]> {
        self.0.ice.damage()
    }

    pub fn reset_ice(&self) {
        self.0.ice.clear();
    }

    pub fn ice_snapshot(&self) -> String {
        self.0.ice.snapshot()
    }

    pub fn valid_ice_snapshot(src: &str) -> bool {
        IceSupport::valid_snapshot(src)
    }

    pub fn restore_ice(&self, src: &str) -> bool {
        self.0.ice.restore(src)
    }

    pub fn configure(&self, depth: f32, cfg: TrackConfig, reset: bool) {
        let mut s = self.lock();
        s.capacity = cfg.capacity.clamp(LIMIT, MAX_HISTORY);
        while s.stamps.len() > s.capacity {
            s.evict(false);
        }
        s.npc_radius = if cfg.compaction > 0. && cfg.npc_budget != 0 {
            cfg.npc_radius.clamp(0., 60.)
        } else {
            0.
        };
        s.npc_budget = cfg.npc_budget.min(32);
        s.advance(depth, reset);
        s.compaction = cfg.compaction;
        s.drag = cfg.drag;
        s.dirty |= (cfg.strength != s.strength || s.underground != cfg.underground)
            && !s.stamps.is_empty();
        s.strength = cfg.strength;
        s.underground = cfg.underground;
        self.0.active.store(
            depth > 0. && s.cover.is_some() && !cfg.underground,
            Ordering::Release,
        );
    }

    pub fn update(&self, depth: f32, compaction: f32, drag: f32, strength: f32, reset: bool) {
        self.configure(
            depth,
            TrackConfig {
                capacity: LIMIT,
                npc_radius: 0.,
                npc_budget: 0,
                underground: false,
                compaction,
                drag,
                strength,
            },
            reset,
        );
    }
    /// The capsule strides over a pair of footprints. A previously packed
    /// path offers less resistance. Packed water counts as 1/12 loose depth.
    pub fn speed_scale(&self, p: [f32; 3]) -> f32 {
        self.speed_scale_moving(p, [0.; 3])
    }

    /// Keep mass and shelter at the capsule. Test for a packed path ahead,
    /// so the imprint just left behind cannot accelerate a shorter stride.
    pub fn speed_scale_moving(&self, p: [f32; 3], velocity: [f32; 3]) -> f32 {
        if !self.active() {
            return 1.;
        }
        let s = self.lock();
        if s.drag == 0. || s.depth <= 4. {
            return 1.;
        }
        let depth = s.depth * s.exposure(p);
        if depth <= 4. {
            return 1.;
        }
        let ahead = glam::Vec3::new(velocity[0], 0., velocity[2]).normalize_or_zero();
        let probe = glam::Vec3::from_array(p) + 0.42 * ahead;
        let packed = s
            .nearby(probe.to_array(), 0.42, false)
            .map_or(0., |i| s.stamps[i].packed.min(depth));
        let t = ((depth - packed * (11. / 12.) - 4.) / 20.).clamp(0., 1.);
        1. - s.drag * t * t * (3. - 2. * t)
    }

    /// Read-only sampling for audible NPC contacts. They must not affect
    /// gameplay when audio or individual listeners are disabled.
    pub fn footing(&self, p: [f32; 3]) -> SnowFooting {
        if !self.active() {
            return SnowFooting::default();
        }
        let s = self.lock();
        let mass = s.depth * s.exposure(p);
        let packed = s.nearby(p, 0.18, true).map_or(0., |i| s.stamps[i].packed);
        SnowFooting::new(mass, packed)
    }

    pub fn footstep(&self, p: [f32; 3], yaw: f32, right: bool) -> SnowFooting {
        self.contact(p, yaw, right, false).0
    }

    pub fn npc_footstep(&self, p: [f32; 3], yaw: f32, right: bool) -> Option<[f32; 3]> {
        self.contact(p, yaw, right, true).1
    }

    fn contact(
        &self,
        mut p: [f32; 3],
        yaw: f32,
        right: bool,
        npc: bool,
    ) -> (SnowFooting, Option<[f32; 3]>) {
        if !self.active() || !p.iter().all(|v| v.is_finite() && v.abs() <= 1e6) || !yaw.is_finite()
        {
            return (SnowFooting::default(), None);
        }
        let side = if right { 1. } else { -1. };
        let (sin, cos) = yaw.sin_cos();
        p[0] += 0.105 * side * cos;
        p[2] -= 0.105 * side * sin;
        let mut s = self.lock();
        let exposure = s.exposure(p);
        let mass = s.depth * exposure;
        if mass <= 0. || (npc && s.npc_radius <= 0.) {
            return (SnowFooting::default(), None);
        }
        let old = s.nearby(p, 0.105, true);
        let packed = old.map_or(0., |i| s.stamps[i].packed.min(mass));
        let footing = SnowFooting::new(mass, packed);
        if s.compaction <= 0. {
            return (footing, None);
        }
        // A re-tread of the player's path by a crowd keeps its protected status.
        let protected = old.is_some_and(|i| !s.stamps[i].npc);
        if let Some(i) = old {
            s.remove(i);
        }
        let step = Stamp {
            level: s.level,
            order: 0,
            npc: npc && !protected,
            canopy: exposure < 1.,
            p,
            yaw,
            side,
            packed: packed + (mass - packed) * s.compaction,
            fill: 0.,
        };
        let applied = s.insert(step);
        if applied {
            if npc {
                s.npc_count += 1;
            } else {
                s.contacts += 1;
            }
        }
        (footing, applied.then_some(p))
    }

    pub fn history_stats(&self) -> (u64, usize, usize, usize) {
        let s = self.lock();
        (s.npc_count, s.pages.len(), s.players, s.previous.len())
    }

    pub fn stats(&self) -> (u64, usize, u64) {
        let s = self.lock();
        (s.contacts, s.stamps.len(), s.updates)
    }

    /// Four most recent candidates per 1 m cell. The toroidal hash only
    /// culls candidates. World-space bounds reject collisions and other floors.
    pub(crate) fn take_gpu(&self, eye: [f32; 3], out: &mut [u8; GPU_BYTES]) -> Option<bool> {
        let mut guard = self.lock();
        let s = &mut *guard;
        if !std::mem::take(&mut s.dirty)
            && (s.stamps.len() <= LIMIT
                || glam::Vec3::from_array(eye).distance_squared(glam::Vec3::from_array(s.anchor))
                    < 0.25)
        {
            return None;
        }
        s.anchor = eye;
        s.candidates.clear();
        if s.strength > 0. && !s.underground {
            for (i, m) in s.stamps.iter().enumerate() {
                if m.level != s.level {
                    continue;
                }
                let dist =
                    glam::Vec3::from_array(eye).distance_squared(glam::Vec3::from_array(m.p));
                s.candidates.push((dist.to_bits(), u64::MAX - m.order, i));
            }
        }
        if s.candidates.len() > LIMIT {
            s.candidates.select_nth_unstable(LIMIT);
            s.candidates.truncate(LIMIT);
        }
        // Stable cell priority, independent of swap-removal and camera jitter.
        s.candidates
            .sort_unstable_by_key(|item| std::cmp::Reverse(item.1));
        if s.candidates.is_empty() {
            s.previous.clear();
            return Some(false);
        }
        if s.previous_strength == s.strength
            && s.previous
                .iter()
                .copied()
                .eq(s.candidates.iter().map(|&(_, _, id)| {
                    s.stamps[id].gpu_key()
                }))
        {
            return None;
        }
        s.previous.clear();
        s.previous_strength = s.strength;
        out.fill(0);
        for (i, &(_, _, id)) in s.candidates.iter().enumerate() {
            let m = &s.stamps[id];
            s.previous.push(m.gpu_key());
            let [x, y, z] = m.p;
            let (sin, cos) = m.yaw.sin_cos();
            let start = GRID * GRID * 4 + i * 32;
            for (dst, f) in out[start..].chunks_exact_mut(4).zip([
                x,
                y,
                z,
                m.visibility() as f32 * s.strength / 255.,
                sin,
                cos,
                m.side,
                m.relief_mm() as f32 * 0.001,
            ]) {
                dst.copy_from_slice(&f.to_le_bytes());
            }
            for u in (x - 0.21).floor() as i32..=(x + 0.21).floor() as i32 {
                for v in (z - 0.21).floor() as i32..=(z + 0.21).floor() as i32 {
                    let k = 4 * ((u as usize & 15) + GRID * (v as usize & 15));
                    out.copy_within(k..k + 3, k + 1);
                    out[k] = (i + 1) as u8;
                }
            }
        }
        s.updates += 1;
        Some(true)
    }

    /// Small single-map saves keep the legacy exact format when possible.
    /// Extended records carry a stable level key and two flags in the side
    /// field, leaving the IEEE-754 pressure and coordinates untouched.
    pub fn snapshot(&self) -> String {
        use std::fmt::Write;
        let s = self.lock();
        let extended = s.stamps.len() > LIMIT
            || s.stamps
                .iter()
                .any(|m| m.npc || m.canopy || m.level != s.level);
        let mut out = String::with_capacity(s.stamps.len() * if extended { 72 } else { 56 } + 3);
        if extended {
            out.push_str("p2:");
        }
        let mut sorted: Vec<_> = s.stamps.iter().collect();
        sorted.sort_unstable_by_key(|m| m.order);
        for m in sorted {
            if extended {
                write!(out, "{:016x}", m.level).unwrap();
            }
            let flags = 1 + u8::from(m.npc) + 2 * u8::from(m.canopy);
            for f in [
                m.p[0],
                m.p[1],
                m.p[2],
                m.yaw,
                m.side * flags as f32,
                m.packed,
                m.fill,
            ] {
                write!(out, "{:08x}", f.to_bits()).unwrap();
            }
        }
        out
    }

    pub fn valid_snapshot(src: &str, depth: f32) -> bool {
        decode(src, depth, 0).is_some()
    }

    pub fn restore(&self, src: &str) -> bool {
        let mut s = self.lock();
        let Some(stamps) = decode(src, s.depth, s.level) else {
            return false;
        };
        s.clear();
        for mut m in stamps {
            if m.level == s.level {
                let exposure = s.exposure(m.p);
                if exposure <= 0. {
                    continue;
                }
                m.canopy = exposure < 1.;
            }
            s.insert(m);
        }
        s.dirty = true;
        true
    }
}

fn decode(src: &str, depth: f32, level: u64) -> Option<Vec<Stamp>> {
    let (text, width, limit) = if let Some(v) = src.strip_prefix("p2:") {
        if v.is_empty() {
            return None;
        }
        (v, 72, MAX_HISTORY)
    } else {
        (src, 56, LIMIT)
    };
    if text.len() > limit * width
        || text.len() % width != 0
        || !text.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let mut stamps = Vec::with_capacity(text.len() / width);
    for chunk in text.as_bytes().chunks_exact(width) {
        let map = if width == 72 {
            u64::from_str_radix(std::str::from_utf8(&chunk[..16]).ok()?, 16).ok()?
        } else {
            level
        };
        let mut fields = [0.; 7];
        for (f, b) in fields.iter_mut().zip(chunk[width - 56..].chunks_exact(8)) {
            *f = f32::from_bits(u32::from_str_radix(std::str::from_utf8(b).ok()?, 16).ok()?);
            if !f.is_finite() || f.abs() > 1e6 {
                return None;
            }
        }
        let [x, y, z, yaw, side, packed, fill] = fields;
        if side.fract() != 0.
            || !(1.0..=if width == 72 { 4. } else { 1. }).contains(&side.abs())
            || !(0.0..=depth).contains(&packed)
            || !(0.0..=depth).contains(&fill)
        {
            return None;
        }
        let flags = side.abs() as u8 - 1;
        stamps.push(Stamp {
            p: [x, y, z],
            yaw,
            side: side.signum(),
            packed,
            fill,
            level: map,
            order: 0,
            npc: flags & 1 != 0,
            canopy: flags & 2 != 0,
        });
    }
    Some(stamps)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn field(depth: f32, leaf: bool) -> SnowTracks {
        let plane = |h| [[-16., h, -16.], [16., h, -16.], [-16., h, 16.]];
        let tracks = SnowTracks::default();
        let mut triangles = vec![(plane(0.), false)];
        if leaf {
            triangles.push((plane(4.), true));
        }
        tracks.set_cover(RainCover::from_classified_triangles(
            [-16., 0., -16., 16., 5., 16.],
            triangles,
        ));
        tracks.update(depth, 0.4, 0.1, 1., true);
        tracks
    }
    const FOOT: [f32; 3] = [-4., 0., -3.];
    #[test]
    fn mesh_relief_keeps_filling_after_material_visibility_saturates() {
        let t = field(22., false);
        t.footstep(FOOT, 0., false);
        let mut bytes = [0; GPU_BYTES];
        let stamp = GRID * GRID * 4;
        let depth = |data: &[u8]| f32::from_le_bytes(data[stamp + 28..stamp + 32].try_into().unwrap());
        assert_eq!(t.take_gpu(FOOT, &mut bytes), Some(true));
        assert!((depth(&bytes) - 0.059).abs() < 0.0001);
        assert_eq!(t.take_gpu(FOOT, &mut bytes), None);
        let shade = bytes[stamp + 12..stamp + 16].to_vec();
        t.update(23., 0.4, 0.1, 1., false);
        assert_eq!(t.take_gpu(FOOT, &mut bytes), Some(true));
        assert_eq!(&bytes[stamp + 12..stamp + 16], shade.as_slice());
        assert!((depth(&bytes) - 0.049).abs() < 0.0001);
    }

    #[test]
    fn drag_follows_mass_and_solid_roofs_even_with_rendering_disabled() {
        let t = field(4., false);
        assert_eq!(t.speed_scale(FOOT), 1.);
        t.update(14., 0.4, 0.1, 0., false);
        assert!((t.speed_scale(FOOT) - 0.95).abs() < 1e-6);
        t.update(24., 0.4, 0.1, 0., false);
        assert!((t.speed_scale(FOOT) - 0.90).abs() < 1e-6);
        assert_eq!(t.speed_scale([-4., -3., -3.]), 1.);
        assert_eq!(t.speed_scale([40., 0., 40.]), 1.);
        let canopy = field(24., true);
        assert!((0.91..0.95).contains(&canopy.speed_scale(FOOT)));
        t.footstep(FOOT, 0., true);
        assert!(t.speed_scale(FOOT) > 0.90);
        assert_eq!(t.take_gpu([0.; 3], &mut [0; GPU_BYTES]), Some(false));
        assert_eq!(t.stats(), (1, 1, 0));
    }

    #[test]
    fn snow_contact_sound_uses_pre_step_depth_without_mutating_for_npcs() {
        let t = field(12., false);
        let fresh = t.footstep(FOOT, 0., true);
        assert_eq!(fresh.depth_cm, 12.);
        assert_eq!(fresh.packed_fraction, 0.);
        let old = t.snapshot();
        let sampled = t.footing(FOOT);
        assert_eq!(old, t.snapshot());
        let next = t.footstep(FOOT, 0., true);
        assert_eq!(next, sampled);
        assert!(next.packed_fraction > 0.39 && next.depth_cm < 9.);
        t.update(12., 0., 0., 0., true);
        assert_eq!(fresh, t.footstep(FOOT, 0., false));
        assert!(t.snapshot().is_empty());
    }

    #[test]
    fn compaction_conserves_water_fresh_snow_and_thaw_erase_depressions() {
        let t = field(10., false);
        t.footstep(FOOT, 0., true);
        assert_eq!(t.lock().stamps[0].packed, 4.);
        t.footstep(FOOT, 0., true);
        assert!((t.lock().stamps[0].packed - 6.4).abs() < 1e-5);
        assert_eq!(t.stats(), (2, 1, 0));
        let before = t.lock().stamps[0].visibility();
        t.update(11., 0.4, 0.1, 1., false);
        assert!(t.lock().stamps[0].visibility() < before);
        t.update(15., 0.4, 0.1, 1., false);
        assert!(t.snapshot().is_empty());
        t.footstep(FOOT, 0., false);
        t.update(1., 0.4, 0.1, 1., false);
        assert_eq!(t.lock().stamps[0].packed, 1.);
        t.update(0., 0.4, 0.1, 1., false);
        assert!(!t.active());
        assert!(t.snapshot().is_empty());
    }

    #[test]
    fn contacts_bound_history_cross_negative_cells_and_round_trip_exactly() {
        let t = field(24., false);
        let mut gpu = [0; GPU_BYTES];
        t.footstep(FOOT, 0., true);
        assert_eq!(t.take_gpu([0.; 3], &mut gpu), Some(true));
        for x in [11, 12] {
            for z in [12, 13] {
                assert_eq!(gpu[4 * (x + 16 * z)], 1);
            }
        }
        assert_eq!(t.take_gpu([0.; 3], &mut gpu), None);
        for i in 0..80 {
            t.footstep(
                [-12. + 0.5 * (i % 20) as f32, 0., -9. + (i / 20) as f32],
                0.7,
                i % 2 == 0,
            );
        }
        let src = t.snapshot();
        assert_eq!(src.len(), LIMIT * 56);
        let dst = field(24., false);
        assert!(dst.restore(&src));
        assert_eq!(dst.snapshot(), src);
        for bad in [
            &src[1..],
            &format!("{src}{src}"),
            &format!("7fc00000{}", &src[8..]),
        ] {
            assert!(!dst.restore(bad));
            assert_eq!(dst.snapshot(), src);
        }
        assert!(!SnowTracks::valid_snapshot(&src, 2.));
        dst.update(24., 0.4, 0.1, 1., true);
        assert!(dst.snapshot().is_empty());
    }
    #[test]
    fn submerged_support_is_dry_for_tracks_and_does_not_stack_movement_penalties() {
        let t = field(24., false);
        t.configure(24., cfg(128), false);
        // The same plane emerges from the water at x = -3.
        t.set_water_test(|p| p[0] < -3. && p[1] < 0.2);
        assert!(t.npc_footstep(FOOT, 0., true).is_none());
        assert_eq!(t.footstep(FOOT, 0., true), SnowFooting::default());
        assert_eq!(t.speed_scale(FOOT), 1.);
        assert!(t.snapshot().is_empty());
        assert!(t.npc_footstep([-2., 0., -3.], 0., true).is_some());
        assert_eq!(t.stats().1, 1);
    }

    #[test]
    fn drag_samples_existing_path_not_the_step_just_taken() {
        let t = field(24., false);
        t.footstep(FOOT, 0., true);
        let here = [-4., 0., -3.1];
        assert!((t.speed_scale_moving(here, [0., 0., -4.]) - 0.9).abs() < 1e-6);
        assert!(t.speed_scale_moving(here, [0., 0., 4.]) > 0.9);
    }

    fn cfg(capacity: usize) -> TrackConfig {
        TrackConfig {
            capacity,
            npc_radius: 24.,
            npc_budget: 8,
            underground: false,
            compaction: 0.4,
            drag: 0.1,
            strength: 1.,
        }
    }
    #[test]
    fn history_selects_nearest_and_revisits_without_redundant_uploads() {
        let t = field(24., false);
        t.configure(24., cfg(128), false);
        for i in 0..120 {
            t.footstep([-14. + 0.19 * i as f32, 0., -13.], 0., true);
        }
        let mut bytes = [0; GPU_BYTES];
        let left = [-14., 1., -13.];
        assert_eq!(t.take_gpu(left, &mut bytes), Some(true));
        let original = bytes;
        assert_eq!(t.history_stats().3, 64);
        assert!(t.lock().previous.iter().all(|&(i, ..)| i <= 64));
        assert_eq!(t.take_gpu([-13.4, 1., -13.], &mut bytes), None);
        assert!(t.npc_footstep([10., 0., -12.], 0., true).is_some());
        assert_eq!(t.take_gpu(left, &mut bytes), None);
        assert_eq!(t.take_gpu([9., 1., -13.], &mut bytes), Some(true));
        assert_ne!(original, bytes);
        assert_eq!(t.take_gpu(left, &mut bytes), Some(true));
        assert_eq!(bytes, original);
        let snap = t.snapshot();
        assert_eq!(snap.len(), 3 + 121 * 72);
        assert!(t.restore(&snap));
        assert_eq!(t.snapshot(), snap);
        assert!(!t.restore(&snap[..snap.len() - 1]));
        assert_eq!(t.snapshot(), snap);
    }
    #[test]
    fn crowd_preserves_player_history_and_cell_index_after_eviction() {
        let t = field(24., false);
        t.configure(24., cfg(128), false);
        for i in 0..40 {
            t.footstep([-12. + 0.25 * i as f32, 0., -13.], 0., true);
        }
        for i in 0..300 {
            let at = [-12. + 0.3 * (i % 40) as f32, 0., -11. + (i / 40) as f32];
            let p = t.npc_footstep(at, 0., true).unwrap();
            assert!(t.footing(p).packed_fraction > 0.);
        }
        assert_eq!(t.stats().1, 128);
        assert_eq!(t.history_stats().2, 32);
        t.configure(24., cfg(64), false);
        assert_eq!(t.stats().1, 64);
        assert!(t.history_stats().2 >= 16);
        let s = t.lock();
        assert_eq!(s.pages.values().map(Vec::len).sum::<usize>(), 64);
        for (i, m) in s.stamps.iter().enumerate() {
            assert_eq!(s.nearby(m.p, 0.1, true), Some(i));
        }
    }
    #[test]
    fn separate_floors_and_maps_survive_underground_save_and_return() {
        let t = field(24., false);
        let lab = field(24., false);
        t.set_level("Factory");
        lab.set_level("labx8");
        t.footstep(FOOT, 0., true);
        assert_eq!(t.footing([-4., 3., -3.]).packed_fraction, 0.);
        t.exchange_cover(&lab);
        assert!(t.take_travel());
        assert!(!t.take_travel());
        let underground = TrackConfig {
            underground: true,
            ..cfg(512)
        };
        t.configure(24., underground, false);
        assert!(!t.active());
        assert_eq!(t.footing(FOOT).depth_cm, 0.);
        let snap = t.snapshot();
        assert!(snap.starts_with("p2:"));
        let loaded = field(24., false);
        loaded.set_level("labx8");
        loaded.configure(24., underground, false);
        assert!(loaded.restore(&snap));
        assert_eq!(loaded.snapshot(), snap);
        loaded.exchange_cover(&lab);
        loaded.configure(24., cfg(512), false);
        assert_eq!(loaded.footing(FOOT).packed_fraction, 0.4);
        loaded.configure(0., cfg(512), false);
        assert!(loaded.snapshot().is_empty());
    }
    #[test]
    fn extended_format_is_bounded_and_validates_flags() {
        let t = field(24., false);
        t.configure(24., cfg(MAX_HISTORY), false);
        for i in 0..MAX_HISTORY {
            t.npc_footstep(
                [
                    -12. + 0.25 * (i % 32) as f32,
                    0.,
                    -12. + 0.25 * (i / 32) as f32,
                ],
                0.,
                true,
            )
            .unwrap();
        }
        let src = t.snapshot();
        assert_eq!(src.len(), MAX_HISTORY * 72 + 3);
        assert!(t.restore(&src));
        assert_eq!(src, t.snapshot());
        for malformed in [
            "p2:".into(),
            format!("{src}{}", &src[3..75]),
            format!("{}40a00000{}", &src[..51], &src[59..]),
        ] {
            assert!(!t.restore(&malformed));
        }
        t.configure(24., cfg(64), false);
        assert!(t.restore(&src));
        assert_eq!(t.stats().1, 64);
    }
}
