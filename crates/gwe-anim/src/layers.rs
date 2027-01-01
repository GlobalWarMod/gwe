//! Layered body animation (plan 57/L3): a base locomotion layer
//! (`Idle` / `Walk` / `Run` / `Crouch` / `Jump` / `Fall`) keeps its own phase while an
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
//! * `Death`, `Jump` and `Fall` are whole-body poses: the upper layer is dropped
//!   and the base machine plays the full-body clip.
//! * [`LayerProfile::LEGACY`] (the default) disables the layering and
//!   delegates to the legacy single-clip [`AnimationStateMachine`], so the
//!   previous behaviour is preserved unless the layers are switched on.

use std::cell::RefCell;
use std::sync::Arc;

use glam::{Mat4, Quat, Vec3};
use rayon::prelude::*;

use gwe_assets_xray::skeleton::SmParams;

use crate::batch::{PoseScratch, PARALLEL_THRESHOLD};
use crate::direction::{LocomotionDirection, LocomotionGait};
use crate::pose::{
    apply_additive_masked, blend, blend_masked, compute_skin_matrices, sample_clip_into, LocalPose,
    TimeWrap,
};
use crate::skeleton::Skeleton;
use crate::state::{
    AnimEvent, AnimLibrary, AnimSignals, AnimState, AnimTransition, AnimationStateMachine,
    DEFAULT_FADE_TIME, MAX_EVENTS,
};
use crate::SAMPLE_FPS;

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
        Self::from_smparams_counted(skeleton, sm, upper_parts).0
    }

    /// [`Self::from_smparams`] plus the number of skeleton name lookups it
    /// performed (test/diagnostic counter of plan 63/W8).
    pub fn from_smparams_counted(
        skeleton: &Skeleton,
        sm: &SmParams,
        upper_parts: &[&str],
    ) -> (Self, u64) {
        let mut weights = vec![0.0f32; skeleton.bone_count()];
        let mut parts = Vec::new();
        let mut lookups = 0u64;
        for part in &sm.parts {
            if !upper_parts
                .iter()
                .any(|u| part.name.eq_ignore_ascii_case(u))
            {
                continue;
            }
            parts.push(part.name.to_ascii_lowercase());
            for b in &part.bones {
                lookups += 1;
                if let Some(idx) = skeleton.find_bone(&b.name) {
                    if let Some(w) = weights.get_mut(idx) {
                        *w = 1.0;
                    }
                }
            }
        }
        (Self { weights, parts }, lookups)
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

/// Key of one immutable upper-body mask: the skeleton identity, the OMF
/// (`S_SMPARAMS`) identity and the profile's upper partitions (plan 63/W8).
#[derive(Clone, Debug, PartialEq, Eq)]
struct LayerMaskKey {
    skeleton: u64,
    omf_version: u16,
    sm_fingerprint: u64,
    enabled: bool,
    upper_parts: &'static [&'static str],
}

impl LayerMaskKey {
    fn new(skeleton: &Skeleton, sm: Option<&SmParams>, profile: LayerProfile) -> Self {
        Self {
            skeleton: skeleton.fingerprint(),
            omf_version: sm.map_or(0, |s| s.version),
            sm_fingerprint: sm.map_or(0, sm_fingerprint),
            enabled: profile.enabled,
            upper_parts: profile.upper_parts,
        }
    }
}

/// FNV-1a hash of the partitions of an OMF (`S_SMPARAMS`): version, partition
/// names and their bone names in order. Only the mask inputs are hashed.
fn sm_fingerprint(sm: &SmParams) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(FNV_PRIME);
        }
    };
    mix(&sm.version.to_le_bytes());
    mix(&(sm.parts.len() as u64).to_le_bytes());
    for part in &sm.parts {
        mix(part.name.as_bytes());
        mix(&[0]);
        mix(&(part.bones.len() as u64).to_le_bytes());
        for b in &part.bones {
            mix(b.name.as_bytes());
            mix(&[0]);
        }
    }
    h
}

