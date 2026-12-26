//! Layered body animation (plan 57/L3): a base locomotion layer
//! (`Idle` / `Walk` / `Run` / `Crouch` / `Jump`) keeps its own phase while an
//! upper-body layer (`WalkAim` / `RunAim` / `Fire` / `Reload` / `Hit`)
//! replaces the local transforms of the upper-body bones.
//!
//! * The upper-body mask is built from the `S_SMPARAMS` partitions of the
//!   specific OMF (on the hero rig `legs` holds `bip01_spine` and `root`, the
//!   `torso` partition holds `bip01_spine1` / `bip01_spine2` and everything
//!   above); `head` adds the face bones.
//! * The upper layer replaces the local transforms of the masked bones with
//!   the transition weight of its own state machine; the base layer keeps
//!   animating underneath (a shot does not reset the leg phase).
//! * A static `esmFX` upper clip (`norm_damage_0`: constant tracks, not a
//!   damaged record) is applied as an additive correction relative to the
//!   reference (bind) pose with a decaying envelope, so the rest of the body
//!   keeps moving.
//! * `Death` (and `Jump`) are whole-body poses: the upper layer is dropped
//!   and the base machine plays the full-body clip.
//! * [`LayerProfile::LEGACY`] (the default) disables the layering and
//!   delegates to the legacy single-clip [`AnimationStateMachine`], so the
//!   previous behaviour is preserved unless the layers are switched on.

use glam::{Mat4, Quat, Vec3};

use gwe_assets_xray::skeleton::SmParams;

use crate::batch::PoseScratch;
use crate::pose::{
    apply_additive_masked, blend_masked, compute_skin_matrices, sample_clip_into, LocalPose,
    TimeWrap,
};
use crate::skeleton::Skeleton;
use crate::state::{
    AnimEvent, AnimLibrary, AnimSignals, AnimState, AnimTransition, AnimationStateMachine,
    DEFAULT_FADE_TIME, MAX_EVENTS,
};

/// Largest `dt` accepted by one layered update (same as the state machine).
const MAX_LAYER_DT: f32 = 0.25;

/// Layering configuration (plan 57/L3). [`Self::LEGACY`] is the default and
/// reproduces the single-clip behaviour; [`Self::UPPER_BODY`] switches the
/// upper-body overlay on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerProfile {
    /// `false`: the layered player delegates to the legacy single-clip state
    /// machine (only `base` is driven, no overlay).
    pub enabled: bool,
    /// Lower-case `S_SMPARAMS` partition names that form the upper-body layer.
    pub upper_parts: &'static [&'static str],
    /// Apply a static `esmFX` upper clip (like `norm_damage_0`) as an additive
    /// correction over the base pose instead of replacing masked bones.
    pub additive_static_fx: bool,
    /// Fade-in / fade-out time of the upper layer (seconds).
    pub fade_time: f32,
}

impl LayerProfile {
    /// Default profile: layering disabled, the legacy behaviour is kept.
    pub const LEGACY: Self = Self {
        enabled: false,
        upper_parts: &[],
        additive_static_fx: true,
        fade_time: DEFAULT_FADE_TIME,
    };
    /// Upper-body overlay profile for the hero/OMF partitions (`torso` and
    /// `head`; `legs` stays with the base layer).
    pub const UPPER_BODY: Self = Self {
        enabled: true,
        upper_parts: &["torso", "head"],
        additive_static_fx: true,
        fade_time: DEFAULT_FADE_TIME,
    };
}

impl Default for LayerProfile {
    fn default() -> Self {
        Self::LEGACY
    }
}

/// Per-bone upper-layer mask built from the partitions of one OMF.
///
/// `1.0` marks a bone owned by the upper layer, `0.0` a bone that keeps the
/// base layer transform.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerMask {
    weights: Vec<f32>,
    parts: Vec<String>,
}

impl LayerMask {
    /// Build the mask from `sm.parts`: every bone listed in a partition whose
    /// lower-case name is in `upper_parts` gets weight `1.0`.
    pub fn from_smparams(skeleton: &Skeleton, sm: &SmParams, upper_parts: &[&str]) -> Self {
        let mut weights = vec![0.0f32; skeleton.bone_count()];
        let mut parts = Vec::new();
        for part in &sm.parts {
            let pname = part.name.to_ascii_lowercase();
            if !upper_parts.iter().any(|u| pname.eq_ignore_ascii_case(u)) {
                continue;
            }
            parts.push(pname);
            for b in &part.bones {
                if let Some(idx) = skeleton.find_bone(&b.name) {
                    if let Some(w) = weights.get_mut(idx) {
                        *w = 1.0;
                    }
                }
            }
        }
        Self { weights, parts }
    }

