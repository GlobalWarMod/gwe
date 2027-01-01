//! Local ice fatigue shared by the player controller and water rendering.
use crate::rain_cover::RainCover;
use std::fmt::Write;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicU8, Ordering},
};

const ENABLED: u8 = 1;
const FROZEN: u8 = 2;
const WATER: u8 = 4;
const LEVEL_LIMIT: usize = 16;
const HISTORY_LIMIT: usize = 128;
const CONTACT_TOLERANCE_M: f32 = 0.05;
const CRACK_RADIUS_MIN_M: f32 = 0.25;

#[derive(Default)]
pub(crate) struct IceSupport {
    status: AtomicU8,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    level: u64,
    cover: Option<Arc<RainCover>>,
    cm: [f32; 3],
    min_cm: f32,
    load_kg: f32,
    snow_kg_m2: f32,
    radius: f32,
    marks: Vec<Mark>,
}

#[derive(Clone, Copy)]
struct Mark {
    level: u64,
    xz: [f32; 2],
    radius: f32,
    damage: f32,
}

impl Mark {
    fn contains(&self, xz: [f32; 2]) -> bool {
        // Same fracture planes as ice_surface in water_ice_contact.wgsl.
        // Leave the maximum east/west extent at the configured radius.
        let x = (xz[0] - self.xz[0]) / self.radius;
        let z = (xz[1] - self.xz[1]) / self.radius;
        x.abs() <= 1.
            && (0.17 * x + 1.17 * z).abs() <= 1.
            && (0.89 * x + 0.81 * z).abs() <= 1.
            && (0.74 * x - 0.77 * z).abs() <= 1.
            && 0.32 * x - 1.08 * z <= 1.
    }

    fn fields(self) -> [f32; 4] {
        [self.xz[0], self.xz[1], self.radius, self.damage]
    }
}

impl IceSupport {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn enabled(&self) -> bool {
        self.status.load(Ordering::Acquire) & ENABLED != 0
    }

    pub(crate) fn active(&self) -> bool {
        self.status.load(Ordering::Acquire) & FROZEN != 0
    }

    pub(crate) fn set_level(&self, level: u64) {
        let mut state = self.lock();
        if state.level != level {
            state.level = level;
            self.status.fetch_and(WATER, Ordering::Release);
        }
    }

    pub(crate) fn change_scene(&self, level: u64, cover: Option<Arc<RainCover>>) {
        let mut state = self.lock();
        state.level = level;
        state.cover = cover.filter(|cover| cover.shore_bytes() != 0);
        self.status.store(
            if state.cover.is_some() { WATER } else { 0 },
            Ordering::Release,
        );
    }

    pub(crate) fn configure(
        &self,
        cm: [f32; 3],
        air_c: f32,
        elapsed_game_s: f32,
        min_cm: f32,
        load_kg: f32,
        radius: f32,
        snow_kg_m2: f32,
    ) {
        let enabled =
            min_cm.is_finite() && min_cm > 0. && load_kg.is_finite() && radius.is_finite();
        let status = self.status.load(Ordering::Acquire);
        if status & WATER == 0 || !enabled && status & ENABLED == 0 {
            return;
        }
        let mut state = self.lock();
        if state.cover.is_none() {
            return;
        }
        if !enabled {
            self.status.store(WATER, Ordering::Release);
            return;
        }
        state.cm = cm.map(|v| if v.is_finite() { v.clamp(0., 300.) } else { 0. });
        state.min_cm = min_cm.clamp(1., 40.);
        state.load_kg = load_kg.clamp(10., 300.);
        state.snow_kg_m2 = if snow_kg_m2.is_finite() { snow_kg_m2.clamp(0., 100.) } else { 0. };
        state.radius = radius.clamp(0.4, 3.);
        let frozen = state.cm.iter().any(|&v| v > 0.);
        if frozen && air_c.is_finite() && elapsed_game_s.is_finite() && elapsed_game_s > 0. {
            state.heal(air_c, elapsed_game_s);
        }
        self.status.store(
            WATER | ENABLED | if frozen { FROZEN } else { 0 },
            Ordering::Release,
        );
    }

    pub(crate) fn surface(&self, x: f32, z: f32) -> Option<f32> {
        if !self.active() || !valid_xz([x, z]) {
            return None;
        }
        let state = self.lock();
        if !self.active() {
            return None;
        }
        state.cover.as_ref()?.water_surface(x, z).map(|(y, _)| y)
    }

