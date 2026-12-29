//! Caching and hip↔aim blending for the aim offset.
//!
//! The offset is a pure function of the rig pose, the mount, the camera and the
//! solver parameters, so it is memoised by [`AimKey`] and recomputed only when
//! one of those changes (attach/detach, zoom stage, idle frame, FOV/aspect,
//! camera pose, blend weight). When aiming is off the caller skips the solver
//! entirely ([`AimBlend::is_active`] is `false`) — the disabled path costs a
//! single boolean test.

use crate::camera::HudCamera;
use crate::rig::AimSlot;
use crate::solver::{AimOffset, AimParams, RotationMode};

/// Smoothstep `3w² - 2w³` with `w` clamped to `[0, 1]`.
#[inline]
pub fn smoothstep(w: f32) -> f32 {
    let w = w.clamp(0.0, 1.0);
    w * w * (3.0 - 2.0 * w)
}

/// Everything a solved offset depends on. Bitwise comparison (floats compared by
/// their bit patterns), so the key is a total equivalence: identical inputs —
/// including identical non-finite patterns — always map to the same cached value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AimKey {
    /// Caller revision of the rig/bone data (pose frame, attach/detach, correction).
    pub rig_rev: u64,
    /// Caller revision of the mount/addon (attach/detach, zoom stage, profile).
    pub mount_rev: u64,
    /// Caller revision for anything else the caller knows changed.
    pub camera_rev: u64,
    /// Aim bone slot.
    pub slot: AimSlot,
    /// Rotation mode.
    pub rotation_mode: RotationMode,
    /// Camera world matrix (16 floats, bit patterns).
    camera_world: [u32; 16],
    fov_y: u32,
    aspect: u32,
    target_depth: u32,
    depth_scale: u32,
    blend: u32,
    /// Manual laser trim: `[present, offset xyz, rot xyz]` bit patterns.
    laser_trim: [u32; 7],
}

impl AimKey {
    /// Build a key from the caller revisions, the camera and the solver parameters.
    ///
    /// `rig_rev` must change whenever the rig pose, correction or bone matrices
    /// change; `mount_rev` whenever the mount/addon/bone names change;
    /// `camera_rev` is a free extra revision (the camera pose, FOV and aspect are
    /// already part of the key).
    pub fn new(
        rig_rev: u64,
        mount_rev: u64,
        camera_rev: u64,
        camera: &HudCamera,
        params: &AimParams,
    ) -> Self {
        let mut camera_world = [0u32; 16];
        for (dst, v) in camera_world
            .iter_mut()
            .zip(camera.world.to_cols_array().iter())
        {
            *dst = v.to_bits();
        }
        let mut laser_trim = [0u32; 7];
        if let Some(trim) = params.laser_trim {
            laser_trim[0] = 1;
            laser_trim[1] = trim.offset.x.to_bits();
            laser_trim[2] = trim.offset.y.to_bits();
            laser_trim[3] = trim.offset.z.to_bits();
            laser_trim[4] = trim.rot.x.to_bits();
            laser_trim[5] = trim.rot.y.to_bits();
            laser_trim[6] = trim.rot.z.to_bits();
        }
        Self {
            rig_rev,
            mount_rev,
            camera_rev,
            slot: params.slot,
            rotation_mode: params.rotation_mode,
            camera_world,
            fov_y: camera.fov_y.to_bits(),
            aspect: camera.aspect.to_bits(),
            target_depth: params.target_depth.to_bits(),
            depth_scale: params.depth_scale.to_bits(),
            blend: params.blend.to_bits(),
            laser_trim,
        }
    }
}

/// Cache counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CacheStats {
    /// Number of times the solver actually ran.
    pub solves: u64,
    /// Number of times a cached value was returned.
    pub hits: u64,
}

/// Memoised aim offset, keyed by [`AimKey`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AimCache {
    key: Option<AimKey>,
    value: AimOffset,
    stats: CacheStats,
}

impl AimCache {
    /// Empty cache (nothing solved yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop the cached value (forces the next [`AimCache::get_or_solve`] to solve).
    pub fn invalidate(&mut self) {
        self.key = None;
    }

    /// Cached value, if any.
    pub fn cached(&self) -> Option<&AimOffset> {
        self.key.as_ref().map(|_| &self.value)
    }

    /// Key of the cached value, if any.
    pub fn key(&self) -> Option<&AimKey> {
        self.key.as_ref()
    }

    /// Counters (solves vs hits).
    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    /// Return the cached offset when `key` matches, otherwise run `solve` once.
    ///
    /// The closure is not called on a cache hit, so the disabled / unchanged path
    /// costs one key comparison.
    pub fn get_or_solve(&mut self, key: AimKey, solve: impl FnOnce() -> AimOffset) -> &AimOffset {
        if self.key == Some(key) {
            self.stats.hits += 1;
            return &self.value;
        }
        self.key = Some(key);
        self.value = solve();
        self.stats.solves += 1;
        &self.value
    }

