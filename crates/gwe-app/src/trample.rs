//! Simple CPU trample field of grass footprints (player / NPCs / agents).
//!
//! Instead of a GPU loop over a uniform array of tramplers, every detail
//! instance of the grass (`level.details`) gets a per-instance `bend:
//! vec2<f32>` computed on the CPU ([`TrampleField::bend_at`]) and uploaded
//! with the instance stream ([`gwe_render::DetailInstanceGpu::bend`]). The
//! detail vertex shader bends the stalk away from the footprint by up to
//! ~66° (`amt * 1.15` rad) and lowers its height by `cos`.
//!
//! A [`TrampleField`] holds up to [`MAX_FOOTPRINTS`] circular footprints:
//!
//! * [`TrampleField::begin`] advances the clock (`dt` clamped to 0.1 s) and
//!   decays every footprint strength by `dt / RECOVERY_SECS` (a fresh
//!   footprint fades out in ~[`RECOVERY_SECS`] seconds);
//! * [`TrampleField::add`] records a foot point: an existing footprint within
//!   [`STEP_MERGE`] is refreshed (moved to the new point, strength 1), else a
//!   new one is pushed (evicting the weakest — ties: oldest — over the cap);
//!   a moving entity therefore leaves a decaying trail behind;
//! * [`TrampleField::bend_at`] sums `dir * strength * (1 - d / radius)^2` of
//!   every footprint reaching the blade root (`dir` = normalized instance - footprint
//!   in XZ) and clamps the result length to `1.0` (full press).

/// Maximum number of live footprints kept in one [`TrampleField`].
pub const MAX_FOOTPRINTS: usize = 96;
/// Seconds for a fresh footprint (strength 1) to fade to zero.
pub const RECOVERY_SECS: f32 = 2.5;
/// Footprints farther than this from the camera (XZ, metres) are ignored;
/// larger than the max detail radius (60 m).
pub const TRAMPLE_CULL_DIST: f32 = 45.0;
/// A foot point within this distance (metres) of an existing footprint
/// refreshes it instead of pushing a new one.
pub const STEP_MERGE: f32 = 0.18;
/// Footprint radius of the player (metres).
pub const TRAMPLE_RADIUS_PLAYER: f32 = 0.90;
/// Footprint radius of a decorative NPC / simulated agent (metres).
pub const TRAMPLE_RADIUS_ACTOR: f32 = 0.45;
/// Maximum time step (seconds) used to decay footprints per [`TrampleField::begin`]
/// (a stalled frame or a time jump never wipes the field).
pub const MAX_STEP_SECS: f32 = 0.1;

/// One circular trample footprint: world XZ centre, radius (m) and strength
/// in `(0, 1]` (1 = freshly stepped, decays to 0 in [`RECOVERY_SECS`]).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Footprint {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub radius: f32,
    pub strength: f32,
}

/// CPU trample field of grass footprints (reused `Vec`, no per-frame alloc
/// after warm-up).
#[derive(Clone, Debug, Default)]
pub struct TrampleField {
    footprints: Vec<Footprint>,
    /// Entries below full strength. Once all are fresh the oldest wins
    /// every eviction tie without rescanning the entire field.
    faded: usize,
    /// Time of the last [`Self::begin`] call (animation clock, seconds).
    last_time: f32,
    /// Frame delta of the last [`Self::begin`] call (seconds, clamped).
    dt: f32,
}

impl TrampleField {
    /// An empty field.
    pub fn new() -> Self {
        Self::default()
    }

    /// Advances the field clock to `time` seconds: `dt = clamp(time -
    /// last_time, 0, MAX_STEP_SECS)`, every footprint strength decays by
    /// `dt / RECOVERY_SECS` and footprints whose strength reaches zero are
    /// dropped. Non-finite times only reset the clock.
    pub fn begin(&mut self, time: f32) {
        self.dt = 0.0;
        if !time.is_finite() {
            return;
        }
        if self.last_time.is_finite() && time > self.last_time {
            let dt = (time - self.last_time).clamp(0.0, MAX_STEP_SECS);
            self.dt = dt;
            if dt > 0.0 {
                let decay = dt / RECOVERY_SECS;
                self.faded = 0;
                self.footprints.retain_mut(|f| {
                    f.strength -= decay;
                    self.faded += usize::from(f.strength > 0. && f.strength < 1.);
                    f.strength > 0.0
                });
            }
        }
        self.last_time = time;
    }