/// Cache of immutable upper-body masks shared by every actor of one model
/// (plan 63/W8).
///
/// A mask depends only on the skeleton bone names, the OMF `S_SMPARAMS` and
/// the profile's upper partitions. Building it once per unique combination and
/// handing out `Arc<LayerMask>` removes the per-actor mask construction and the
/// per-bone name lookups (previously `O(actors × parts × bones × skeleton)`
/// lower-case string comparisons). Entries keep the model refreshable: a
/// profile switch builds the new mask and [`Self::retain_profile`] drops the
/// superseded versions.
#[derive(Debug, Default)]
pub struct LayerMaskCache {
    entries: Vec<(LayerMaskKey, Arc<LayerMask>)>,
    builds: u64,
    hits: u64,
    name_lookups: u64,
}

impl LayerMaskCache {
    /// Empty cache (no mask built yet).
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the shared mask for `(skeleton, sm, profile)`, building it once
    /// on the first request of that combination.
    pub fn get_or_build(
        &mut self,
        skeleton: &Skeleton,
        sm: Option<&SmParams>,
        profile: LayerProfile,
    ) -> Arc<LayerMask> {
        let key = LayerMaskKey::new(skeleton, sm, profile);
        if let Some((_, mask)) = self.entries.iter().find(|(k, _)| *k == key) {
            self.hits += 1;
            return Arc::clone(mask);
        }
        let (mask, lookups) = match (profile.enabled, sm) {
            (true, Some(sm)) => {
                LayerMask::from_smparams_counted(skeleton, sm, profile.upper_parts)
            }
            _ => (LayerMask::empty(skeleton), 0),
        };
        self.builds += 1;
        self.name_lookups += lookups;
        let mask = Arc::new(mask);
        self.entries.push((key, Arc::clone(&mask)));
        mask
    }

    /// Number of masks actually built (cache misses).
    pub fn builds(&self) -> u64 {
        self.builds
    }

    /// Number of cache hits (shared masks handed out).
    pub fn hits(&self) -> u64 {
        self.hits
    }

    /// Number of skeleton name lookups performed while building masks.
    pub fn name_lookups(&self) -> u64 {
        self.name_lookups
    }

    /// Number of masks currently held.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// `true` when no mask is held.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drops the cached masks of every profile except `profile`, releasing the
    /// superseded versions once no actor shares them.
    pub fn retain_profile(&mut self, profile: LayerProfile) {
        self.entries.retain(|(k, _)| {
            k.enabled == profile.enabled && k.upper_parts == profile.upper_parts
        });
    }

    /// Drops every cached mask.
    pub fn clear(&mut self) {
        self.entries.clear();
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
    /// Immutable upper-body mask; shared through [`LayerMaskCache`] by every
    /// actor of the same model/profile combination (plan 63/W8).
    mask: Arc<LayerMask>,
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
        Self::with_mask(lib, profile, Arc::new(mask))
    }