    /// Read the actual closed area without applying any load (e.g. a swimmer below ice).
    pub(crate) fn closed(&self, x: f32, z: f32) -> bool {
        if !self.active() || !valid_xz([x, z]) {
            return false;
        }
        let state = self.lock();
        let Some((_, shore)) = state.cover.as_ref().and_then(|c| c.water_surface(x, z)) else {
            return false;
        };
        self.active() && ice_layer([x, z], shore, state.cm).1 >= 0.95
            && !state.marks.iter().any(|m| m.level == state.level && m.damage == 1. && m.contains([x, z]))
    }

    pub(crate) fn contact(
        &self, [x, y, z]: [f32; 3], down_speed: f32, dt: f32, mass: Option<f32>,
    ) -> Option<f32> {
        if !self.active()
            || !valid_xz([x, z])
            || !y.is_finite()
            || !down_speed.is_finite()
            || down_speed < 0.
            || !dt.is_finite()
            || dt <= 0.
        {
            return None;
        }
        let mut state = self.lock();
        if !self.active() {
            return None;
        }
        let cover = state.cover.as_ref()?;
        let (surface, shore_m) = cover.water_surface(x, z)?;
        if (surface - y).abs() > CONTACT_TOLERANCE_M {
            return None;
        }
        let (cm, fraction) = ice_layer([x, z], shore_m, state.cm);
        if fraction < 0.95 {
            return None;
        }
        let kg = mass.unwrap_or(state.load_kg);
        if !kg.is_finite() || kg <= 0. {
            return None;
        }
        // The local contact bends a patch of ice roughly the size of the
        // fracture footprint. Shelter and thin fringe ice carry less snow.
        let snow_kg = if state.snow_kg_m2 > 0. {
            1.5 * state.snow_kg_m2 * cover.snow_exposure([x, surface, z])
        } else {
            0.
        };
        let capacity = (cm / state.min_cm).powi(2) * (80. / (kg + snow_kg));
        state
            .bear([x, z], capacity, down_speed, dt.min(0.25))
            .then_some(surface)
    }

    pub(crate) fn damage(&self) -> Vec<[f32; 4]> {
        if !self.active() {
            return Vec::new();
        }
        let state = self.lock();
        if !self.active() {
            return Vec::new();
        }
        state
            .marks
            .iter()
            .filter(|m| m.level == state.level)
            .map(|m| m.fields())
            .collect()
    }

    pub(crate) fn clear(&self) {
        let mut state = self.lock();
        state.marks.clear();
        self.status.fetch_and(WATER, Ordering::Release);
    }

    pub(crate) fn snapshot(&self) -> String {
        let state = self.lock();
        if state.marks.is_empty() {
            return String::new();
        }
        let mut out = String::with_capacity(3 + 48 * state.marks.len());
        out.push_str("i1:");
        for mark in &state.marks {
            write!(out, "{:016x}", mark.level).unwrap();
            for f in mark.fields() {
                write!(out, "{:08x}", f.to_bits()).unwrap();
            }
        }
        out
    }

    pub(crate) fn valid_snapshot(src: &str) -> bool {
        decode(src).is_some()
    }

    pub(crate) fn restore(&self, src: &str) -> bool {
        let Some(marks) = decode(src) else {
            return false;
        };
        self.lock().marks = marks;
        true
    }
}

impl State {
    fn bear(&mut self, xz: [f32; 2], capacity: f32, down_speed: f32, dt: f32) -> bool {
        let mut stressed = None;
        for (i, mark) in self.marks.iter().enumerate() {
            if mark.level != self.level || !mark.contains(xz) {
                continue;
            }
            if mark.damage == 1. {
                return false;
            }
            if stressed.is_none_or(|old: usize| self.marks[old].damage < mark.damage) {
                stressed = Some(i);
            }
        }
        // A squat or a walk stresses marginal ice over time. Landings above
        // 2 m/s also deliver a one-substep impulse proportional to the excess energy.
        let fatigue = ((1.6 - capacity) / 0.6).clamp(0., 1.) * dt;
        let impact = 0.12 * (down_speed - 2.).clamp(0., 80.).powi(2) / capacity.max(1.);
        let added = if capacity < 1. { 1. } else { fatigue + impact };
        if added <= 0. {
            return true;
        }
        if let Some(i) = stressed {
            let mut mark = self.marks.remove(i);
            mark.damage = (mark.damage + added).min(1.);
            self.marks.push(mark);
            return mark.damage < 1.;
        }
        let mark = Mark {
            level: self.level,
            xz,
            radius: self.radius,
            damage: added.min(1.),
        };
        self.insert(mark);
        mark.damage < 1.
    }