    /// Upper-body mask of `sm` with the partitions of
    /// [`LayerProfile::UPPER_BODY`].
    pub fn upper_body(skeleton: &Skeleton, sm: &SmParams) -> Self {
        Self::from_smparams(skeleton, sm, LayerProfile::UPPER_BODY.upper_parts)
    }

    /// Empty mask (no bone is owned by the upper layer).
    pub fn empty(skeleton: &Skeleton) -> Self {
        Self {
            weights: vec![0.0; skeleton.bone_count()],
            parts: Vec::new(),
        }
    }

    /// Per-bone weights (`1.0` upper, `0.0` base).
    pub fn weights(&self) -> &[f32] {
        &self.weights
    }

    /// Weight of bone `bone` (`0.0` out of range).
    pub fn weight(&self, bone: usize) -> f32 {
        self.weights.get(bone).copied().unwrap_or(0.0)
    }

    /// Number of bones owned by the upper layer.
    pub fn len(&self) -> usize {
        self.weights.iter().filter(|w| **w > 0.0).count()
    }

    /// `true` when no bone is owned by the upper layer.
    pub fn is_empty(&self) -> bool {
        self.weights.iter().all(|w| *w <= 0.0)
    }

    /// Partition names the mask was built from.
    pub fn parts(&self) -> &[String] {
        &self.parts
    }
}

/// Reusable buffers of the layered player (no per-frame allocation once the
/// poses are sized).
#[derive(Debug, Clone, Default)]
pub struct LayeredScratch {
    /// Base layer cross-fade scratch.
    pub base: PoseScratch,
    /// Upper layer cross-fade scratch.
    pub upper: PoseScratch,
    /// Pose of the upper layer sample.
    pub upper_pose: LocalPose,
    /// Reference pose (bind pose of the skeleton) for additive corrections.
    pub reference: LocalPose,
    /// Final composed pose (used by [`LayeredAnimator::sample_skinning`]).
    pub pose: LocalPose,
}

impl LayeredScratch {
    /// Empty scratch; poses grow to the skeleton size on first use.
    pub fn new() -> Self {
        Self::default()
    }
}

/// Layered animation player (plan 57/L3): base locomotion layer plus an
/// upper-body overlay. See the module documentation for the rules.
#[derive(Clone, Debug)]
pub struct LayeredAnimator {
    profile: LayerProfile,
    mask: LayerMask,
    /// Legacy machine (profile disabled) or the base locomotion layer.
    base: AnimationStateMachine,
    /// Upper overlay machine while an upper action is active or fading out.
    upper: Option<AnimationStateMachine>,
    /// Upper target of the last update (`None` when no overlay is requested).
    upper_target: Option<AnimState>,
    /// Current upper layer weight `0..1`.
    upper_weight: f32,
    /// Logical state of the last update.
    state: AnimState,
    events: [AnimEvent; MAX_EVENTS],
    event_len: usize,
    transitions: u64,
}

impl LayeredAnimator {
    /// Build a layered player for `skeleton` with the partitions of `sm`.
    ///
    /// `profile.enabled == false` keeps the legacy single-clip behaviour; the
    /// mask is then unused. The skeleton must have its `S_SMPARAMS` applied
    /// for the base/upper clips to decode.
    pub fn new(
        lib: &AnimLibrary,
        skeleton: &Skeleton,
        sm: Option<&SmParams>,
        profile: LayerProfile,
    ) -> Self {
        let mask = match (profile.enabled, sm) {
            (true, Some(sm)) => LayerMask::from_smparams(skeleton, sm, profile.upper_parts),
            _ => LayerMask::empty(skeleton),
        };
        let base = AnimationStateMachine::with_state(lib, AnimState::Idle);
        Self {
            profile,
            mask,
            base,
            upper: None,
            upper_target: None,
            upper_weight: 0.0,
            state: AnimState::Idle,
            events: [AnimEvent::Footstep; MAX_EVENTS],
            event_len: 0,
            transitions: 0,
        }
    }

    /// Profile this player was built with.
    pub fn profile(&self) -> LayerProfile {
        self.profile
    }

    /// Upper-body mask (empty in legacy mode).
    pub fn mask(&self) -> &LayerMask {
        &self.mask
    }

    /// `true` when the upper-body overlay is enabled.
    pub fn is_layered(&self) -> bool {
        self.profile.enabled
    }

    /// Logical state of the last update.
    pub fn state(&self) -> AnimState {
        self.state
    }