    /// Build a layered player around an already built shared mask (plan
    /// 63/W8): the ordinary path used by the presentation so that one mask is
    /// built per unique `(skeleton, OMF, profile)` combination instead of per
    /// actor. Use [`LayerMaskCache::get_or_build`] to obtain `mask`.
    pub fn with_mask(
        lib: &AnimLibrary,
        profile: LayerProfile,
        mask: Arc<LayerMask>,
    ) -> Self {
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

    /// Shared handle of the upper-body mask (same allocation for every actor
    /// built from the same cache entry).
    pub fn mask_shared(&self) -> &Arc<LayerMask> {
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
    /// `Jump`/`Fall`/`Death`; the logical state in legacy mode).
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
            return signals.airborne_state();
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
        if matches!(base, AnimState::Death | AnimState::Jump | AnimState::Fall) {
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
        self.update_layered(lib, signals, dt, None)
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
        self.update_layered(lib, signals, dt, None)
    }

    /// [`Self::update`] driven by the achieved horizontal path of one step
    /// (plan 57 L2/T1: `delta_path` metres travelled since the previous
    /// call). Locomotion clip time advances by exactly `delta_path / v_ref`
    /// on both layers, one-shot actions, idle and the cross-fades advance in
    /// real `dt`; `dt` is never scaled. The legacy (disabled) mode delegates
    /// to [`AnimationStateMachine::update_with_step`].
    pub fn update_with_step(
        &mut self,
        lib: &AnimLibrary,
        signals: &AnimSignals,
        dt: f32,
        delta_path: f32,
    ) -> Option<AnimTransition> {
        if !self.profile.enabled {
            let tr = self.base.update_with_step(lib, signals, dt, delta_path);
            self.state = self.base.state();
            self.copy_events(true);
            if tr.is_some() {
                self.transitions += 1;
            }
            return tr;
        }
        self.update_layered(lib, signals, dt, Some(delta_path))
    }

    /// Teleport / respawn / load reset (plan 57 L2/T1): the base machine
    /// restarts at `state` (clip time `0`, no fade) and the upper overlay is
    /// dropped, so no stale phase or overlay survives the discontinuity.
    pub fn reset(&mut self, lib: &AnimLibrary, state: AnimState) {
        self.base.reset(lib, state);
        self.upper = None;
        self.upper_target = None;
        self.upper_weight = 0.0;
        self.state = state;
        self.event_len = 0;
    }

    /// Places the base layer clip at `time` seconds (decorrelation of actors
    /// on the same clip; no effect on the overlay).
    pub fn seek(&mut self, lib: &AnimLibrary, time: f32) {
        self.base.seek(lib, time);
    }

    /// Synchronizes the base gait to a normalized external cycle without restarting its fade.
    pub fn sync_gait_phase(&mut self, lib: &AnimLibrary, phase: f32) {
        self.base.sync_gait_phase(lib, phase);
    }

    /// Synchronizes the active reload without changing the layered gait.
    pub fn sync_reload_phase(&mut self, lib: &AnimLibrary, phase: f32) {
        if self.state == AnimState::Reload {
            if self.profile.enabled {
                if let Some(upper) = &mut self.upper {
                    upper.sync_reload_phase(lib, phase);
                }
            } else {
                self.base.sync_reload_phase(lib, phase);
            }
        }
    }

    /// Align the current airborne clip to the authoritative time off the ground.
    pub fn sync_air_age(&mut self, lib: &AnimLibrary, age: f32) {
        self.base.sync_air_age(lib, age.max(0.));
    }

    /// Align the current shot without restarting the locomotion layer or its fades.
    pub fn sync_fire_age(&mut self, lib: &AnimLibrary, seconds: f32) {
        if self.state == AnimState::Fire {
            if self.profile.enabled {
                if let Some(upper) = &mut self.upper {
                    upper.sync_fire_age(lib, seconds);
                }
            } else {
                self.base.sync_fire_age(lib, seconds);
            }
        }
    }

    /// Selects the directional locomotion cycle of the base layer (plan
    /// 57/L5); the upper layer keeps its aim/action clips.
    pub fn set_direction(&mut self, lib: &AnimLibrary, direction: Option<LocomotionDirection>) {
        self.base.set_direction(lib, direction);
    }

    /// Directional locomotion cycle selected for the base layer.
    pub fn direction(&self) -> Option<LocomotionDirection> {
        self.base.direction()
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
        path: Option<f32>,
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
        let base_tr = match path {
            Some(p) => self
                .base
                .update_state_step(lib, base_target, dt, base_rate, p),
            None => self.base.update_state(lib, base_target, dt, base_rate),
        };
        let full_body = matches!(base_target, AnimState::Death | AnimState::Jump | AnimState::Fall);
        let new_upper = if full_body {
            None
        } else {
            Self::upper_target_for(logical, base_target)
        };
        let mut upper_tr = None;
        let mut fresh_fire = false;
        // The upper aim cycles follow the stride only while the base layer is
        // walking or running; standing aim plays them in real time (plan 57
        // L3: aiming must not freeze the overlay either).
        let upper_path = if matches!(base_target, AnimState::Walk | AnimState::Run) {
            path
        } else {
            None
        };
        if full_body {
            // Full-body airborne or death pose: drop the overlay at once.
            self.upper = None;
            self.upper_target = None;
            self.upper_weight = 0.0;
        } else {
            match (new_upper, self.upper.as_mut()) {
                (Some(new), Some(m)) => {
                    if m.state() != new {
                        upper_tr = step_machine(m, lib, new, dt, upper_path);
                    } else {
                        step_machine(m, lib, new, dt, upper_path);
                    }
                }
                (Some(new), None) => {
                    self.upper = Some(AnimationStateMachine::with_state(lib, new));
                    if let Some(m) = self.upper.as_mut() {
                        step_machine(m, lib, new, dt, upper_path);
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
                    step_machine(m, lib, hold, dt, upper_path);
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
        if matches!(self.base.state(), AnimState::Death | AnimState::Jump | AnimState::Fall) {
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

// ---------------------------------------------------------------------------
// Deferred layered pose views (plan 57 L3/T1)
// ---------------------------------------------------------------------------

/// Deferred-sample view of one layer: the clip playback state of the base or
/// the upper layer at one completed simulation tick (plan 57 T1).
///
/// `clip` is the primary clip sampled at `time`; while a cross-fade is in
/// progress `fade_clip` is the target clip sampled at `fade_time` and blended
/// in by `fade` (`0` = primary only, `1` = target only).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerPoseView {
    /// Primary clip (resolved clip state, `lib.clip(clip)`; with
    /// [`Self::direction`] the directional cycle of `Walk`/`Run`).
    pub clip: AnimState,
    /// Time inside `clip` (seconds).
    pub time: f32,
    /// `true` when `clip` holds its last key instead of wrapping.
    pub holds: bool,
    /// Cross-fade target clip (`None` when not fading).
    pub fade_clip: Option<AnimState>,
    /// Time inside `fade_clip` (seconds).
    pub fade_time: f32,
    /// `true` when `fade_clip` holds its last key.
    pub fade_holds: bool,
    /// Cross-fade weight toward `fade_clip` (`0..=1`).
    pub fade: f32,
    /// Directional locomotion cycle of `Walk`/`Run` (plan 57 L5): `None`
    /// plays the state's own forward cycle.
    pub direction: Option<LocomotionDirection>,
}

impl Default for LayerPoseView {
    fn default() -> Self {
        Self {
            clip: AnimState::Idle,
            time: 0.0,
            holds: false,
            fade_clip: None,
            fade_time: 0.0,
            fade_holds: false,
            fade: 0.0,
            direction: None,
        }
    }
}

/// Deferred-sample view of a composed layered pose (plan 57 L3/T1): the base
/// locomotion layer plus the upper-body overlay (replacement clip over the
/// mask and/or additive static flinch correction).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayeredPoseView {
    /// Base locomotion layer.
    pub base: LayerPoseView,
    /// Replacement overlay playback blended over the mask by
    /// [`Self::replace_weight`]; also the outgoing replacement clip while a
    /// static additive flinch fades in.
    pub upper: LayerPoseView,
    /// Weight `0..=1` of the replacement overlay over the mask.
    pub replace_weight: f32,
    /// Weight `0..=1` of the additive correction (static `esmFX` clip
    /// relative to the bind pose).
    pub additive: f32,
    /// Clip sampled for the additive correction.
    pub additive_clip: AnimState,
    /// Time inside `additive_clip` (seconds).
    pub additive_time: f32,
    /// `true` when `additive_clip` holds its last key.
    pub additive_holds: bool,
}

impl Default for LayeredPoseView {
    fn default() -> Self {
        Self {
            base: LayerPoseView::default(),
            upper: LayerPoseView::default(),
            replace_weight: 0.0,
            additive: 0.0,
            additive_clip: AnimState::Idle,
            additive_time: 0.0,
            additive_holds: false,
        }
    }
}

impl LayeredAnimator {
    /// Teleport / respawn / load reset straight to the state `signals`
    /// selects (plan 57 L2/T1), without a cross-fade from the dropped
    /// history: the base layer restarts at its base target state with phase
    /// `0`, the overlay starts at its upper target with full weight (no
    /// fade-in) and the logical state is the one of `signals`.
    pub fn reset_signals(&mut self, lib: &AnimLibrary, signals: &AnimSignals) {
        let logical = signals.target_state();
        if !self.profile.enabled {
            self.base.reset(lib, logical);
            self.upper = None;
            self.upper_target = None;
            self.upper_weight = 0.0;
            self.state = logical;
            self.event_len = 0;
            return;
        }
        let base_target = Self::base_target(signals);
        self.base.reset(lib, base_target);
        let full_body = matches!(base_target, AnimState::Death | AnimState::Jump | AnimState::Fall);
        let upper_target = if full_body {
            None
        } else {
            Self::upper_target_for(logical, base_target)
        };
        self.upper = upper_target.map(|s| AnimationStateMachine::with_state(lib, s));
        self.upper_target = upper_target;
        self.upper_weight = if upper_target.is_some() { 1.0 } else { 0.0 };
        self.state = logical;
        self.event_len = 0;
    }
    /// Snapshot of the current layered pose for deferred sampling
    /// ([`sample_view_pose_into`], [`LayeredScratch::sample_view_skinning`]).
    /// Mirrors [`Self::sample_pose_into`] state for state; allocation-free.
    pub fn capture_view(&self, lib: &AnimLibrary) -> LayeredPoseView {
        let mut view = LayeredPoseView {
            base: layer_view(lib, &self.base),
            ..LayeredPoseView::default()
        };
        if !self.profile.enabled || self.upper_weight <= 0.0 {
            return view;
        }
        if matches!(self.base.state(), AnimState::Death | AnimState::Jump | AnimState::Fall) {
            return view;
        }
        let Some(upper) = self.upper.as_ref() else {
            return view;
        };
        let clip = upper.current_clip(lib);
        let additive = self.profile.additive_static_fx && clip.is_static_pose() && clip.is_fx;
        if additive {
            let holds = upper.state().is_oneshot() || clip.holds_last_key();
            let dur = clip.duration.max(0.0);
            let hold_end = (dur - 1.0 / SAMPLE_FPS).max(0.0);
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
            view.additive = self.upper_weight * entry * env;
            view.additive_clip = upper.clip_state();
            view.additive_time = upper.time();
            view.additive_holds = holds;
            if upper.is_fading() {
                view.replace_weight = self.upper_weight * (1.0 - upper.fade_weight());
                view.upper = LayerPoseView {
                    clip: upper.prev_clip_state(),
                    time: upper.prev_time(),
                    holds: upper.prev_holds_last_key(),
                    ..LayerPoseView::default()
                };
            }
        } else {
            view.upper = layer_view(lib, upper);
            view.replace_weight = self.upper_weight;
        }
        view
    }
}

/// Clip playback state of one state machine as a [`LayerPoseView`].
fn layer_view(lib: &AnimLibrary, m: &AnimationStateMachine) -> LayerPoseView {
    let clip = m.current_clip(lib);
    let holds = m.state().is_oneshot() || clip.holds_last_key();
    let direction = m.direction();
    if m.is_fading() && m.fade_time() > 0.0 && m.prev_clip_state() != m.clip_state() {
        return LayerPoseView {
            clip: m.prev_clip_state(),
            time: m.prev_time(),
            holds: m.prev_holds_last_key(),
            fade_clip: Some(m.clip_state()),
            fade_time: m.time(),
            fade_holds: holds,
            fade: m.fade_weight(),
            direction,
        };
    }
    LayerPoseView {
        clip: m.clip_state(),
        time: m.time(),
        holds,
        fade_clip: None,
        fade_time: 0.0,
        fade_holds: false,
        fade: 0.0,
        direction,
    }
}

/// Clip a layer view plays: the directional locomotion cycle of `Walk`/`Run`
/// when the view carries a direction and the library decoded that cycle, else
/// the state's own clip.
pub fn layer_clip<'a>(lib: &'a AnimLibrary, layer: &LayerPoseView) -> &'a crate::clip::AnimationClip {
    clip_for(lib, layer.clip, layer.direction)
}

/// Clip of a resolved state under a directional override (plan 57 L5).
fn clip_for<'a>(
    lib: &'a AnimLibrary,
    clip_state: AnimState,
    direction: Option<LocomotionDirection>,
) -> &'a crate::clip::AnimationClip {
    if let (Some(dir), Some(gait)) = (direction, clip_gait(clip_state)) {
        if let Some(clip) = lib.directional_clip(gait, dir) {
            return clip;
        }
    }
    lib.clip(clip_state)
}

/// Locomotion gait of a resolved clip state whose directional cycles exist
/// (`Walk` / `Run` only; the aiming states keep their torso clips).
fn clip_gait(clip_state: AnimState) -> Option<LocomotionGait> {
    match clip_state {
        AnimState::Walk => Some(LocomotionGait::Walk),
        AnimState::Run => Some(LocomotionGait::Run),
        _ => None,
    }
}

/// One upper-layer machine step along the achieved path (or plain `dt`).
fn step_machine(
    m: &mut AnimationStateMachine,
    lib: &AnimLibrary,
    target: AnimState,
    dt: f32,
    path: Option<f32>,
) -> Option<AnimTransition> {
    match path {
        Some(p) => m.update_state_step(lib, target, dt, 1.0, p),
        None => m.update_state(lib, target, dt, 1.0),
    }
}

/// Clamp-or-wrap rule of one clip playback view.
#[inline]
fn view_wrap(clip: &crate::clip::AnimationClip, holds: bool) -> TimeWrap {
    if holds {
        TimeWrap::Clamp
    } else {
        clip.wrap()
    }
}

/// Samples `layer` (primary clip plus the optional cross-fade target) into
/// `out`, reusing `scratch`.
pub fn sample_layer_pose_into(
    lib: &AnimLibrary,
    skeleton: &Skeleton,
    layer: &LayerPoseView,
    scratch: &mut PoseScratch,
    out: &mut LocalPose,
) {
    let clip = layer_clip(lib, layer);
    sample_clip_into(skeleton, clip, layer.time, view_wrap(clip, layer.holds), out);
    if let Some(fc) = layer.fade_clip {
        if layer.fade > 0.0 {
            let fclip = clip_for(lib, fc, layer.direction);
            sample_clip_into(
                skeleton,
                fclip,
                layer.fade_time,
                view_wrap(fclip, layer.fade_holds),
                &mut scratch.pose,
            );
            blend(out, &scratch.pose, layer.fade);
        }
    }
}

/// Samples a captured layered pose view into `out` (plan 57 L3/T1), reusing
/// `scratch`: base layer, then the additive correction (relative to the bind
/// pose) and the replacement overlay over the mask `mask`.
pub fn sample_view_pose_into(
    lib: &AnimLibrary,
    skeleton: &Skeleton,
    view: &LayeredPoseView,
    mask: &[f32],
    scratch: &mut LayeredScratch,
    out: &mut LocalPose,
) {
    sample_layer_pose_into(lib, skeleton, &view.base, &mut scratch.base, out);
    if view.additive > 0.0 {
        scratch.reference.reset_to_bind(skeleton);
        let clip = lib.clip(view.additive_clip);
        sample_clip_into(
            skeleton,
            clip,
            view.additive_time,
            view_wrap(clip, view.additive_holds),
            &mut scratch.upper_pose,
        );
        apply_additive_masked(
            out,
            &scratch.upper_pose,
            &scratch.reference,
            view.additive.clamp(0.0, 1.0),
            mask,
        );
    }
    if view.replace_weight > 0.0 {
        sample_layer_pose_into(
            lib,
            skeleton,
            &view.upper,
            &mut scratch.upper,
            &mut scratch.upper_pose,
        );
        blend_masked(
            out,
            &scratch.upper_pose,
            view.replace_weight.clamp(0.0, 1.0),
            mask,
        );
    }
}

impl LayeredScratch {
    /// Samples `view` into the composed local pose and builds its skinning
    /// matrices into `out` (`mask` is the upper-body weight per bone, see
    /// [`LayerMask::weights`]); reuses `self`, no allocation once warm.
    pub fn sample_view_skinning(
        &mut self,
        lib: &AnimLibrary,
        skeleton: &Skeleton,
        view: &LayeredPoseView,
        mask: &[f32],
        out: &mut Vec<Mat4>,
    ) {
        let mut pose = std::mem::take(&mut self.pose);
        sample_view_pose_into(lib, skeleton, view, mask, self, &mut pose);
        self.pose = pose;
        if out.len() != skeleton.bone_count() {
            out.resize(skeleton.bone_count(), Mat4::IDENTITY);
        }
        compute_skin_matrices(skeleton, &self.pose, out);
    }
}

/// Interpolates one clip time between two completed ticks (plan 57 T1):
/// looping clips advance forward across the cycle boundary, clamped one-shot
/// clips interpolate inside `0..=duration`. `alpha = 0` returns `prev`,
/// `alpha = 1` returns `curr` (no per-frame phase accumulation).
pub fn lerp_clip_time(prev: f32, curr: f32, alpha: f32, duration: f32, wrap: TimeWrap) -> f32 {
    let a = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let prev = if prev.is_finite() { prev } else { 0.0 };
    let curr = if curr.is_finite() { curr } else { 0.0 };
    if a <= 0.0 {
        return prev;
    }
    if a >= 1.0 {
        return curr;
    }
    if !(duration.is_finite() && duration > 0.0) {
        return prev + (curr - prev) * a;
    }
    match wrap {
        TimeWrap::Loop => {
            let p = prev.rem_euclid(duration);
            let c = curr.rem_euclid(duration);
            let mut delta = c - p;
            if delta < 0.0 {
                delta += duration;
            }
            // A reset of the same clip (time jumping backwards by more than
            // half a cycle) is not a forward phase step: snap to `curr`.
            if delta > 0.5 * duration {
                return c;
            }
            (p + delta * a).rem_euclid(duration)
        }
        TimeWrap::Clamp => {
            let p = prev.clamp(0.0, duration);
            let c = curr.clamp(0.0, duration);
            p + (c - p) * a
        }
    }
}

/// Interpolates one layer view between two completed ticks (plan 57 T1):
/// clip time across the cycle boundary, cross-fade weight/time linearly; a
/// clip change snaps to `curr` (no cross-clip phase interpolation).
pub fn interpolate_layer_view(
    lib: &AnimLibrary,
    prev: &LayerPoseView,
    curr: &LayerPoseView,
    alpha: f32,
) -> LayerPoseView {
    let a = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    if prev.clip != curr.clip {
        // The cross-fade finished in this tick: the previous pose still has
        // the outgoing clip as primary with the new clip as fade target.
        // Complete the fade toward the current pose instead of snapping one
        // tick early.
        if curr.fade_clip.is_none() && prev.fade_clip == Some(curr.clip) {
            let fclip = clip_for(lib, curr.clip, curr.direction);
            return LayerPoseView {
                clip: prev.clip,
                time: prev.time,
                holds: prev.holds,
                fade_clip: Some(curr.clip),
                fade_time: lerp_clip_time(
                    prev.fade_time,
                    curr.time,
                    a,
                    fclip.duration,
                    view_wrap(fclip, curr.holds),
                ),
                fade_holds: curr.holds,
                fade: prev.fade + (1.0 - prev.fade) * a,
                direction: prev.direction.or(curr.direction),
            };
        }
        return *curr;
    }
    let clip = layer_clip(lib, curr);
    let mut out = LayerPoseView {
        clip: curr.clip,
        time: lerp_clip_time(
            prev.time,
            curr.time,
            a,
            clip.duration,
            view_wrap(clip, curr.holds),
        ),
        holds: curr.holds,
        fade_clip: None,
        fade_time: 0.0,
        fade_holds: false,
        fade: 0.0,
        direction: curr.direction,
    };
    match (prev.fade_clip, curr.fade_clip) {
        (Some(pf), Some(cf)) if pf == cf => {
            let fclip = clip_for(lib, cf, curr.direction);
            out.fade_clip = Some(cf);
            out.fade_holds = curr.fade_holds;
            out.fade_time = lerp_clip_time(
                prev.fade_time,
                curr.fade_time,
                a,
                fclip.duration,
                view_wrap(fclip, curr.fade_holds),
            );
            out.fade = prev.fade + (curr.fade - prev.fade) * a;
        }
        (_, Some(cf)) => {
            // Fade started in this tick: weight and target time ramp from 0.
            out.fade_clip = Some(cf);
            out.fade_holds = curr.fade_holds;
            out.fade_time = curr.fade_time * a;
            out.fade = curr.fade * a;
        }
        (Some(pf), None) => {
            // Fade cancelled/ended on the same primary clip: fade out.
            out.fade_clip = Some(pf);
            out.fade_holds = prev.fade_holds;
            out.fade_time = prev.fade_time;
            out.fade = prev.fade * (1.0 - a);
        }
        (None, None) => {}
    }
    out
}

/// Interpolates two completed-tick layered poses at `alpha` (plan 57 T1):
/// both layers via [`interpolate_layer_view`], the overlay weights linearly.
pub fn interpolate_layered_view(
    lib: &AnimLibrary,
    prev: &LayeredPoseView,
    curr: &LayeredPoseView,
    alpha: f32,
) -> LayeredPoseView {
    let a = if alpha.is_finite() {
        alpha.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let base = interpolate_layer_view(lib, &prev.base, &curr.base, a);
    let replace_weight = prev.replace_weight + (curr.replace_weight - prev.replace_weight) * a;
    let additive = prev.additive + (curr.additive - prev.additive) * a;
    let upper = if prev.replace_weight > 0.0 && curr.replace_weight > 0.0 {
        interpolate_layer_view(lib, &prev.upper, &curr.upper, a)
    } else if curr.replace_weight >= prev.replace_weight {
        curr.upper
    } else {
        prev.upper
    };
    let (additive_clip, additive_time, additive_holds) = if additive <= 0.0 {
        (curr.additive_clip, curr.additive_time, curr.additive_holds)
    } else if prev.additive > 0.0
        && curr.additive > 0.0
        && prev.additive_clip == curr.additive_clip
    {
        let clip = lib.clip(curr.additive_clip);
        (
            curr.additive_clip,
            lerp_clip_time(
                prev.additive_time,
                curr.additive_time,
                a,
                clip.duration,
                view_wrap(clip, curr.additive_holds),
            ),
            curr.additive_holds,
        )
    } else if curr.additive >= prev.additive {
        (curr.additive_clip, curr.additive_time, curr.additive_holds)
    } else {
        (prev.additive_clip, prev.additive_time, prev.additive_holds)
    };
    LayeredPoseView {
        base,
        upper,
        replace_weight,
        additive,
        additive_clip,
        additive_time,
        additive_holds,
    }
}

thread_local! {
    static TL_LAYERED_SCRATCH: RefCell<LayeredScratch> = RefCell::new(LayeredScratch::default());
}

/// Samples and skins `views` sharing one skeleton, library and mask
/// (plan 57 L3/T1): `out[i]` receives the skinning matrices of `views[i]`.
/// Batches larger than [`PARALLEL_THRESHOLD`] run on `rayon`; the result is
/// identical for any thread count and allocates nothing once the per-thread
/// scratch is warm.
///
/// # Panics
/// Panics when `out.len() < views.len()`.
pub fn sample_layered_skinning_batch(
    lib: &AnimLibrary,
    skeleton: &Skeleton,
    mask: &[f32],
    views: &[LayeredPoseView],
    out: &mut [Vec<Mat4>],
) {
    sample_layered_skinning_batch_with_threshold(lib, skeleton, mask, views, out, PARALLEL_THRESHOLD);
}

/// [`sample_layered_skinning_batch`] with an explicit sequential threshold
/// (`views.len() <= threshold` runs on the calling thread).
pub fn sample_layered_skinning_batch_with_threshold(
    lib: &AnimLibrary,
    skeleton: &Skeleton,
    mask: &[f32],
    views: &[LayeredPoseView],
    out: &mut [Vec<Mat4>],
    threshold: usize,
) {
    assert!(
        out.len() >= views.len(),
        "output holds {} entries, the batch has {} actors",
        out.len(),
        views.len()
    );
    if views.is_empty() {
        return;
    }
    if !crate::batch::uses_parallel_path(views.len(), threshold) {
        let _z = gwe_profiler::tracy_zone!("anim/layers_serial");
        TL_LAYERED_SCRATCH.with(|cell| {
            let mut scratch = cell.borrow_mut();
            for (view, dest) in views.iter().zip(out.iter_mut()) {
                scratch.sample_view_skinning(lib, skeleton, view, mask, dest);
            }
        });
        return;
    }
    let _z = gwe_profiler::tracy_zone!("anim/layers_parallel");
    views
        .par_iter()
        .zip(out[..views.len()].par_iter_mut())
        .for_each_init(
            || gwe_profiler::tracy_zone!(rayon, "worker/anim/layers"),
            |_, (view, dest)| {
                TL_LAYERED_SCRATCH.with(|cell| {
                    let mut scratch = cell.borrow_mut();
                    scratch.sample_view_skinning(lib, skeleton, view, mask, dest);
                });
            },
        );
}
