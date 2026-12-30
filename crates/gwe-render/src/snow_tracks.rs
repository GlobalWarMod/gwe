//! Bounded local snow compaction. Physics writes once per step, the renderer
//! consumes a quantized snapshot. No per-step mesh, texture or draw call.
use crate::rain_cover::RainCover;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard,
};

const LIMIT: usize = 64;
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

#[derive(Default, Clone)]
pub struct SnowTracks(Arc<Shared>);

#[derive(Default)]
struct Shared {
    active: AtomicBool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    cover: Option<RainCover>,
    stamps: Vec<Stamp>,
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

    fn visibility(&self) -> u8 {
        // Fresh snow fills a depression from the bottom. Quantize only the
        // lighting response, preserving the mass and sub-frame increments.
        let cm = (self.packed * (2. / 3.) - self.fill).max(0.);
        (255. * (cm / 4.).min(1.).sqrt()).round() as u8
    }
}

impl State {
    fn exposure(&self, p: [f32; 3]) -> f32 {
        self.cover.as_ref().map_or(0., |c| c.snow_exposure(p))
    }
}

impl SnowTracks {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn active(&self) -> bool {
        self.0.active.load(Ordering::Acquire)
    }

    pub(crate) fn set_cover(&self, cover: Option<RainCover>) {
        let mut s = self.lock();
        s.cover = cover;
        s.stamps.clear();
        s.dirty = true;
    }

    pub fn update(&self, depth: f32, compaction: f32, drag: f32, strength: f32, reset: bool) {
        let mut s = self.lock();
        let delta = depth - s.depth;
        if reset || depth <= 0. {
            s.dirty |= !s.stamps.is_empty();
            s.stamps.clear();
        } else if delta != 0. {
            let State {
                stamps,
                dirty,
                cover,
                ..
            } = &mut *s;
            for step in stamps.iter_mut() {
                let exposure = cover.as_ref().map_or(0., |c| c.snow_exposure(step.p));
                let prev = step.visibility();
                step.packed = step.packed.min(depth * exposure);
                step.fill = (step.fill + delta * exposure).max(0.);
                *dirty |= prev != step.visibility();
            }
            stamps.retain(|step| step.visibility() > 0);
        }
        s.depth = depth;
        s.compaction = compaction;
        s.drag = drag;
        s.dirty |= strength != s.strength && !s.stamps.is_empty();
        s.strength = strength;
        self.0
            .active
            .store(depth > 0. && s.cover.is_some(), Ordering::Release);
    }

    /// The capsule strides over a pair of footprints. A previously packed
    /// path offers less resistance. Packed water counts as 1/12 loose depth.
    pub fn speed_scale(&self, p: [f32; 3]) -> f32 {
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
        let packed = s
            .stamps
            .iter()
            .rev()
            .filter(|m| m.near(p, 0.42))
            .map(|m| m.packed)
            .fold(0., f32::max)
            .min(depth);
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
        let packed = s
            .stamps
            .iter()
            .rev()
            .find(|m| m.near(p, 0.18))
            .map_or(0., |m| m.packed);
        SnowFooting::new(mass, packed)
    }

    pub fn footstep(&self, mut p: [f32; 3], yaw: f32, right: bool) -> SnowFooting {
        if !self.active() || !p.iter().all(|v| v.is_finite()) || !yaw.is_finite() {
            return SnowFooting::default();
        }
        let side = if right { 1. } else { -1. };
        let (sin, cos) = yaw.sin_cos();
        p[0] += 0.105 * side * cos;
        p[2] -= 0.105 * side * sin;
        let mut s = self.lock();
        let mass = s.depth * s.exposure(p);
        if mass <= 0. {
            return SnowFooting::default();
        }
        let old = s.stamps.iter().rposition(|m| m.near(p, 0.105));
        let packed = old.map_or(0., |i| s.stamps[i].packed.min(mass));
        let footing = SnowFooting::new(mass, packed);
        if s.compaction <= 0. {
            return footing;
        }
        if let Some(i) = old {
            s.stamps.remove(i);
        }
        let step = Stamp {
            p,
            yaw,
            side,
            packed: packed + (mass - packed) * s.compaction,
            fill: 0.,
        };
        if s.stamps.len() == LIMIT {
            s.stamps.remove(0);
        }
        s.stamps.push(step);
        s.dirty = true;
        s.contacts += 1;
        footing
    }

    pub fn stats(&self) -> (u64, usize, u64) {
        let s = self.lock();
        (s.contacts, s.stamps.len(), s.updates)
    }

    /// Four most recent candidates per 1 m cell. The toroidal hash only
    /// culls candidates. World-space bounds reject collisions and other floors.
    pub(crate) fn take_gpu(&self, out: &mut [u8; GPU_BYTES]) -> Option<bool> {
        let mut s = self.lock();
        if !std::mem::take(&mut s.dirty) {
            return None;
        }
        if s.stamps.is_empty() || s.strength == 0. {
            return Some(false);
        }
        out.fill(0);
        for (i, m) in s.stamps.iter().enumerate() {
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
                0.,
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

    /// Seven IEEE-754 fields per stamp. Hex is locale independent, bounded,
    /// and preserves every bit through the existing Weather/Time string codec.
    pub fn snapshot(&self) -> String {
        use std::fmt::Write;
        let s = self.lock();
        let mut out = String::with_capacity(s.stamps.len() * 56);
        for m in &s.stamps {
            for f in [m.p[0], m.p[1], m.p[2], m.yaw, m.side, m.packed, m.fill] {
                write!(out, "{:08x}", f.to_bits()).unwrap();
            }
        }
        out
    }

    pub fn valid_snapshot(src: &str, depth: f32) -> bool {
        decode(src, depth).is_some()
    }

    pub fn restore(&self, src: &str) -> bool {
        let mut s = self.lock();
        let Some(mut stamps) = decode(src, s.depth) else {
            return false;
        };
        stamps.retain(|m| s.exposure(m.p) > 0.);
        s.stamps = stamps;
        s.dirty = true;
        true
    }
}

fn decode(src: &str, depth: f32) -> Option<Vec<Stamp>> {
    if src.len() > LIMIT * 56 || src.len() % 56 != 0 || !src.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let mut stamps = Vec::with_capacity(src.len() / 56);
    for chunk in src.as_bytes().chunks_exact(56) {
        let mut fields = [0.; 7];
        for (f, b) in fields.iter_mut().zip(chunk.chunks_exact(8)) {
            *f = f32::from_bits(u32::from_str_radix(std::str::from_utf8(b).ok()?, 16).ok()?);
            if !f.is_finite() || f.abs() > 1e6 {
                return None;
            }
        }
        let [x, y, z, yaw, side, packed, fill] = fields;
        if side.abs() != 1. || !(0.0..=depth).contains(&packed) || !(0.0..=depth).contains(&fill) {
            return None;
        }
        stamps.push(Stamp {
            p: [x, y, z],
            yaw,
            side,
            packed,
            fill,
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
        assert_eq!(t.take_gpu(&mut [0; GPU_BYTES]), Some(false));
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
        assert_eq!(t.take_gpu(&mut gpu), Some(true));
        for x in [11, 12] {
            for z in [12, 13] {
                assert_eq!(gpu[4 * (x + 16 * z)], 1);
            }
        }
        assert_eq!(t.take_gpu(&mut gpu), None);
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
}