    /// State of the base locomotion machine (`Idle`/`Walk`/`Run`/`Crouch`/
    /// `Jump`/`Death`; the logical state in legacy mode).
    pub fn base_state(&self) -> AnimState {
        self.base.state()
    }

    /// State currently targeted by the upper layer (`None` when inactive).
    pub fn upper_state(&self) -> Option<AnimState> {
        self.upper_target
    }

    /// Current upper layer weight (`0.0` = base only, `1.0` = full overlay).
    pub fn upper_weight(&self) -> f32 {
        self.upper_weight
    }

    /// Base layer machine (legacy machine when layering is disabled).
    pub fn base_machine(&self) -> &AnimationStateMachine {
        &self.base
    }

    /// Upper layer machine, while an overlay is active or fading out.
    pub fn upper_machine(&self) -> Option<&AnimationStateMachine> {
        self.upper.as_ref()
    }

    /// Events emitted by the last update (base footsteps and upper action
    /// events; upper `Footstep` duplicates are filtered out).
    pub fn events(&self) -> &[AnimEvent] {
        &self.events[..self.event_len]
    }

    /// Number of base/upper transitions seen so far.
    pub fn transitions(&self) -> u64 {
        self.transitions
    }

    /// Cross-fade duration used by both layers (seconds).
    pub fn set_fade_time(&mut self, seconds: f32) {
        let s = if seconds.is_finite() {
            seconds.clamp(0.0, 1.0)
        } else {
            0.0
        };
        self.base.set_fade_time(s);
        if let Some(u) = self.upper.as_mut() {
            u.set_fade_time(s);
        }
    }

    #[inline]
    fn push_event(&mut self, event: AnimEvent) {
        if self.event_len < MAX_EVENTS {
            self.events[self.event_len] = event;
            self.event_len += 1;
        }
    }

    /// Base-layer target state from the movement signals only (aim, fire,
    /// reload and flinch belong to the upper layer).
    fn base_target(signals: &AnimSignals) -> AnimState {
        let speed = if signals.speed.is_finite() {
            signals.speed.max(0.0)
        } else {
            0.0
        };
        if signals.dead {
            return AnimState::Death;
        }
        if !signals.grounded {
            return AnimState::Jump;
        }
        if signals.crouched {
            return AnimState::Crouch;
        }
        if speed >= signals.walk_speed {
            AnimState::Run
        } else if speed > signals.move_speed {
            AnimState::Walk
        } else {
            AnimState::Idle
        }
    }

    /// Upper-layer target state for a logical state (or `None`).
    fn upper_target_for(logical: AnimState, base: AnimState) -> Option<AnimState> {
        if matches!(base, AnimState::Death | AnimState::Jump) {
            return None;
        }
        match logical {
            AnimState::Fire => Some(AnimState::Fire),
            AnimState::Reload => Some(AnimState::Reload),
            AnimState::Hit => Some(AnimState::Hit),
            AnimState::WalkAim | AnimState::RunAim => Some(logical),
            _ => None,
        }
    }

    /// Advance both layers under `signals` by `dt` seconds. Layered mode
    /// derives the base locomotion rate from `lib.stride_rate(base, speed)`;
    /// the legacy mode delegates to [`AnimationStateMachine::update`].
    pub fn update(
        &mut self,
        lib: &AnimLibrary,
        signals: &AnimSignals,
        dt: f32,
    ) -> Option<AnimTransition> {
        if !self.profile.enabled {
            let tr = self.base.update(lib, signals, dt);
            self.state = self.base.state();
            self.copy_events(true);
            if tr.is_some() {
                self.transitions += 1;
            }
            return tr;
        }
        self.update_layered(lib, signals, dt)
    }

    /// [`Self::update`] with an explicit locomotion rate. In layered mode the
    /// base locomotion rate is derived from the base state and the achieved
    /// speed (`lib.stride_rate`), so the explicit `rate` only affects the
    /// legacy (disabled) mode.
    pub fn update_with_rate(
        &mut self,
        lib: &AnimLibrary,
        signals: &AnimSignals,
        dt: f32,
        rate: f32,
    ) -> Option<AnimTransition> {
        if !self.profile.enabled {
            let tr = self.base.update_with_rate(lib, signals, dt, rate);
            self.state = self.base.state();
            self.copy_events(true);
            if tr.is_some() {
                self.transitions += 1;
            }
            return tr;
        }
        self.update_layered(lib, signals, dt)
    }