    /// Frame delta (seconds, clamped to [`MAX_STEP_SECS`]) of the last
    /// [`Self::begin`] call.
    pub fn dt(&self) -> f32 {
        self.dt
    }

    /// Records a foot point (`feet` = world position) seen from
    /// the camera `cam` (XZ distance cull at [`TRAMPLE_CULL_DIST`]).
    ///
    /// Non-finite inputs and non-positive radii are ignored. An existing
    /// footprint within [`STEP_MERGE`] of `feet` is refreshed (moved to
    /// `feet`, radius and strength 1); otherwise a new footprint is pushed.
    /// Over [`MAX_FOOTPRINTS`] the weakest footprint is evicted (ties: the
    /// oldest, i.e. the lowest index).
    pub fn add(&mut self, feet: [f32; 3], cam: [f32; 3], radius: f32) {
        if !feet.iter().all(|c| c.is_finite())
            || !cam.iter().all(|c| c.is_finite())
            || !(radius.is_finite() && radius > 0.0)
        {
            return;
        }
        let [x, y, z] = feet;
        let dxc = x - cam[0];
        let dzc = z - cam[2];
        if dxc * dxc + dzc * dzc > TRAMPLE_CULL_DIST * TRAMPLE_CULL_DIST {
            return;
        }
        let merge2 = STEP_MERGE * STEP_MERGE;
        for f in &mut self.footprints {
            let dx = f.x - x;
            let dy = f.y - y;
            let dz = f.z - z;
            if dx * dx + dy * dy + dz * dz <= merge2 {
                f.x = x;
                f.y = y;
                f.z = z;
                f.radius = radius;
                self.faded -= usize::from(f.strength < 1.);
                f.strength = 1.0;
                return;
            }
        }
        if self.footprints.len() >= MAX_FOOTPRINTS {
            // Weakest first; strict `<` keeps the earliest (oldest) index on
            // equal strength.
            let mut evict = 0usize;
            if self.faded > 0 {
                let mut weakest = 1.0;
                for (i, f) in self.footprints.iter().enumerate() {
                    if f.strength < weakest {
                        weakest = f.strength;
                        evict = i;
                    }
                }
                self.faded -= 1;
            }
            self.footprints.remove(evict);
        }
        self.footprints.push(Footprint {
            x,
            y,
            z,
            radius,
            strength: 1.0,
        });
    }

    /// Reuse a scratch field per visible cell. Keep footprint order so the
    /// floating-point sum in bend_at matches the full field exactly.
    pub fn select_xz(&mut self, source: &Self, min: [f32; 2], max: [f32; 2]) {
        self.footprints.clear();
        self.faded = 0;
        self.footprints.extend(source.footprints.iter().copied().filter(|f| {
            f.x + f.radius >= min[0]
                && f.x - f.radius <= max[0]
                && f.z + f.radius >= min[1]
                && f.z - f.radius <= max[1]
        }));
        self.faded = self.footprints.iter().filter(|f| f.strength < 1.).count();
    }

    /// Horizontal bend at a blade root. Footprints fade independently with
    /// horizontal distance and vertical separation, then sum to a unit limit.
    pub fn bend_at(&self, [x, y, z]: [f32; 3]) -> [f32; 2] {
        if self.footprints.is_empty() || !(x.is_finite() && y.is_finite() && z.is_finite()) {
            return [0.0, 0.0];
        }
        let mut bx = 0.0f32;
        let mut bz = 0.0f32;
        for f in &self.footprints {
            let r = f.radius;
            if !(r.is_finite() && r > 0.0) || !(f.strength > 0.0) {
                continue;
            }
            let dx = x - f.x;
            let dz = z - f.z;
            let d2 = dx * dx + dz * dz;
            if d2 >= r * r {
                continue;
            }
            let d = d2.sqrt();
            let t = 1.0 - d / r;
            // Allow slopes and actor centres slightly above the root, while
            // rejecting grass on a separate floor beneath or above the source.
            let dy = (y - f.y).abs();
            let height = ((1.35 - dy) / 0.55).clamp(0.0, 1.0);
            let infl = f.strength * t * t * height;
            if !(infl > 0.0) {
                continue;
            }
            let (nx, nz) = if d < 1.0e-3 {
                (1.0, 0.0)
            } else {
                (dx / d, dz / d)
            };
            bx += nx * infl;
            bz += nz * infl;
        }
        let len2 = bx * bx + bz * bz;
        if len2 > 1.0 {
            let inv = 1.0 / len2.sqrt();
            [bx * inv, bz * inv]
        } else {
            [bx, bz]
        }
    }