    /// Store a pre-computed offset for `key`.
    pub fn store(&mut self, key: AimKey, value: AimOffset) {
        self.key = Some(key);
        self.value = value;
    }
}

/// Linear hip↔aim blend with `smoothstep` shaping.
///
/// `update(dt, aiming)` moves the raw weight towards `1` (aiming) or `0` (hip)
/// at `aim_speed` per second and returns `smoothstep(weight)` — the value to put
/// into [`AimParams::blend`]. `is_active()` is the zero-cost gate: when it is
/// `false` the caller must not call the solver at all.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AimBlend {
    weight: f32,
    aim_speed: f32,
    aiming: bool,
}

impl AimBlend {
    /// Default weight speed, `1 / s` (≈ 125 ms hip↔aim at 60 fps).
    pub const DEFAULT_AIM_SPEED: f32 = 8.0;

    /// Blend with `aim_speed` in weight units per second (`<= 0` snaps instantly).
    pub fn new(aim_speed: f32) -> Self {
        Self {
            weight: 0.0,
            aim_speed,
            aiming: false,
        }
    }

    /// Advance the blend by `dt` seconds towards `aiming`; returns the shaped weight.
    pub fn update(&mut self, dt: f32, aiming: bool) -> f32 {
        self.aiming = aiming;
        let target = if aiming { 1.0 } else { 0.0 };
        if self.aim_speed > 0.0 && dt.is_finite() && dt > 0.0 {
            let step = self.aim_speed * dt;
            // Repeated frame steps can leave a tiny positive residue at hip
            // (e.g. 15 steps at 120 Hz), holding the ADS camera for another frame.
            if (self.weight - target).abs() <= step + 4.0 * f32::EPSILON {
                self.weight = target;
            } else if self.weight < target {
                self.weight = (self.weight + step).min(target);
            } else {
                self.weight = (self.weight - step).max(target);
            }
        } else if self.aim_speed <= 0.0 || !dt.is_finite() {
            self.weight = target;
        }
        self.weight()
    }

    /// Shaped weight (`smoothstep` of the raw weight).
    #[inline]
    pub fn weight(&self) -> f32 {
        smoothstep(self.weight)
    }

    /// Raw (unshaped) weight.
    #[inline]
    pub fn raw_weight(&self) -> f32 {
        self.weight
    }

    /// Whether the last `update` aimed.
    #[inline]
    pub fn is_aiming(&self) -> bool {
        self.aiming
    }