    fn copy_events(&mut self, base_only: bool) {
        let mut tmp: [AnimEvent; MAX_EVENTS] = [AnimEvent::Footstep; MAX_EVENTS];
        let mut n = 0usize;
        for &e in self.base.events() {
            if n < MAX_EVENTS {
                tmp[n] = e;
                n += 1;
            }
        }
        if !base_only {
            if let Some(u) = self.upper.as_ref() {
                for &e in u.events() {
                    // Upper locomotion states share the Footstep timeline with
                    // the base; only action events belong to the overlay.
                    if e == AnimEvent::Footstep {
                        continue;
                    }
                    if n < MAX_EVENTS {
                        tmp[n] = e;
                        n += 1;
                    }
                }
            }
        }
        self.events = tmp;
        self.event_len = n;
    }

    fn update_layered(
        &mut self,
        lib: &AnimLibrary,
        signals: &AnimSignals,
        dt: f32,
    ) -> Option<AnimTransition> {
        let prev_logical = self.state;
        let dt = if dt.is_finite() {
            dt.clamp(0.0, MAX_LAYER_DT)
        } else {
            0.0
        };
        self.event_len = 0;
        let logical = signals.target_state();
        let base_target = Self::base_target(signals);
        let base_rate = if matches!(base_target, AnimState::Walk | AnimState::Run) {
            lib.stride_rate(base_target, signals.speed)
        } else {
            1.0
        };
        let base_tr = self.base.update_state(lib, base_target, dt, base_rate);
        let full_body = matches!(base_target, AnimState::Death | AnimState::Jump);
        let new_upper = if full_body {
            None
        } else {
            Self::upper_target_for(logical, base_target)
        };
        let mut upper_tr = None;
        let mut fresh_fire = false;
        if full_body {
            // Full-body Death/Jump pose: drop the overlay at once.
            self.upper = None;
            self.upper_target = None;
            self.upper_weight = 0.0;
        } else {
            match (new_upper, self.upper.as_mut()) {
                (Some(new), Some(m)) => {
                    if m.state() != new {
                        upper_tr = m.update_state(lib, new, dt, 1.0);
                    } else {
                        m.update_state(lib, new, dt, 1.0);
                    }
                }
                (Some(new), None) => {
                    self.upper = Some(AnimationStateMachine::with_state(lib, new));
                    if let Some(m) = self.upper.as_mut() {
                        m.update_state(lib, new, dt, 1.0);
                    }
                    if new == AnimState::Fire {
                        // Entering a one-shot Fire from no overlay emits Shot
                        // like the legacy machine does on the state entry;
                        // re-applied after the event buffers are collected.
                        fresh_fire = true;
                    }
                }
                (None, Some(m)) => {
                    // Fade the overlay out while its pose keeps running.
                    let hold = m.state();
                    m.update_state(lib, hold, dt, 1.0);
                }
                (None, None) => {}
            }
            self.upper_target = new_upper;
            let ft = self.profile.fade_time.max(0.0);
            if new_upper.is_some() {
                self.upper_weight = if ft > 0.0 {
                    (self.upper_weight + dt / ft).min(1.0)
                } else {
                    1.0
                };
            } else if self.upper_weight > 0.0 {
                self.upper_weight = if ft > 0.0 {
                    (self.upper_weight - dt / ft).max(0.0)
                } else {
                    0.0
                };
                if self.upper_weight <= 0.0 {
                    self.upper = None;
                }
            } else {
                self.upper = None;
            }
        }
        self.state = logical;
        self.copy_events(false);
        if fresh_fire {
            self.push_event(AnimEvent::Shot);
        }
        self.transitions += u64::from(base_tr.is_some()) + u64::from(upper_tr.is_some());
        // Prefer the upper (action) transition; the reported state is always
        // the logical one, and an overlay/client change reports a transition
        // even when the base clip stayed the same.
        let mut result = upper_tr.or(base_tr);
        if let Some(tr) = result.as_mut() {
            tr.from = prev_logical;
            tr.to = logical;
        } else if logical != prev_logical {
            let clip_from = self.base.clip_state();
            let clip_to = self
                .upper
                .as_ref()
                .map(|u| u.clip_state())
                .unwrap_or(clip_from);
            result = Some(AnimTransition {
                from: prev_logical,
                to: logical,
                clip_from,
                clip_to,
                fade_time: self.profile.fade_time,
            });
        }
        result
    }