    /// Number of live footprints.
    pub fn len(&self) -> usize {
        self.footprints.len()
    }

    /// `true` when there are no footprints.
    pub fn is_empty(&self) -> bool {
        self.footprints.is_empty()
    }

    /// Drops every footprint (the clock state is kept).
    pub fn clear(&mut self) {
        self.footprints.clear();
        self.faded = 0;
    }

    /// Live footprints in insertion order (oldest first).
    pub fn footprints(&self) -> &[Footprint] {
        &self.footprints
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAM: [f32; 3] = [0.0, 1.7, 0.0];

    fn fresh() -> TrampleField {
        let mut f = TrampleField::new();
        f.begin(0.0);
        f
    }

    #[test]
    fn bend_points_away_from_footprint_with_smooth_falloff() {
        let mut f = fresh();
        f.add([0.0, 0.0, 0.0], CAM, 0.6);
        assert_eq!(f.len(), 1);
        // d = 0.3, radius 0.6: infl = (1 - 0.5)^2 = 0.25 along +X.
        let b = f.bend_at([0.3, 0.0, 0.0]);
        assert!((b[0] - 0.25).abs() < 1e-6, "bend {b:?}");
        assert!(b[1].abs() < 1e-6, "no Z bend: {b:?}");
        // Direction follows the instance: on the -X side the bend is -X.
        let b = f.bend_at([-0.3, 0.0, 0.0]);
        assert!((b[0] + 0.25).abs() < 1e-6, "bend -X {b:?}");
        // Exactly on the footprint the fallback direction is (1, 0), full.
        let b = f.bend_at([0.0, 0.0, 0.0]);
        assert!((b[0] - 1.0).abs() < 1e-6 && b[1].abs() < 1e-6, "{b:?}");
        // Diagonal point: normalized direction, same distance falloff.
        let b = f.bend_at([0.15, 0.0, 0.15]);
        let d = (0.15f32 * 0.15 + 0.15 * 0.15).sqrt();
        let infl = (1.0 - d / 0.6) * (1.0 - d / 0.6);
        assert!((b[0] - infl * std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-5, "{b:?}");
        assert!((b[1] - infl * std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-5, "{b:?}");
    }

    #[test]
    fn bend_is_zero_outside_the_radius_and_clamps_to_unit_length() {
        let mut f = fresh();
        assert_eq!(f.bend_at([0.0, 0.0, 0.0]), [0.0, 0.0], "empty field");
        f.add([0.0, 0.0, 0.0], CAM, 0.5);
        assert_eq!(f.bend_at([0.5, 0.0, 0.0]), [0.0, 0.0], "at the radius");
        assert_eq!(f.bend_at([1.0, 0.0, 0.5]), [0.0, 0.0], "outside the radius");
        assert_eq!(f.bend_at([f32::NAN, 0.0, 0.0]), [0.0, 0.0], "non-finite query");
        // Many overlapping footprints on the same spot saturate at length 1.
        for i in 0..8 {
            // Distinct spots > STEP_MERGE apart all pointing +X at (0.4, 0).
            f.add([(i as f32 - 4.0) * 0.4, 0.0, 0.0], CAM, 2.0);
        }
        let b = f.bend_at([0.4, 0.0, 0.0]);
        let len = (b[0] * b[0] + b[1] * b[1]).sqrt();
        assert!((len - 1.0).abs() < 1e-5, "clamped length {len} of {b:?}");
        assert!(b[0] > 0.0, "direction kept: {b:?}");
    }

    #[test]
    fn player_bends_grass_alongside_the_step_on_the_same_floor() {
        let mut f = fresh();
        f.add([0.0, 3.0, 0.0], CAM, TRAMPLE_RADIUS_PLAYER);
        assert!(f.bend_at([0.6, 3.0, 0.0])[0] > 0.1);
        assert_eq!(f.bend_at([0.6, 0.0, 0.0]), [0.0, 0.0]);
        f.add([0.0, 0.0, 0.0], CAM, TRAMPLE_RADIUS_PLAYER);
        assert_eq!(f.len(), 2, "stacked steps must not merge");
    }

    #[test]
    fn moving_entity_leaves_a_decaying_trail() {
        let mut f = fresh();
        // A step longer than STEP_MERGE pushes a new footprint each time; the
        // old ones stay behind with their strength decaying.
        let mut t = 0.0f32;
        for i in 0..6 {
            let x = i as f32 * 0.5;
            f.begin(t);
            f.add([x, 0.0, 0.0], CAM, 0.4);
            t += 0.1;
        }
        assert_eq!(f.len(), 6, "trail of 6 footprints");
        for (i, fp) in f.footprints().iter().enumerate() {
            assert!((fp.x - i as f32 * 0.5).abs() < 1e-6);
            let age = 0.5 - i as f32 * 0.1;
            let expect = (1.0 - age / RECOVERY_SECS).max(0.0);
            assert!((fp.strength - expect).abs() < 1e-5, "fp {i}: {}", fp.strength);
        }
        // The oldest footprint still bends the grass behind the entity.
        let b = f.bend_at([0.2, 0.0, 0.0]);
        assert!(b[0] > 0.0, "trail still bends: {b:?}");
        // Trail fades to zero ~RECOVERY_SECS after the last step.
        for _ in 0..40 {
            f.begin(t);
            t += 0.1;
        }
        assert!(f.is_empty(), "trail recovered: {} left", f.len());
        assert_eq!(f.bend_at([0.2, 0.0, 0.0]), [0.0, 0.0]);
    }

    #[test]
    fn refresh_merges_nearby_steps_and_keeps_full_strength() {
        let mut f = fresh();
        f.add([0.0, 0.0, 0.0], CAM, 0.5);
        f.begin(1.0);
        // A 1 s clock jump decays only MAX_STEP_SECS.
        assert!(
            (f.footprints()[0].strength - (1.0 - MAX_STEP_SECS / RECOVERY_SECS)).abs() < 1e-5,
            "{}",
            f.footprints()[0].strength
        );
        // Within STEP_MERGE: the same footprint is moved and refreshed.
        f.add([0.1, 0.0, 0.0], CAM, 0.55);
        assert_eq!(f.len(), 1, "merged");
        let fp = f.footprints()[0];
        assert!((fp.x - 0.1).abs() < 1e-6 && fp.z == 0.0);
        assert_eq!(fp.radius, 0.55);
        assert_eq!(fp.strength, 1.0, "refresh restores full strength");
        // Outside STEP_MERGE: a new footprint.
        f.add([0.1 + STEP_MERGE + 0.05, 0.0, 0.0], CAM, 0.5);
        assert_eq!(f.len(), 2);
    }

    #[test]
    fn dt_is_clamped_and_footprints_decay_by_delta() {
        let mut f = fresh();
        f.add([0.0, 0.0, 0.0], CAM, 0.5);
        f.begin(0.5);
        assert!((f.dt() - 0.5f32.min(MAX_STEP_SECS)).abs() < 1e-6);
        let s = f.footprints()[0].strength;
        assert!((s - (1.0 - MAX_STEP_SECS / RECOVERY_SECS)).abs() < 1e-5, "strength {s}");
        // A huge jump (or a stalled frame) decays only MAX_STEP_SECS.
        f.begin(1000.0);
        let s2 = f.footprints()[0].strength;
        assert!((s - s2 - MAX_STEP_SECS / RECOVERY_SECS).abs() < 1e-5, "{s} -> {s2}");
        // Time going backwards (or non-finite) does not decay.
        f.begin(999.0);
        assert_eq!(f.footprints()[0].strength, s2);
        f.begin(f32::NAN);
        assert_eq!(f.footprints()[0].strength, s2);
        assert_eq!(f.dt(), 0.0);
    }

    #[test]
    fn faded_count_survives_refresh_eviction_selection_and_clear() {
        let mut field = fresh();
        for frame in 0..4 {
            field.begin(frame as f32 * 0.03);
            for i in 0..150 {
                let x = ((i + frame * 5) % 120) as f32 * 0.4 - 24.;
                field.add([x, 0., 0.], CAM, 0.1);
                assert_eq!(field.faded, field.footprints().iter().filter(|f| f.strength < 1.).count());
            }
        }
        field.begin(0.13);
        let mut part = fresh();
        part.select_xz(&field, [-12., -1.], [12., 1.]);
        assert!(part.faded > 0);
        assert_eq!(part.faded, part.len());
        part.clear();
        assert_eq!(part.faded, 0);
    }

    #[test]
    fn cap_evicts_the_weakest_and_ties_break_to_the_oldest() {
        let mut f = fresh();
        // 96 footprints on a 0.4 m grid (distinct, within the cull distance).
        for i in 0..MAX_FOOTPRINTS {
            let x = (i % 12) as f32 * 0.4;
            let z = (i / 12) as f32 * 0.4;
            f.add([x, 0.0, z], CAM, 0.1);
        }
        assert_eq!(f.len(), MAX_FOOTPRINTS);
        // One more with all strengths equal: the oldest (#0) is evicted.
        let old0 = f.footprints()[0];
        let old1 = f.footprints()[1];
        f.add([-5.0, 0.0, -5.0], CAM, 0.1);
        assert_eq!(f.len(), MAX_FOOTPRINTS, "capped at MAX_FOOTPRINTS");
        assert_eq!(f.footprints()[0], old1, "oldest evicted on a tie");
        assert!(f.footprints().iter().all(|p| *p != old0), "footprint 0 gone");
        assert_eq!(f.footprints()[MAX_FOOTPRINTS - 1].x, -5.0);

        // Decay once: every footprint drops to 0.96, then refresh the newest
        // one so it is the strongest; the next push evicts index 0 (the
        // oldest of the weakest) and keeps the refreshed footprint.
        let mut g = fresh();
        for i in 0..MAX_FOOTPRINTS {
            let x = (i % 12) as f32 * 0.4;
            let z = (i / 12) as f32 * 0.4;
            g.add([x, 0.0, z], CAM, 0.1);
        }
        let last = *g.footprints().last().unwrap();
        g.begin(0.5);
        g.add([last.x, 0.0, last.z], CAM, 0.1); // refresh: strength 1, index kept
        let weakest_pos = g.footprints()[0];
        let other_pos = g.footprints()[1];
        g.add([7.0, 0.0, 7.0], CAM, 0.1);
        assert_eq!(g.len(), MAX_FOOTPRINTS);
        assert!(
            g.footprints().iter().all(|p| p.x != weakest_pos.x || p.z != weakest_pos.z),
            "weakest (oldest) footprint evicted"
        );
        assert!(
            g.footprints().iter().any(|p| p.x == last.x && p.z == last.z),
            "refreshed footprint kept"
        );
        assert!(
            g.footprints().iter().any(|p| p.x == other_pos.x && p.z == other_pos.z),
            "other equal-strength footprints kept"
        );
    }

    #[test]
    fn far_from_camera_and_non_finite_inputs_are_ignored() {
        let mut f = fresh();
        f.add([100.0, 0.0, 0.0], CAM, 0.5);
        assert!(f.is_empty(), "beyond TRAMPLE_CULL_DIST");
        f.add([45.01, 0.0, 0.0], CAM, 0.5);
        assert!(f.is_empty(), "just past the cull distance");
        f.add([44.0, 0.0, 0.0], CAM, 0.5);
        assert_eq!(f.len(), 1, "inside the cull distance");
        // The cull is XZ only: height difference does not matter.
        f.add([0.0, 100.0, 0.0], [0.0, 0.0, 0.0], 0.5);
        assert_eq!(f.len(), 2);
        // Non-finite feet / camera / radius.
        let len = f.len();
        f.add([f32::NAN, 0.0, 0.0], CAM, 0.5);
        f.add([0.0, 0.0, f32::INFINITY], CAM, 0.5);
        f.add([0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0], 0.5);
        f.add([0.0, 0.0, 0.0], CAM, f32::NAN);
        f.add([0.0, 0.0, 0.0], CAM, 0.0);
        assert_eq!(f.len(), len, "invalid inputs ignored");
    }

    #[test]
    fn clear_and_empty_accessors() {
        let mut f = fresh();
        assert!(f.is_empty() && f.len() == 0);
        f.add([0.0, 0.0, 0.0], CAM, 0.5);
        assert!(!f.is_empty() && f.len() == 1);
        f.clear();
        assert!(f.is_empty());
        assert_eq!(f.bend_at([0.0, 0.0, 0.0]), [0.0, 0.0]);
    }
}