    fn insert(&mut self, mark: Mark) {
        let scoped = self.marks.iter().filter(|m| m.level == self.level).count() == LEVEL_LIMIT;
        if scoped || self.marks.len() == HISTORY_LIMIT {
            // Older cracks are replaced before open water.
            let candidate = self
                .marks
                .iter()
                .enumerate()
                .filter(|(_, m)| !scoped || m.level == self.level)
                .min_by_key(|(_, m)| m.damage == 1.);
            if let Some((i, _)) = candidate {
                self.marks.remove(i);
            }
        }
        self.marks.push(mark);
    }

    fn heal(&mut self, air_c: f32, elapsed_game_s: f32) {
        let freezing_hours = (-air_c / 10.).clamp(0., 3.) * (elapsed_game_s / 3600.);
        if freezing_hours <= 0. {
            return;
        }
        // Keep the remaining open area unsupported while its edge grows inward.
        self.marks.retain_mut(|mark| {
            let mut hours = freezing_hours;
            if mark.damage == 1. {
                let close_hours = (mark.radius - CRACK_RADIUS_MIN_M) / 0.6;
                if hours < close_hours {
                    mark.radius -= hours * 0.6;
                    return true;
                }
                hours -= close_hours;
                mark.radius = CRACK_RADIUS_MIN_M;
                mark.damage = 0.7;
            }
            mark.damage -= hours * 0.65;
            mark.damage > 0.
        });
    }
}

fn valid_xz(xz: [f32; 2]) -> bool {
    xz.into_iter().all(|v| v.abs() < 1e8)
}

fn decode(src: &str) -> Option<Vec<Mark>> {
    if src.is_empty() {
        return Some(Vec::new());
    }
    let data = src.strip_prefix("i1:")?;
    if data.is_empty()
        || data.len() > HISTORY_LIMIT * 48
        || data.len() % 48 != 0
        || !data.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let mut marks: Vec<Mark> = Vec::with_capacity(data.len() / 48);
    for i in (0..data.len()).step_by(48) {
        let chunk = &data[i..i + 48];
        let level = u64::from_str_radix(&chunk[..16], 16).ok()?;
        let mut fields = [0.; 4];
        for (j, f) in fields.iter_mut().enumerate() {
            let start = 16 + j * 8;
            *f = f32::from_bits(u32::from_str_radix(&chunk[start..start + 8], 16).ok()?);
        }
        let [x, z, radius, damage] = fields;
        if !valid_xz([x, z])
            || !(CRACK_RADIUS_MIN_M..=3.).contains(&radius)
            || !(damage > 0. && damage <= 1.)
            || marks.iter().filter(|m| m.level == level).count() >= LEVEL_LIMIT
        {
            return None;
        }
        marks.push(Mark {
            level,
            xz: [x, z],
            radius,
            damage,
        });
    }
    Some(marks)
}

// Match water_ice.wgsl: lattice low bits, two spatial scales and the shoreline
// mix across three thermal bands. Thickness stays in centimetres.
fn ice_layer([x, z]: [f32; 2], shore_m: f32, cm: [f32; 3]) -> (f32, f32) {
    let drift = ice_noise(x * 0.83, z * 0.83);
    let fine = ice_noise(x * 4.7, z * 4.7);
    let d = (shore_m + (drift - 0.5) * 1.15 + (fine - 0.5) * 0.29).max(0.);
    let inner = mix(cm[0], cm[1], smoothstep(0.15, 2.6, d));
    let thick = mix(inner, cm[2], smoothstep(2.6, 6.8, d));
    let seeds = 0.016 + 0.13 * fine + 0.11 * drift;
    (thick, smoothstep(0., 0.22, thick - seeds))
}