    /// Samples the composed local pose into `out`, reusing `scratch` (no
    /// allocation once the poses are sized).
    pub fn sample_pose_into(
        &self,
        lib: &AnimLibrary,
        skeleton: &Skeleton,
        scratch: &mut LayeredScratch,
        out: &mut LocalPose,
    ) {
        self.base
            .sample_pose_into(lib, skeleton, &mut scratch.base, out);
        if !self.profile.enabled || self.upper_weight <= 0.0 {
            return;
        }
        if matches!(self.base.state(), AnimState::Death | AnimState::Jump) {
            return;
        }
        let Some(upper) = self.upper.as_ref() else {
            return;
        };
        let clip = lib.clip(upper.clip_state());
        let additive = self.profile.additive_static_fx && clip.is_static_pose() && clip.is_fx;
        if additive {
            // Static flinch (`norm_damage_0`): additive correction relative to
            // the reference (bind) pose with a decaying envelope; the base
            // layer keeps animating underneath.
            scratch.reference.reset_to_bind(skeleton);
            let holds = upper.state().is_oneshot() || clip.holds_last_key();
            let wrap = if holds { TimeWrap::Clamp } else { clip.wrap() };
            sample_clip_into(skeleton, clip, upper.time(), wrap, &mut scratch.upper_pose);
            let dur = clip.duration.max(0.0);
            let hold_end = (dur - 1.0 / 30.0).max(0.0);
            let env = if hold_end > 0.0 {
                (1.0 - (upper.time() / hold_end).clamp(0.0, 1.0)).max(0.0)
            } else {
                0.0
            };
            let entry = if upper.is_fading() {
                upper.fade_weight()
            } else {
                1.0
            };
            let w = self.upper_weight * entry * env;
            apply_additive_masked(
                out,
                &scratch.upper_pose,
                &scratch.reference,
                w,
                self.mask.weights(),
            );
            if upper.is_fading() {
                // The replacement clip that preceded the flinch fades out.
                let prev_clip = lib.clip(upper.prev_clip_state());
                let prev_holds = upper.prev_holds_last_key();
                let prev_wrap = if prev_holds {
                    TimeWrap::Clamp
                } else {
                    prev_clip.wrap()
                };
                sample_clip_into(
                    skeleton,
                    prev_clip,
                    upper.prev_time(),
                    prev_wrap,
                    &mut scratch.upper_pose,
                );
                let w_prev = self.upper_weight * (1.0 - upper.fade_weight());
                blend_masked(out, &scratch.upper_pose, w_prev, self.mask.weights());
            }
        } else {
            // Replacement overlay: the upper machine's cross-faded pose
            // replaces the masked local transforms by `upper_weight`.
            upper.sample_pose_into(
                lib,
                skeleton,
                &mut scratch.upper,
                &mut scratch.upper_pose,
            );
            blend_masked(out, &scratch.upper_pose, self.upper_weight, self.mask.weights());
        }
    }

    /// Samples the composed local pose into `out` (allocates the scratch; use
    /// [`Self::sample_pose_into`] in hot loops).
    pub fn sample_pose(&self, lib: &AnimLibrary, skeleton: &Skeleton, out: &mut LocalPose) {
        let mut scratch = LayeredScratch::new();
        self.sample_pose_into(lib, skeleton, &mut scratch, out);
    }

    /// Builds the skinning matrices of the composed pose into `out`, reusing
    /// `scratch`.
    pub fn sample_skinning(
        &self,
        lib: &AnimLibrary,
        skeleton: &Skeleton,
        scratch: &mut LayeredScratch,
        out: &mut Vec<Mat4>,
    ) {
        let mut pose = std::mem::take(&mut scratch.pose);
        self.sample_pose_into(lib, skeleton, scratch, &mut pose);
        scratch.pose = pose;
        if out.len() != skeleton.bone_count() {
            out.resize(skeleton.bone_count(), Mat4::IDENTITY);
        }
        compute_skin_matrices(skeleton, &scratch.pose, out);
    }
}

/// Rotation difference of two local transforms in radians.
pub fn transform_rotation_delta(a: &crate::pose::Transform, b: &crate::pose::Transform) -> f32 {
    quat_angle(a.rotation, b.rotation)
}

/// Translation difference of two local transforms in model units.
pub fn transform_translation_delta(
    a: &crate::pose::Transform,
    b: &crate::pose::Transform,
) -> f32 {
    (a.translation - b.translation).length()
}

/// Angle between two rotations in radians (safe for rounding-level dot
/// products above 1).
pub fn quat_angle(a: Quat, b: Quat) -> f32 {
    let v = (a * b.conjugate()).xyz().length().min(1.0);
    2.0 * v.asin()
}

/// Distance between two points in model units.
pub fn point_distance(a: Vec3, b: Vec3) -> f32 {
    (a - b).length()
}