    /// Whether the aim offset must be evaluated at all: aiming, or still blending out.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.aiming || self.weight > 0.0
    }

    /// Snap to the hip pose.
    pub fn reset(&mut self) {
        self.weight = 0.0;
        self.aiming = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rig::ScopeMount;
    use crate::solver::{AimStatus, LaserTrim};
    use glam::{Vec2, Vec3};

    fn camera() -> HudCamera {
        HudCamera::identity(1.0, 16.0 / 9.0)
    }

    fn fake(status: AimStatus) -> AimOffset {
        AimOffset {
            offset: Vec3::new(0.1, 0.2, 0.3),
            status,
            ..AimOffset::ZERO
        }
    }

    #[test]
    fn ads_finishes_on_the_last_frame_of_each_direction() {
        for fps in [24, 48, 72, 96, 120, 144, 240] {
            let mut blend = AimBlend::new(AimBlend::DEFAULT_AIM_SPEED);
            let dt = 1.0 / fps as f32;
            for aiming in [true, false] {
                for _ in 1..fps / 8 {
                    blend.update(dt, aiming);
                    assert!(blend.raw_weight() > 0.0 && blend.raw_weight() < 1.0);
                }
                blend.update(dt, aiming);
                assert_eq!(blend.raw_weight(), if aiming { 1.0 } else { 0.0 });
                assert_eq!(blend.is_active(), aiming, "fps={fps}");
            }
        }
    }

    #[test]
    fn smoothstep_shape() {
        assert_eq!(smoothstep(-1.0), 0.0);
        assert_eq!(smoothstep(0.0), 0.0);
        assert_eq!(smoothstep(0.5), 0.5);
        assert_eq!(smoothstep(1.0), 1.0);
        assert_eq!(smoothstep(2.0), 1.0);
        // Monotonic and symmetric.
        let a = smoothstep(0.25);
        let b = smoothstep(0.75);
        assert!((a + b - 1.0).abs() < 1e-6);
        assert!(a < 0.5 && b > 0.5);
    }

    #[test]
    fn cache_hits_and_invalidation() {
        let cam = camera();
        let params = AimParams::default();
        let key = AimKey::new(1, 0, 0, &cam, &params);
        let mut cache = AimCache::new();
        assert!(cache.cached().is_none());
        assert_eq!(cache.stats(), CacheStats::default());

        let first = *cache.get_or_solve(key, || fake(AimStatus::Solved));
        assert_eq!(cache.stats().solves, 1);
        assert_eq!(cache.stats().hits, 0);
        assert_eq!(cache.cached(), Some(&first));
        assert_eq!(cache.key(), Some(&key));

        // Same key: closure must not run.
        let mut ran = false;
        let second = *cache.get_or_solve(key, || {
            ran = true;
            fake(AimStatus::MissingBone)
        });
        assert!(!ran, "closure ran on a cache hit");
        assert_eq!(second, first);
        assert_eq!(cache.stats(), CacheStats { solves: 1, hits: 1 });

        // Rig revision bump invalidates.
        let key2 = AimKey::new(2, 0, 0, &cam, &params);
        let third = *cache.get_or_solve(key2, || fake(AimStatus::MissingBone));
        assert_eq!(third.status, AimStatus::MissingBone);
        assert_eq!(cache.stats().solves, 2);

        // Any parameter change invalidates too.
        for changed in [
            AimParams { slot: AimSlot::Secondary, ..params },
            AimParams { rotation_mode: RotationMode::Off, ..params },
            AimParams { target_depth: 0.4, ..params },
            AimParams { depth_scale: 0.2, ..params },
            AimParams { blend: 0.5, ..params },
            AimParams { laser_trim: Some(LaserTrim::XRAY_DOT), ..params },
        ] {
            let k = AimKey::new(2, 0, 0, &cam, &changed);
            assert_ne!(k, key2, "parameter change did not change the key: {changed:?}");
        }
        // Mount and camera revisions are part of the key.
        assert_ne!(AimKey::new(2, 1, 0, &cam, &params), key2);
        assert_ne!(AimKey::new(2, 0, 1, &cam, &params), key2);
        // Camera pose / fov / aspect are part of the key.
        let moved = HudCamera::identity(1.0, 16.0 / 9.0);
        assert_eq!(AimKey::new(2, 0, 0, &moved, &params), key2);
        let moved = HudCamera::from_pose(Vec3::X, glam::Quat::IDENTITY, 1.0, 16.0 / 9.0);
        assert_ne!(AimKey::new(2, 0, 0, &moved, &params), key2);
        assert_ne!(AimKey::new(2, 0, 0, &HudCamera::identity(1.1, 16.0 / 9.0), &params), key2);
        assert_ne!(AimKey::new(2, 0, 0, &HudCamera::identity(1.0, 4.0 / 3.0), &params), key2);
        // Identical NaN parameters produce the same key (bitwise comparison): the
        // solver itself is deterministic for them (falls back to "keep depth").
        let nan = AimParams { target_depth: f32::NAN, ..params };
        let kn = AimKey::new(2, 0, 0, &cam, &nan);
        assert_eq!(kn, AimKey::new(2, 0, 0, &cam, &nan));
        assert_ne!(kn, key2);
        // Explicit invalidation forces a re-solve.
        cache.invalidate();
        assert!(cache.cached().is_none());
        cache.get_or_solve(key2, || fake(AimStatus::Solved));
        assert_eq!(cache.stats().solves, 3);
        // Store bypasses the closure.
        cache.store(key, fake(AimStatus::Manual));
        assert_eq!(cache.cached().unwrap().status, AimStatus::Manual);
        // Mount helper only feeds the key via `AimParams::for_mount`.
        let mount = ScopeMount::new().with_need_calc_with_rot(false);
        assert_eq!(AimParams::for_mount(&mount).rotation_mode, RotationMode::Off);
        let _ = Vec2::ZERO;
    }

    #[test]
    fn blend_ramps_up_and_down() {
        let mut blend = AimBlend::new(4.0);
        assert!(!blend.is_active());
        assert_eq!(blend.update(0.0, false), 0.0);
        assert!(!blend.is_active());
        // 0.125 s at 4/s -> raw 0.5 -> smoothstep 0.5.
        let w = blend.update(0.125, true);
        assert!((blend.raw_weight() - 0.5).abs() < 1e-5);
        assert!((w - 0.5).abs() < 1e-4, "{w}");
        assert!(blend.is_active() && blend.is_aiming());
        // Overshoot clamps at 1.
        assert_eq!(blend.update(10.0, true), 1.0);
        // Release: ramps down and stays active until it reaches 0.
        let w = blend.update(0.125, false);
        assert!((w - 0.5).abs() < 1e-4, "{w}");
        assert!(blend.is_active() && !blend.is_aiming());
        assert_eq!(blend.update(10.0, false), 0.0);
        assert!(!blend.is_active());
        // Zero speed snaps.
        let mut snap = AimBlend::new(0.0);
        assert_eq!(snap.update(0.001, true), 1.0);
        assert_eq!(snap.update(0.001, false), 0.0);
        // Reset returns to hip.
        blend.update(1.0, true);
        blend.reset();
        assert_eq!(blend.weight(), 0.0);
        assert!(!blend.is_active());
        // Non-finite dt snaps to the target instead of poisoning the weight.
        let mut bad = AimBlend::new(AimBlend::DEFAULT_AIM_SPEED);
        bad.update(f32::NAN, true);
        assert_eq!(bad.weight(), 1.0);
        assert!(bad.weight().is_finite());
    }
}