fn mix(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

fn smoothstep(a: f32, b: f32, v: f32) -> f32 {
    let t = ((v - a) / (b - a)).clamp(0., 1.);
    t * t * (3. - 2. * t)
}

fn ice_noise(x: f32, z: f32) -> f32 {
    let u = x.floor();
    let v = z.floor();
    let fx = smoothstep(0., 1., x - u);
    let fz = smoothstep(0., 1., z - v);
    let hash = |x: f32, z: f32| {
        let mut h = (x as i32 as u32)
            .wrapping_mul(0x9E3779B1)
            .wrapping_add((z as i32 as u32).wrapping_mul(0x85EBCA77))
            .wrapping_add(0xC2B2AE3D);
        h = (h ^ (h >> 16)).wrapping_mul(0x7FEB352D);
        h = (h ^ (h >> 15)).wrapping_mul(0x846CA68B);
        h ^= h >> 16;
        (h & 65535) as f32 * (1. / 65536.)
    };
    let a = mix(hash(u, v), hash(u + 1., v), fx);
    let b = mix(hash(u, v + 1.), hash(u + 1., v + 1.), fx);
    mix(a, b, fz)
}

#[cfg(test)]
mod tests {
    use crate::{rain_cover::RainCover, snow_tracks::SnowTracks};

    const FEET: [f32; 3] = [0., 2., 0.];

    fn lake(tracks: &SnowTracks, wet: bool) {
        let a = [-10., 2., -10.];
        let b = [10., 2., -10.];
        let c = [-10., 2., 10.];
        let d = [10., 2., 10.];
        tracks.set_cover(RainCover::from_surface_triangles(
            [-12., -3., -12., 12., 6., 12.],
            [([a, b, c], false, wet), ([b, d, c], false, wet)],
        ));
    }

    fn field(cm: f32) -> SnowTracks {
        let tracks = SnowTracks::default();
        tracks.set_level("lake");
        lake(&tracks, true);
        configure(&tracks, cm, 5., 80.);
        tracks
    }

    fn configure(tracks: &SnowTracks, cm: f32, min_cm: f32, kg: f32) {
        tracks.configure_ice([cm; 3], -10., 0., min_cm, kg, 1.15);
    }

    #[test]
    fn support_requires_the_frozen_water_plane_and_resets_to_disabled() {
        let tracks = field(12.);
        assert!(tracks.ice_active());
        assert_eq!(tracks.ice_surface(0., 0.), Some(2.));
        for feet in [[0., 3., 0.], [0., 1., 0.], [11., 2., 0.]] {
            assert_eq!(tracks.ice_contact(feet, 8., 0.02), None);
        }
        assert_eq!(tracks.ice_contact(FEET, -1., 0.02), None);
        assert!(tracks.ice_damage().is_empty());
        for _ in 0..120 {
            assert_eq!(tracks.ice_contact(FEET, 0.2, 0.02), Some(2.));
        }
        assert!(tracks.ice_damage().is_empty());
        configure(&tracks, 0.1, 5., 80.);
        assert_eq!(tracks.ice_contact(FEET, 0., 0.02), None);
        assert!(tracks.ice_damage().is_empty());
        configure(&tracks, 0., 5., 80.);
        assert!(tracks.ice_enabled());
        assert!(!tracks.ice_active());
        configure(&tracks, 12., 0., 80.);
        assert!(!tracks.ice_enabled());
        configure(&tracks, 12., 5., 80.);
        tracks.reset_ice();
        assert!(!tracks.ice_enabled());
        assert!(!tracks.ice_active());
        configure(&tracks, 12., 5., 80.);
        assert!(tracks.ice_active());
        lake(&tracks, false);
        configure(&tracks, 12., 5., 80.);
        assert!(!tracks.ice_enabled());
        assert!(!tracks.ice_active());
    }

    #[test]
    fn loaded_contacts_share_a_hole_without_changing_the_player_mass() {
        let t = field(8.);
        let dt = 1. / 60.;
        assert!(t.ice_closed(0., 0.));
        assert!(!t.ice_closed(16., 0.));
        for mass in [f32::NAN, f32::INFINITY, -1., 0.] {
            assert_eq!(t.ice_contact_mass(FEET, 0., dt, mass), None);
        }
        assert!(t.ice_damage().is_empty());
        assert_eq!(t.ice_contact_mass(FEET, 0., dt, 60.), Some(2.));
        assert_eq!(t.ice_contact_mass([0., 3., 0.], 0., dt, 500.), None);
        assert!(t.ice_closed(0., 0.));
        assert_eq!(t.ice_contact_mass(FEET, 0., dt, 500.), None);
        assert!(!t.ice_closed(0., 0.));
        assert!(t.ice_closed(2., 0.));
        assert_eq!(t.ice_contact(FEET, 0., dt), None);
        assert_eq!(t.ice_contact([2., 2., 0.], 0., dt), Some(2.));
        assert_eq!(t.ice_damage().len(), 1);
    }

    #[test]
    fn snow_load_stresses_marginal_ice() {
        let baseline = field(6.5);
        let loaded = field(6.5);
        loaded.configure_ice_with_snow([6.5; 3], -10., 0., 5., 80., 1.15, 20.);
        for _ in 0..10 {
            assert!(baseline.ice_contact(FEET, 0., 0.02).is_some());
            assert!(loaded.ice_contact(FEET, 0., 0.02).is_some());
        }
        assert!(baseline.ice_damage().is_empty());
        assert_eq!(loaded.ice_damage().len(), 1);
    }

    #[test]
    fn repeated_contacts_crack_then_break_marginal_ice() {
        let tracks = field(5.2);
        for _ in 0..20 {
            assert_eq!(tracks.ice_contact(FEET, 0., 0.02), Some(2.));
        }
        let [crack] = tracks.ice_damage().try_into().unwrap();
        assert!((0.2..0.5).contains(&crack[3]));
        for _ in 0..50 {
            tracks.ice_contact(FEET, 0., 0.02);
        }
        let [hole] = tracks.ice_damage().try_into().unwrap();
        assert_eq!(hole, [0., 0., 1.15, 1.]);
        assert_eq!(tracks.ice_contact([1.15, 2., 0.], 0., 0.02), None);
        assert_eq!(tracks.ice_contact([1.16, 2., 0.], 0., 0.02), Some(2.));
    }

    #[test]
    fn ice_fracture_extents_match_the_rendered_facets() {
        let mark = super::Mark { xz: [0., 0.], radius: 1., level: 0, damage: 1. };
        assert!(mark.contains([1., 0.]));
        assert!(mark.contains([0., 0.85]));
        assert!(!mark.contains([0., 0.86]));
        assert!(!mark.contains([0.6, 0.6]));
        assert!(mark.contains([-0.6, 0.6]));
    }

    #[test]
    fn landing_and_mass_affect_breakage_and_cold_closes_the_hole() {
        let tracks = field(5.2);
        assert_eq!(tracks.ice_contact(FEET, 5.2, 0.02), None);
        let hole = tracks.ice_damage()[0];
        assert_eq!(hole[3], 1.);
        tracks.configure_ice([12.; 3], 10., 1800., 5., 80., 1.15);
        assert_eq!(tracks.ice_damage()[0], hole);
        tracks.configure_ice([12.; 3], -10., 1800., 5., 80., 1.15);
        let smaller = tracks.ice_damage()[0];
        assert!(smaller[2] < hole[2]);
        assert_eq!(smaller[3], 1.);
        assert_eq!(tracks.ice_contact([1., 2., 0.], 0., 0.02), Some(2.));
        assert_eq!(tracks.ice_contact(FEET, 0., 0.02), None);
        tracks.configure_ice([12.; 3], -10., 7200., 5., 80., 1.15);
        // 1.5 hours close the opening, one more hour heals 0.65 of
        // the residual 0.70 crack. The surface already carries weight.
        assert!((tracks.ice_damage()[0][3] - 0.05).abs() < 0.001);
        assert_eq!(tracks.ice_contact(FEET, 0., 0.02), Some(2.));
        tracks.configure_ice([12.; 3], -10., 600., 5., 80., 1.15);
        assert!(tracks.ice_damage().is_empty());
        assert_eq!(tracks.ice_contact(FEET, 0., 0.02), Some(2.));

        configure(&tracks, 5.2, 5., 150.);
        assert_eq!(tracks.ice_contact(FEET, 0., 0.02), None);
        assert_eq!(tracks.ice_damage()[0][3], 1.);
    }

    #[test]
    fn damage_snapshot_round_trips_and_follows_the_original_level() {
        let source = field(5.2);
        assert_eq!(source.ice_contact(FEET, 5.2, 0.02), None);
        let saved = source.ice_snapshot();
        assert!(SnowTracks::valid_ice_snapshot(&saved));
        let loaded = field(12.);
        let other_level = field(12.);
        other_level.set_level("other lake");
        assert!(loaded.restore_ice(&saved));
        assert_eq!(loaded.ice_snapshot(), saved);
        assert!(!loaded.restore_ice("i1:0000"));
        assert_eq!(loaded.ice_snapshot(), saved);
        loaded.exchange_cover(&other_level);
        configure(&loaded, 12., 5., 80.);
        assert!(loaded.ice_damage().is_empty());
        assert_eq!(loaded.ice_contact(FEET, 0., 0.02), Some(2.));
        loaded.exchange_cover(&other_level);
        configure(&loaded, 12., 5., 80.);
        assert_eq!(loaded.ice_contact(FEET, 0., 0.02), None);
        assert!(loaded.restore_ice(""));
        assert_eq!(loaded.ice_contact(FEET, 0., 0.02), Some(2.));
    }
}
