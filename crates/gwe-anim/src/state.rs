//! Animation state machine for NPC actors: state selection from movement and
//! combat signals, a per-state clip library decoded from a motion file
//! (only the clips the states need are decoded), cross-faded transitions and
//! clip-timeline events.
//!
//! ```text
//! AnimSignals -> target_state() -> AnimState
//!   priority: Death > !grounded (Jump / Fall) > Hit > Fire > Reload > Crouch
//!             > RunAim / WalkAim / Run / Walk / Idle
//! ```
//!
//! [`AnimLibrary`] resolves one [`AnimationClip`] per [`AnimState`]: the first
//! candidate motion of [`AnimClipSet`] that decodes for the skeleton wins,
//! otherwise the state falls back to the library entry of its fallback state
//! (recorded in [`AnimLibrary::fallback_states`] and in
//! [`AnimLibrary::summary_line`]). In `stalker_animation.omf` there is no crouch
//! motion at all, so `Crouch` falls back to `Idle`.
//!
//! [`AnimationStateMachine`] holds the current state, the clip time and the
//! cross-fade to the previous clip (default [`DEFAULT_FADE_TIME`] seconds).
//! `Fire`, `Reload`, `Hit` and `Death` are one-shot states: their clip time
//! clamps at the last key (`duration - 1/30 s`) and holds; the others loop.
//! Events ([`AnimEvent`]): `Shot` on entering `Fire`, `Footstep` when a looping
//! move clip crosses 20% / 70% of its cycle, `ReloadDone` / `DeathDone` when the
//! corresponding one-shot clip reaches its end.
//!
//! The machine produces an [`ActorAnim`] view for the existing parallel
//! skinning batch ([`crate::sample_skinning_batch`]), so its per-frame cost is
//! a few float operations and it allocates nothing.

use glam::Mat4;
use gwe_assets_xray::omf::OmfFile;
use gwe_assets_xray::skeleton::{MotionChunk, MotionSet, SmParams};

use crate::batch::{sample_skinning_actor, ActorAnim, PoseScratch};
use crate::clip::{AnimationClip, ClipEventRange};
use crate::direction::{DirectionalClipSet, LocomotionDirection, LocomotionGait};
use crate::error::AnimError;
use crate::pose::{blend, sample_clip_into, LocalPose, TimeWrap};
use crate::skeleton::Skeleton;
use crate::SAMPLE_FPS;

/// Default cross-fade duration of a state change (seconds).
pub const DEFAULT_FADE_TIME: f32 = 0.2;
/// Maximum callbacks kept per update (larger updates drop the extra events).
pub const MAX_EVENTS: usize = 4;
/// Normalised clip phase of the footstep events of a move cycle.
const FOOTSTEP_PHASES: [f32; 2] = [0.2, 0.7];
/// Maximum `dt` accepted by one [`AnimationStateMachine::update`] call.
const MAX_DT: f32 = 0.25;
/// Relative tolerance of the clip-phase event tests.
const PHASE_EPS: f32 = 1e-5;
/// Reference horizontal speed (m/s) the walk locomotion clips were authored for
/// (`norm_walk_fwd_0`; `m_stalker.ltx` `[stalker_movement_speeds] free_stand_walk_forward`).
pub const WALK_STRIDE_SPEED: f32 = 1.1;
/// Reference horizontal speed (m/s) the run locomotion clips were authored for
/// (`norm_run_fwd_0`; `m_stalker.ltx` `free_stand_run_forward`).
pub const RUN_STRIDE_SPEED: f32 = 3.0;
/// Slowest stride playback rate accepted (`set_rate` / [`stride_rate`]).
pub const MIN_STRIDE_RATE: f32 = 0.25;
/// Fastest stride playback rate accepted (`set_rate` / [`stride_rate`]).
pub const MAX_STRIDE_RATE: f32 = 3.0;
/// Calibration speed (m/s of horizontal body travel per second of clip time)
/// of the free-walk `_1` variant `norm_walk_fwd_1`, measured on the hero
/// assets (`stalker_hero_1.ogf` + `stalker_animation.omf`, plan 57/L1):
/// the minimax of the two sole peaks over the stance lies at about 1.013 m/s
/// (sole peak 1.82 cm per leg; the 1.0 trial value gives 1.47 / 2.33 cm).
pub const WALK_ALT_STRIDE_SPEED: f32 = 1.01;
/// Calibration speed of the free-run `_1` variant `norm_run_fwd_1`, measured
/// on the same assets: the minimax lies at about 3.041 m/s (sole peak 1.10 cm
/// per leg; the 3.06 trial value gives 1.32 / 0.89 cm).
pub const RUN_ALT_STRIDE_SPEED: f32 = 3.04;

/// Legacy candidate motions of [`AnimState::Walk`].
const WALK_CANDIDATES_LEGACY: &[&str] = &["norm_walk_fwd_0", "cr_walk_fwd_0", "norm_walk_fwd_1"];
/// Legacy candidate motions of [`AnimState::Run`].
const RUN_CANDIDATES_LEGACY: &[&str] =
    &["norm_run_fwd_0", "cr_run_fwd_0", "norm_run_fwd_1", "cl_run_fwd_0"];
/// Free-movement candidate motions of [`AnimState::Walk`] (`_1` first).
const WALK_CANDIDATES_ALT: &[&str] = &["norm_walk_fwd_1", "norm_walk_fwd_0", "cr_walk_fwd_0"];
/// Free-movement candidate motions of [`AnimState::Run`] (`_1` first).
const RUN_CANDIDATES_ALT: &[&str] =
    &["norm_run_fwd_1", "norm_run_fwd_0", "cr_run_fwd_0", "cl_run_fwd_0"];

/// Explicit free-locomotion profile (plan 57/L1).
///
/// When enabled it selects the `_1` free-movement clip variants for `Walk` and
/// `Run` and calibrates the stride playback rate against each clip's own
/// reference speed `v_ref`: `rate = achieved speed / v_ref`, where `v_ref` is
/// the body travel per second of clip time. `v_ref` already accounts for the
/// clip's authored speed (`MotionDef::speed`), so callers apply that
/// multiplier once, never on top of this rate.
///
/// [`Self::LEGACY`] is the default and reproduces the historical behaviour
/// bit-for-bit (`_0` candidates and [`WALK_STRIDE_SPEED`] /
/// [`RUN_STRIDE_SPEED`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LocomotionProfile {
    enabled: bool,
    walk_v_ref: f32,
    run_v_ref: f32,
}

impl LocomotionProfile {
    /// Default profile: `_0` variants and the legacy reference speeds.
    pub const LEGACY: Self = Self {
        enabled: false,
        walk_v_ref: WALK_STRIDE_SPEED,
        run_v_ref: RUN_STRIDE_SPEED,
    };
    /// Free-movement profile: `_1` variants calibrated at
    /// [`WALK_ALT_STRIDE_SPEED`] / [`RUN_ALT_STRIDE_SPEED`].
    pub const FREE_ALT: Self = Self {
        enabled: true,
        walk_v_ref: WALK_ALT_STRIDE_SPEED,
        run_v_ref: RUN_ALT_STRIDE_SPEED,
    };

    /// Enabled profile with explicit calibration speeds (non-finite or
    /// non-positive values fall back to the `_1` constants).
    pub fn with_v_refs(walk_v_ref: f32, run_v_ref: f32) -> Self {
        Self {
            enabled: true,
            walk_v_ref: if walk_v_ref.is_finite() && walk_v_ref > 0.0 {
                walk_v_ref
            } else {
                WALK_ALT_STRIDE_SPEED
            },
            run_v_ref: if run_v_ref.is_finite() && run_v_ref > 0.0 {
                run_v_ref
            } else {
                RUN_ALT_STRIDE_SPEED
            },
        }
    }

    /// Whether the profile is active ([`Self::LEGACY`] is disabled).
    pub const fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Calibration speed `v_ref` of the clip played by `state`; `None` for
    /// non-locomotion states.
    pub fn v_ref(&self, state: AnimState) -> Option<f32> {
        match state {
            AnimState::Walk | AnimState::WalkAim => Some(self.walk_v_ref),
            AnimState::Run | AnimState::RunAim => Some(self.run_v_ref),
            _ => None,
        }
    }

    /// Stride playback rate of `state` at horizontal `speed`: `speed / v_ref`
    /// clamped to [`MIN_STRIDE_RATE`]`..=`[`MAX_STRIDE_RATE`]. Non-locomotion
    /// states and non-finite speeds return `1.0`.
    pub fn stride_rate(&self, state: AnimState, speed: f32) -> f32 {
        match self.v_ref(state) {
            Some(reference) if speed.is_finite() && reference > 0.0 => {
                (speed.max(0.0) / reference).clamp(MIN_STRIDE_RATE, MAX_STRIDE_RATE)
            }
            _ => 1.0,
        }
    }

    /// Candidate motion names overriding `state` under this profile; `None`
    /// keeps the legacy candidate list of the state.
    pub fn candidates(&self, state: AnimState) -> Option<&'static [&'static str]> {
        if !self.enabled {
            return None;
        }
        match state {
            AnimState::Walk => Some(WALK_CANDIDATES_ALT),
            AnimState::Run => Some(RUN_CANDIDATES_ALT),
            _ => None,
        }
    }
}

impl Default for LocomotionProfile {
    fn default() -> Self {
        Self::LEGACY
    }
}

/// Logical animation state of an NPC.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnimState {
    /// Standing still.
    Idle,
    /// Moving slowly (`move_speed < speed < walk_speed`).
    Walk,
    /// Moving fast (`speed >= walk_speed`).
    Run,
    /// Aiming while walking or standing still (aim pose).
    WalkAim,
    /// Aiming while running.
    RunAim,
    /// One-shot shot pose (`Shot` event on entry).
    Fire,
    /// One-shot reload (`ReloadDone` at the clip end).
    Reload,
    /// One-shot flinch (`hit_recent`).
    Hit,
    /// One-shot death poses, holds the last frame (`DeathDone` at the end).
    Death,
    /// Crouched (no crouch motion in `stalker_animation.omf`: falls back to `Idle`).
    Crouch,
    /// Rising or hovering during a jump.
    Jump,
    /// Descending in the air.
    Fall,
}

impl AnimState {
    /// Number of states.
    pub const COUNT: usize = 12;
    /// All states in priority-free display order.
    pub const ALL: [AnimState; AnimState::COUNT] = [
        AnimState::Idle,
        AnimState::Walk,
        AnimState::Run,
        AnimState::WalkAim,
        AnimState::RunAim,
        AnimState::Fire,
        AnimState::Reload,
        AnimState::Hit,
        AnimState::Death,
        AnimState::Crouch,
        AnimState::Jump,
        AnimState::Fall,
    ];

    /// Dense index in `0..COUNT`.
    pub const fn index(self) -> usize {
        self as usize
    }

    /// State of a dense index.
    pub fn from_index(index: usize) -> Option<AnimState> {
        AnimState::ALL.get(index).copied()
    }

    /// Lower-case report/log name.
    pub const fn as_str(self) -> &'static str {
        match self {
            AnimState::Idle => "idle",
            AnimState::Walk => "walk",
            AnimState::Run => "run",
            AnimState::WalkAim => "walk_aim",
            AnimState::RunAim => "run_aim",
            AnimState::Fire => "fire",
            AnimState::Reload => "reload",
            AnimState::Hit => "hit",
            AnimState::Death => "death",
            AnimState::Crouch => "crouch",
            AnimState::Jump => "jump",
            AnimState::Fall => "fall",
        }
    }

    /// `true` for one-shot states (clamp and hold the last key).
    pub const fn is_oneshot(self) -> bool {
        match self {
            AnimState::Fire | AnimState::Reload | AnimState::Hit | AnimState::Death => true,
            _ => false,
        }
    }

    /// `true` for looping states.
    pub const fn is_looping(self) -> bool {
        !self.is_oneshot()
    }

    /// `true` for the looping locomotion states (Walk, Run and their aiming
    /// variants): the only states whose clip time follows the stride rate.
    pub const fn is_locomotion(self) -> bool {
        matches!(
            self,
            AnimState::Walk | AnimState::Run | AnimState::WalkAim | AnimState::RunAim
        )
    }

    /// Horizontal speed (m/s) the locomotion clip of `state` was authored for;
    /// `None` for every non-locomotion state (one-shots, idle, crouch, jump).
    pub const fn stride_speed(self) -> Option<f32> {
        match self {
            AnimState::Walk | AnimState::WalkAim => Some(WALK_STRIDE_SPEED),
            AnimState::Run | AnimState::RunAim => Some(RUN_STRIDE_SPEED),
            _ => None,
        }
    }
}

/// Stride playback rate of `state` at a horizontal `speed` (m/s):
/// `speed / reference speed of the clip`, clamped to
/// [`MIN_STRIDE_RATE`]`..=`[`MAX_STRIDE_RATE`]. Non-locomotion states
/// (one-shot `Fire`/`Reload`/`Hit`/`Death`, `Jump`, `Idle`, `Crouch`) always
/// play at `1.0`, so a stride rate never distorts them.
pub fn stride_rate(state: AnimState, speed: f32) -> f32 {
    match state.stride_speed() {
        Some(reference) if speed.is_finite() && reference > 0.0 => {
            (speed.max(0.0) / reference).clamp(MIN_STRIDE_RATE, MAX_STRIDE_RATE)
        }
        _ => 1.0,
    }
}

/// Clamps a playback rate into [`MIN_STRIDE_RATE`]`..=`[`MAX_STRIDE_RATE`]
/// (`1.0` for a non-finite value).
fn sanitize_rate(rate: f32) -> f32 {
    if rate.is_finite() {
        rate.clamp(MIN_STRIDE_RATE, MAX_STRIDE_RATE)
    } else {
        1.0
    }
}

/// Clip-timeline event emitted by [`AnimationStateMachine`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnimEvent {
    /// A footstep of a looping move clip (20% / 70% of the cycle).
    Footstep,
    /// Entered `Fire`.
    Shot,
    /// The `Reload` clip reached its end.
    ReloadDone,
    /// The `Death` clip reached its end.
    DeathDone,
}

impl AnimEvent {
    /// Lower-case report/log name.
    pub const fn as_str(self) -> &'static str {
        match self {
            AnimEvent::Footstep => "footstep",
            AnimEvent::Shot => "shot",
            AnimEvent::ReloadDone => "reload_done",
            AnimEvent::DeathDone => "death_done",
        }
    }
}

/// Alternative name of [`AnimEvent`] (clip triggers).
pub type AnimTrigger = AnimEvent;

/// Candidate motion names and fallback states per [`AnimState`].
///
/// The default table uses the real motions of
/// `gamedata/meshes/actors/stalker_animation.omf` (990 motions; names checked
/// against the file). `Crouch` has no motion in that set and falls back to
/// `Idle`.
#[derive(Clone, Debug)]
pub struct AnimClipSet {
    candidates: [&'static [&'static str]; AnimState::COUNT],
    fallback: [AnimState; AnimState::COUNT],
    profile: LocomotionProfile,
}

impl AnimClipSet {
    /// The default table (`stalker_animation.omf` names).
    pub const DEFAULT: AnimClipSet = AnimClipSet {
        candidates: [
            // Idle
            &["norm_idle_0", "cr_idle_0", "cl_idle_1", "norm_idle_1"],
            // Walk
            WALK_CANDIDATES_LEGACY,
            // Run
            RUN_CANDIDATES_LEGACY,
            // WalkAim
            &["norm_torso_0_aim_0", "cr_torso_0_aim_0", "cl_torso_0_aim_0"],
            // RunAim
            &["norm_torso_1_aim_0", "cr_torso_1_aim_0"],
            // Fire
            &["norm_torso_1_attack_0", "cr_torso_1_attack_0"],
            // Reload
            &["norm_torso_1_reload_0", "cr_torso_1_reload_0"],
            // Hit
            &["norm_damage_0", "cr_damage_0"],
            // Death
            &["norm_death_0", "cr_death_0", "norm_dead_stop_0"],
            // Crouch (no crouch motion exists in stalker_animation.omf)
            &[],
            // Jump
            &[
                "norm_jump_idle",
                "cr_jump_idle",
                "norm_jump_begin",
                "cr_jump_begin",
            ],
            // Alternate airborne pose in stalker_animation.omf.
            &["norm_jump_idle_", "norm_jump_idle----"],
        ],
        fallback: [
            AnimState::Idle,
            AnimState::Idle,
            AnimState::Walk,
            AnimState::Walk,
            AnimState::Run,
            AnimState::WalkAim,
            AnimState::WalkAim,
            AnimState::Idle,
            AnimState::Idle,
            AnimState::Idle,
            AnimState::Idle,
            AnimState::Jump,
        ],
        profile: LocomotionProfile::LEGACY,
    };

    /// Candidate motion names of `state` in priority order.
    pub fn candidates(&self, state: AnimState) -> &[&'static str] {
        self.candidates[state.index()]
    }

    /// State whose clip is used when no candidate of `state` is available.
    pub fn fallback(&self, state: AnimState) -> AnimState {
        self.fallback[state.index()]
    }

    /// Locomotion profile this table is configured with.
    pub fn profile(&self) -> LocomotionProfile {
        self.profile
    }

    /// Applies `profile`: an enabled profile puts the `_1` free-movement
    /// variants first in the [`AnimState::Walk`] / [`AnimState::Run`]
    /// candidate lists, a disabled one restores the legacy `_0` lists.
    /// Candidate lists set afterwards with [`Self::set_candidates`] win.
    pub fn set_profile(&mut self, profile: LocomotionProfile) {
        self.profile = profile;
        let (walk, run) = if profile.enabled {
            (WALK_CANDIDATES_ALT, RUN_CANDIDATES_ALT)
        } else {
            (WALK_CANDIDATES_LEGACY, RUN_CANDIDATES_LEGACY)
        };
        self.candidates[AnimState::Walk.index()] = walk;
        self.candidates[AnimState::Run.index()] = run;
    }

    /// [`Self::set_profile`] in builder form.
    pub fn with_profile(mut self, profile: LocomotionProfile) -> Self {
        self.set_profile(profile);
        self
    }

    /// Replaces the candidate names of `state`.
    pub fn set_candidates(&mut self, state: AnimState, names: &'static [&'static str]) {
        self.candidates[state.index()] = names;
    }

    /// Replaces the fallback state of `state` (must not be a cycle).
    pub fn set_fallback(&mut self, state: AnimState, fallback: AnimState) {
        self.fallback[state.index()] = fallback;
    }
}

impl Default for AnimClipSet {
    fn default() -> Self {
        AnimClipSet::DEFAULT.clone()
    }
}

/// Movement and combat signals that drive an [`AnimationStateMachine`].
#[derive(Clone, Copy, Debug)]
pub struct AnimSignals {
    /// Horizontal speed (m/s).
    pub speed: f32,
    /// On the ground.
    pub grounded: bool,
    /// Descending during an airborne episode. Ignored on the ground.
    pub falling: bool,
    /// Crouched.
    pub crouched: bool,
    /// Has a target / weapon raised.
    pub aiming: bool,
    /// Firing this frame (shot pulse).
    pub firing: bool,
    /// Reloading.
    pub reloading: bool,
    /// Took damage recently.
    pub hit_recent: bool,
    /// Dead.
    pub dead: bool,
    /// Speed above which the actor counts as moving (m/s).
    pub move_speed: f32,
    /// Speed from which the actor runs instead of walking (m/s).
    pub walk_speed: f32,
}

impl Default for AnimSignals {
    fn default() -> Self {
        Self {
            speed: 0.0,
            grounded: true,
            falling: false,
            crouched: false,
            aiming: false,
            firing: false,
            reloading: false,
            hit_recent: false,
            dead: false,
            move_speed: 0.25,
            walk_speed: 2.0,
        }
    }
}

impl AnimSignals {
    /// Standing still on the ground.
    pub fn idle() -> Self {
        Self::default()
    }

    /// Moving on the ground at `speed` m/s.
    pub fn moving(speed: f32) -> Self {
        Self {
            speed,
            ..Self::default()
        }
    }

    /// Pose for the current airborne phase.
    pub(crate) fn airborne_state(&self) -> AnimState {
        if self.falling {
            AnimState::Fall
        } else {
            AnimState::Jump
        }
    }

    /// State selected by these signals (the priority table of the module).
    pub fn target_state(&self) -> AnimState {
        let speed = if self.speed.is_finite() {
            self.speed.max(0.0)
        } else {
            0.0
        };
        if self.dead {
            return AnimState::Death;
        }
        if !self.grounded {
            return self.airborne_state();
        }
        if self.hit_recent {
            return AnimState::Hit;
        }
        if self.firing {
            return AnimState::Fire;
        }
        if self.reloading {
            return AnimState::Reload;
        }
        if self.crouched {
            return AnimState::Crouch;
        }
        if speed >= self.walk_speed {
            return if self.aiming {
                AnimState::RunAim
            } else {
                AnimState::Run
            };
        }
        if speed > self.move_speed {
            return if self.aiming {
                AnimState::WalkAim
            } else {
                AnimState::Walk
            };
        }
        if self.aiming {
            AnimState::WalkAim
        } else {
            AnimState::Idle
        }
    }
}

/// Description of one state change returned by
/// [`AnimationStateMachine::update`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnimTransition {
    /// Previous state.
    pub from: AnimState,
    /// New state.
    pub to: AnimState,
    /// Clip state that was fading out (resolved state, see
    /// [`AnimLibrary::clip_state`]).
    pub clip_from: AnimState,
    /// Clip state that fades in.
    pub clip_to: AnimState,
    /// Cross-fade duration used (`0.0` = instant switch).
    pub fade_time: f32,
}

/// Per-state animation clips of one model skeleton.
///
/// The library resolves one clip per [`AnimState`]: the first candidate motion
/// of the [`AnimClipSet`] that decodes for the skeleton, otherwise the clip of
/// the fallback state (recorded in [`Self::fallback_states`]). `from_omf*`
/// decodes only the selected motions (about 10 of the 990 in
/// `stalker_animation.omf`), not the whole file.
#[derive(Clone, Debug)]
pub struct AnimLibrary {
    clips: Vec<AnimationClip>,
    clip_index: [usize; AnimState::COUNT],
    resolved: [AnimState; AnimState::COUNT],
    fallback_states: Vec<AnimState>,
    motions_total: usize,
    profile: LocomotionProfile,
    rejections: Vec<String>,
    diagnostics: Vec<String>,
    /// Decoded directional locomotion cycles (`[gait][direction]` index into
    /// `clips`, plan 57/L5): every slot is `None` until
    /// [`Self::load_directions`] decodes the cycle.
    directions: [[Option<usize>; 4]; 2],
}

impl AnimLibrary {
    /// Decodes the default state clips of an `.omf` file for `skeleton`.
    pub fn from_omf(omf: &OmfFile, skeleton: &Skeleton) -> Result<Self, AnimError> {
        Self::from_omf_with(omf, skeleton, &AnimClipSet::DEFAULT)
    }

    /// [`Self::from_omf`] with an explicit clip table.
    ///
    /// The skeleton must have its motion parameters applied
    /// ([`Skeleton::apply_smparams`]) for the `.omf` slot mapping. Motion
    /// definitions are resolved by their `motion` reference and checked
    /// against the motion names; conflicts are reported through
    /// [`Self::diagnostics`] (plan 57/A4).
    pub fn from_omf_with(
        omf: &OmfFile,
        skeleton: &Skeleton,
        set: &AnimClipSet,
    ) -> Result<Self, AnimError> {
        let motions = omf.motions.as_ref().ok_or(AnimError::NoMotions)?;
        let params = omf.smparams.as_ref();
        let mut clips: Vec<AnimationClip> = Vec::new();
        let mut names: Vec<String> = Vec::new();
        let mut rejections: Vec<String> = Vec::new();
        let mut diagnostics: Vec<String> = Vec::new();
        // Idle candidates first; the generic idle fallback (any decodable
        // motion whose name mentions "idle", else the first decodable motion)
        // is only decoded when no idle candidate exists.
        let mut idle_clip: Option<usize> = None;
        for &cand in set.candidates(AnimState::Idle) {
            if let Some(i) = omf_lookup(
                motions,
                params,
                skeleton,
                cand,
                &mut clips,
                &mut names,
                &mut rejections,
                &mut diagnostics,
            ) {
                idle_clip = Some(i);
                break;
            }
        }
        let idle_fallback = match idle_clip {
            Some(i) => i,
            None => omf_find_containing(
                motions,
                params,
                skeleton,
                "idle",
                &mut clips,
                &mut names,
                &mut rejections,
                &mut diagnostics,
            )
            .or_else(|| {
                omf_find_first(
                    motions,
                    params,
                    skeleton,
                    &mut clips,
                    &mut names,
                    &mut rejections,
                    &mut diagnostics,
                )
            })
            .ok_or(AnimError::NoClips)?,
        };
        let (clip_index, resolved, fallback_states) = resolve_states(
            set,
            |name| {
                omf_lookup(
                    motions,
                    params,
                    skeleton,
                    name,
                    &mut clips,
                    &mut names,
                    &mut rejections,
                    &mut diagnostics,
                )
            },
            Some(idle_fallback),
        )?;
        Ok(Self {
            clips,
            clip_index,
            resolved,
            fallback_states,
            motions_total: motions.motions.len(),
            profile: set.profile(),
            rejections,
            diagnostics,
            directions: [[None; 4]; 2],
        })
    }

    /// Builds a library from already decoded clips, matched by
    /// [`AnimationClip::name`] (clips that match no candidate are kept but
    /// unused; handy for tests and procedural clips).
    pub fn from_clips(clips: Vec<AnimationClip>, set: &AnimClipSet) -> Result<Self, AnimError> {
        if clips.is_empty() {
            return Err(AnimError::NoClips);
        }
        let idle_fallback = clips
            .iter()
            .position(|c| c.name.to_ascii_lowercase().contains("idle"))
            .or(Some(0));
        let (clip_index, resolved, fallback_states) = resolve_states(
            set,
            |name| clips.iter().position(|c| c.name.eq_ignore_ascii_case(name)),
            idle_fallback,
        )?;
        let motions_total = clips.len();
        let diagnostics: Vec<String> = clips
            .iter()
            .flat_map(|c| c.diagnostics.iter().cloned())
            .collect();
        Ok(Self {
            clips,
            clip_index,
            resolved,
            fallback_states,
            motions_total,
            profile: set.profile(),
            rejections: Vec::new(),
            diagnostics,
            directions: [[None; 4]; 2],
        })
    }

    /// Decodes the eight directional locomotion cycles
    /// ([`DirectionalClipSet::DEFAULT`]: `norm_{walk,run}_{fwd,ls,rs,back}_0`,
    /// plan 57/L5) from `omf` and caches them in the library; returns how many
    /// were decoded. Undecodable motions leave their slot empty (recorded in
    /// [`Self::rejections`]) and the forward clip stays in use. Clips already
    /// decoded for the states (for example `norm_walk_fwd_0`) are reused.
    pub fn load_directions(&mut self, omf: &OmfFile, skeleton: &Skeleton) -> usize {
        let Some(motions) = omf.motions.as_ref() else {
            return 0;
        };
        let params = omf.smparams.as_ref();
        let mut names: Vec<String> = self
            .clips
            .iter()
            .map(|c| c.name.to_ascii_lowercase())
            .collect();
        let mut loaded = 0usize;
        for gait in LocomotionGait::ALL {
            for dir in LocomotionDirection::ALL {
                let name = DirectionalClipSet::DEFAULT.candidate(gait, dir);
                if let Some(i) = omf_lookup(
                    motions,
                    params,
                    skeleton,
                    name,
                    &mut self.clips,
                    &mut names,
                    &mut self.rejections,
                    &mut self.diagnostics,
                ) {
                    self.directions[gait.index()][dir.index()] = Some(i);
                    loaded += 1;
                }
            }
        }
        loaded
    }

    /// Directional locomotion cycle of `gait` travelling in `direction`
    /// (`None` until [`Self::load_directions`] decoded that slot).
    pub fn directional_clip(
        &self,
        gait: LocomotionGait,
        direction: LocomotionDirection,
    ) -> Option<&AnimationClip> {
        self.directions[gait.index()][direction.index()].map(|i| &self.clips[i])
    }

    /// `true` when at least one directional locomotion cycle is cached.
    pub fn has_directions(&self) -> bool {
        self.directions.iter().flatten().any(|d| d.is_some())
    }

    /// Locomotion profile the clip table was resolved with.
    pub fn locomotion_profile(&self) -> LocomotionProfile {
        self.profile
    }

    /// Stride playback rate of `state` at horizontal `speed` under the
    /// library's [`LocomotionProfile`] (`speed / v_ref` for the free-movement
    /// profile, [`stride_rate`] for the legacy one).
    pub fn stride_rate(&self, state: AnimState, speed: f32) -> f32 {
        self.profile.stride_rate(state, speed)
    }

    /// Candidate motions rejected while the library was resolved (one entry
    pub fn rejections(&self) -> &[String] {
        &self.rejections
    }

    /// Motion-definition conflicts collected while the clips were resolved
    /// (a definition whose `motion` reference has no matching name, several
    /// definitions referencing the same motion, a motion without a
    /// definition). Kept apart from [`Self::rejections`], which lists
    /// undecodable candidates.
    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Clip played for `state` (the fallback clip when the state has no own
    /// motion for this skeleton).
    pub fn clip(&self, state: AnimState) -> &AnimationClip {
        &self.clips[self.clip_index[state.index()]]
    }

    /// Name of the clip played for `state`.
    pub fn clip_name(&self, state: AnimState) -> &str {
        self.clip(state).name.as_str()
    }

    /// State whose clip is played for `state` (differs only for fallback
    /// states).
    pub fn clip_state(&self, state: AnimState) -> AnimState {
        self.resolved[state.index()]
    }

    /// `true` when `state` has no own clip and uses its fallback state's clip.
    pub fn is_fallback(&self, state: AnimState) -> bool {
        self.resolved[state.index()] != state
    }

    /// States that resolved to a fallback clip.
    pub fn fallback_states(&self) -> &[AnimState] {
        &self.fallback_states
    }

    /// Decoded clips of the library.
    pub fn clips(&self) -> &[AnimationClip] {
        &self.clips
    }

    /// Number of decoded clips.
    pub fn len(&self) -> usize {
        self.clips.len()
    }

    /// Whether the library holds no clip.
    pub fn is_empty(&self) -> bool {
        self.clips.is_empty()
    }

    /// Number of motions in the source set (`0` for [`Self::from_clips`]).
    pub fn motions_total(&self) -> usize {
        self.motions_total
    }

    /// One-line startup report: clips per state and fallback states.
    pub fn summary_line(&self) -> String {
        let mut s = format!("npc anim: {} clips (states:", self.clips.len());
        for state in AnimState::ALL {
            if self.is_fallback(state) {
                s.push_str(&format!(
                    " {}->{}",
                    state.as_str(),
                    self.resolved[state.index()].as_str()
                ));
            } else {
                s.push_str(&format!(" {}={}", state.as_str(), self.clip_name(state)));
            }
        }
        if self.fallback_states.is_empty() {
            s.push_str("; no fallbacks)");
        } else {
            let fb: Vec<String> = self
                .fallback_states
                .iter()
                .map(|st| {
                    format!(
                        "{}->{}",
                        st.as_str(),
                        self.resolved[st.index()].as_str()
                    )
                })
                .collect();
            s.push_str(&format!(
                "; fallback for {} state(s): {})",
                self.fallback_states.len(),
                fb.join(", ")
            ));
        }
        s
    }
}

/// Finds a motion by name (`motion.name`, else the motion definition name) and
/// decodes it into `clips`/`names`, returning its index in `clips`.
///
/// The definition is resolved by the `motion` reference inside
/// [`AnimationClip::from_motion_chunk_with_params`]; its name is checked
/// against the motion chunk and conflicts are collected in `diagnostics`.
///
/// A motion that is found but fails to decode (incomplete/truncated record,
/// slot map mismatch) is recorded once in `rejections` with the diagnostic so
/// the next candidate can be chosen.
fn omf_lookup(
    motions: &MotionSet,
    params: Option<&SmParams>,
    skeleton: &Skeleton,
    name: &str,
    clips: &mut Vec<AnimationClip>,
    names: &mut Vec<String>,
    rejections: &mut Vec<String>,
    diagnostics: &mut Vec<String>,
) -> Option<usize> {
    let lower = name.to_ascii_lowercase();
    if let Some(i) = names.iter().position(|n| *n == lower) {
        return Some(i);
    }
    let motion = motion_for(motions, params, name)?;
    match AnimationClip::from_motion_chunk_with_params(motion, params, skeleton) {
        Ok(clip) => {
            for d in &clip.diagnostics {
                if !diagnostics.iter().any(|x| x == d) {
                    diagnostics.push(d.clone());
                }
            }
            let idx = clips.len();
            clips.push(clip);
            names.push(lower);
            Some(idx)
        }
        Err(e) => {
            let prefix = format!("{lower}: ");
            if !rejections.iter().any(|r| r.starts_with(&prefix)) {
                rejections.push(format!("{prefix}{e}"));
            }
            None
        }
    }
}

/// Decodes the first motion whose name contains `needle`.
fn omf_find_containing(
    motions: &MotionSet,
    params: Option<&SmParams>,
    skeleton: &Skeleton,
    needle: &str,
    clips: &mut Vec<AnimationClip>,
    names: &mut Vec<String>,
    rejections: &mut Vec<String>,
    diagnostics: &mut Vec<String>,
) -> Option<usize> {
    let candidates: Vec<String> = motions
        .motions
        .iter()
        .map(|m| m.name.to_ascii_lowercase())
        .filter(|n| !n.is_empty() && n.contains(needle))
        .collect();
    for name in candidates {
        if let Some(i) = omf_lookup(
            motions,
            params,
            skeleton,
            &name,
            clips,
            names,
            rejections,
            diagnostics,
        ) {
            return Some(i);
        }
    }
    None
}

/// Decodes the first motion of the set that decodes at all.
fn omf_find_first(
    motions: &MotionSet,
    params: Option<&SmParams>,
    skeleton: &Skeleton,
    clips: &mut Vec<AnimationClip>,
    names: &mut Vec<String>,
    rejections: &mut Vec<String>,
    diagnostics: &mut Vec<String>,
) -> Option<usize> {
    let candidates: Vec<String> = motions
        .motions
        .iter()
        .map(|m| m.name.to_ascii_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    for name in candidates {
        if let Some(i) = omf_lookup(
            motions,
            params,
            skeleton,
            &name,
            clips,
            names,
            rejections,
            diagnostics,
        ) {
            return Some(i);
        }
    }
    None
}

/// Motion chunk for a motion name: first the chunk name, then the
/// `S_SMPARAMS` definition name (`def.motion` references the chunk index).
/// Definitions are matched by that reference, never by array position.
fn motion_for<'a>(
    motions: &'a MotionSet,
    params: Option<&SmParams>,
    name: &str,
) -> Option<&'a MotionChunk> {
    if let Some(m) = motions
        .motions
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(name))
    {
        return Some(m);
    }
    let defs = params?.motion_defs.as_slice();
    let def = defs.iter().find(|d| d.name.eq_ignore_ascii_case(name))?;
    motions.motions.iter().find(|m| m.index == def.motion as u32)
}

/// Resolves the clip index and resolved state of every [`AnimState`] from a
/// candidate lookup, applying the fallback chain (states are resolved in
/// [`AnimState::ALL`] order and fallbacks point to earlier states).
type ResolvedStates = (
    [usize; AnimState::COUNT],
    [AnimState; AnimState::COUNT],
    Vec<AnimState>,
);

fn resolve_states(
    set: &AnimClipSet,
    mut lookup: impl FnMut(&str) -> Option<usize>,
    idle_fallback: Option<usize>,
) -> Result<ResolvedStates, AnimError> {
    let mut clip_index = [usize::MAX; AnimState::COUNT];
    let mut resolved = [AnimState::Idle; AnimState::COUNT];
    let mut fallback_states: Vec<AnimState> = Vec::new();
    for state in AnimState::ALL {
        let i = state.index();
        let mut found = None;
        for &cand in set.candidates(state) {
            if let Some(ci) = lookup(cand) {
                found = Some(ci);
                break;
            }
        }
        if let Some(ci) = found {
            clip_index[i] = ci;
            resolved[i] = state;
            continue;
        }
        if state == AnimState::Idle {
            clip_index[i] = idle_fallback.ok_or(AnimError::NoClips)?;
            resolved[i] = AnimState::Idle;
            continue;
        }
        let fb = set.fallback(state);
        debug_assert!(
            fb.index() < i,
            "fallback of {:?} must be an earlier state (got {:?})",
            state,
            fb
        );
        let fb_idx = fb.index();
        if clip_index[fb_idx] == usize::MAX {
            // Degenerate table (unknown fallback): resolve to idle.
            clip_index[i] = idle_fallback.ok_or(AnimError::NoClips)?;
            resolved[i] = AnimState::Idle;
        } else {
            clip_index[i] = clip_index[fb_idx];
            resolved[i] = resolved[fb_idx];
        }
        fallback_states.push(state);
    }
    Ok((clip_index, resolved, fallback_states))
}

/// State machine of one animated actor: current [`AnimState`], clip time,
/// cross-fade to the previous clip and clip-timeline events.
///
/// Transitions preserve the clip phase (`plan 57/L4`): the outgoing side is
/// frozen as a brief mixed source when a fade is interrupted, keeps its own
/// stride rate and end rule while fading, and a state change that resolves
/// to the same clip keeps the local time (only a one-shot action restarts).
#[derive(Clone, Debug)]
pub struct AnimationStateMachine {
    state: AnimState,
    clip_state: AnimState,
    prev_clip_state: AnimState,
    time: f32,
    prev_time: f32,
    /// Stride rate the outgoing clip was advancing at when the fade began.
    prev_rate: f32,
    /// `true` when the outgoing side was advanced at its stride rate.
    prev_striding: bool,
    /// `true` when the outgoing clip holds its last key.
    prev_holds: bool,
    /// Older component of an interrupted cross-fade (frozen brief source).
    prev_aux: Option<PrevAux>,
    fade_duration: f32,
    fade_elapsed: f32,
    fading: bool,
    transitions: u64,
    events: [AnimEvent; MAX_EVENTS],
    event_len: usize,
    end_emitted: bool,
    /// Stride playback rate of the locomotion states (see [`stride_rate`]).
    rate: f32,
    /// Directional locomotion cycle selected for `Walk`/`Run` (plan 57/L5):
    /// `None` (and `Some(Forward)`) play the state's own cycle, other
    /// directions switch to [`AnimLibrary::directional_clip`] when loaded.
    direction: Option<LocomotionDirection>,
}

/// Locomotion gait whose directional cycles `state` can switch to: only the
/// travelling states `Walk` and `Run`; aiming states keep their torso clips.
fn directional_gait(state: AnimState) -> Option<LocomotionGait> {
    match state {
        AnimState::Walk => Some(LocomotionGait::Walk),
        AnimState::Run => Some(LocomotionGait::Run),
        _ => None,
    }
}

/// Frozen older component of an interrupted cross-fade: the outgoing source
/// is `mix(prev, aux, weight)` evaluated at the captured times (plan 57/L4).
#[derive(Clone, Copy, Debug)]
struct PrevAux {
    clip_state: AnimState,
    time: f32,
    holds: bool,
    /// Weight of this clip inside the outgoing source mixture (`0..=1`); the
    /// main previous side keeps `1 - weight`.
    weight: f32,
}

impl AnimationStateMachine {
    /// New machine in [`AnimState::Idle`] with the library's idle clip.
    pub fn new(lib: &AnimLibrary) -> Self {
        Self::with_state(lib, AnimState::Idle)
    }

    /// New machine already in `state` (no fade, time `0`).
    pub fn with_state(lib: &AnimLibrary, state: AnimState) -> Self {
        let clip_state = lib.clip_state(state);
        let holds = state.is_oneshot() || lib.clip(clip_state).holds_last_key();
        Self {
            state,
            clip_state,
            prev_clip_state: clip_state,
            time: 0.0,
            prev_time: 0.0,
            prev_rate: 1.0,
            prev_striding: false,
            prev_holds: holds,
            prev_aux: None,
            fade_duration: DEFAULT_FADE_TIME,
            fade_elapsed: 0.0,
            fading: false,
            transitions: 0,
            events: [AnimEvent::Footstep; MAX_EVENTS],
            event_len: 0,
            end_emitted: false,
            rate: 1.0,
            direction: None,
        }
    }

    /// Current (requested) state.
    pub fn state(&self) -> AnimState {
        self.state
    }

    /// Resolved state whose clip is playing (differs from [`Self::state`] for
    /// fallback states such as `Crouch`).
    pub fn clip_state(&self) -> AnimState {
        self.clip_state
    }

    /// Time inside the current clip (seconds).
    pub fn time(&self) -> f32 {
        self.time
    }

    /// Resolved state of the outgoing clip of the current cross-fade.
    pub fn prev_clip_state(&self) -> AnimState {
        self.prev_clip_state
    }

    /// Time inside the outgoing clip of the current cross-fade (seconds).
    pub fn prev_time(&self) -> f32 {
        self.prev_time
    }

    /// Stride rate the outgoing clip of the current cross-fade is advancing
    /// at (its own rate captured when the transition began).
    pub fn prev_rate(&self) -> f32 {
        self.prev_rate
    }

    /// `true` when the outgoing clip holds its last key instead of looping.
    pub fn prev_holds_last_key(&self) -> bool {
        self.prev_holds
    }

    /// `true` while the fade-out side is a frozen mixture of an interrupted
    /// cross-fade (two clips blended into one brief source).
    pub fn has_interrupted_source(&self) -> bool {
        self.fading && self.prev_aux.is_some()
    }

    /// Cross-fade duration of the next state change (seconds, `0` = instant).
    pub fn fade_time(&self) -> f32 {
        self.fade_duration
    }

    /// Sets the cross-fade duration (clamped to `0..=1` s).
    pub fn set_fade_time(&mut self, seconds: f32) {
        self.fade_duration = if seconds.is_finite() {
            seconds.clamp(0.0, 1.0)
        } else {
            0.0
        };
    }

    /// Stride playback rate applied to the locomotion states (`1.0` default).
    pub fn rate(&self) -> f32 {
        self.rate
    }

    /// Sets the stride playback rate of the locomotion states (`Walk`, `Run`,
    /// `WalkAim`, `RunAim`), clamped to
    /// [`MIN_STRIDE_RATE`]`..=`[`MAX_STRIDE_RATE`]; non-finite values reset it
    /// to `1.0`. Derive it from the horizontal speed with [`stride_rate`].
    /// One-shot and idle states ignore the rate.
    pub fn set_rate(&mut self, rate: f32) {
        self.rate = sanitize_rate(rate);
    }

    /// `true` while a cross-fade between two clips is in progress.
    pub fn is_fading(&self) -> bool {
        self.fading
    }

    /// Linear progress of the current cross-fade (`0` = previous clip,
    /// `1` = current clip / not fading).
    pub fn fade_progress(&self) -> f32 {
        if !self.fading || self.fade_duration <= 0.0 {
            1.0
        } else {
            (self.fade_elapsed / self.fade_duration).clamp(0.0, 1.0)
        }
    }

    /// Smoothed cross-fade weight toward the current clip (smoothstep of
    /// [`Self::fade_progress`]); `1.0` when not fading.
    pub fn fade_weight(&self) -> f32 {
        let t = self.fade_progress();
        t * t * (3.0 - 2.0 * t)
    }

    /// Number of state changes performed so far.
    pub fn transitions(&self) -> u64 {
        self.transitions
    }

    /// Events emitted by the last [`Self::update`] call.
    pub fn events(&self) -> &[AnimEvent] {
        &self.events[..self.event_len]
    }

    /// Clip of the current resolved state (the directional locomotion cycle
    /// when one is selected and loaded, plan 57/L5).
    pub fn clip<'a>(&self, lib: &'a AnimLibrary) -> &'a AnimationClip {
        self.current_clip(lib)
    }

    /// Clip played for the current resolved clip state.
    pub fn current_clip<'a>(&self, lib: &'a AnimLibrary) -> &'a AnimationClip {
        self.clip_of(lib, self.clip_state)
    }

    /// Clip played for `clip_state` under the selected direction (directional
    /// locomotion cycle of `Walk`/`Run`, else the state's own clip).
    pub fn clip_of<'a>(&self, lib: &'a AnimLibrary, clip_state: AnimState) -> &'a AnimationClip {
        if let (Some(gait), Some(dir)) = (directional_gait(clip_state), self.direction) {
            if let Some(clip) = lib.directional_clip(gait, dir) {
                return clip;
            }
        }
        lib.clip(clip_state)
    }

    /// Directional locomotion cycle selected for `Walk`/`Run` (plan 57/L5).
    pub fn direction(&self) -> Option<LocomotionDirection> {
        self.direction
    }

    /// Selects the directional locomotion cycle (plan 57/L5): `None` and
    /// `Some(Forward)` play the state's own cycle; the other directions
    /// switch `Walk`/`Run` to [`AnimLibrary::directional_clip`] when that
    /// family was loaded. The clip phase is kept (normalised phase when the
    /// cycle durations differ, so the planted foot side stays on the cycle).
    pub fn set_direction(&mut self, lib: &AnimLibrary, direction: Option<LocomotionDirection>) {
        let direction = match direction {
            None | Some(LocomotionDirection::Forward) => None,
            Some(d) => Some(d),
        };
        if direction == self.direction {
            return;
        }
        let old_clip = self.current_clip(lib);
        let old_time = self.time;
        self.direction = direction;
        let new_clip = self.current_clip(lib);
        if !std::ptr::eq(old_clip, new_clip) {
            let odur = old_clip.duration.max(0.0);
            let ndur = new_clip.duration.max(0.0);
            if odur > 0.0 && ndur > 0.0 {
                self.time = if (odur - ndur).abs() < 1e-4 {
                    old_time.rem_euclid(ndur)
                } else {
                    transfer_clip_phase(old_clip, old_time, new_clip)
                };
            } else {
                self.time = 0.0;
            }
        }
    }

    /// Places the current clip at `time` seconds (wrapped into the clip
    /// duration), keeping the state and dropping any fade; used to
    /// decorrelate actors seeded with a phase offset. Seeking to the held
    /// end of a one-shot consumes its completion without emitting an event.
    pub fn seek(&mut self, lib: &AnimLibrary, time: f32) {
        let clip = lib.clip(self.clip_state);
        let dur = clip.duration.max(0.0);
        self.time = if dur > 0.0 && time.is_finite() {
            time.rem_euclid(dur)
        } else {
            0.0
        };
        self.fading = false;
        self.fade_elapsed = 0.0;
        self.end_emitted = self.state.is_oneshot()
            && self.time >= (dur - 1.0 / SAMPLE_FPS).max(0.0);
        self.prev_clip_state = self.clip_state;
        self.prev_time = self.time;
        self.prev_rate = self.rate;
        self.prev_striding = false;
        self.prev_holds = self.state.is_oneshot() || clip.holds_last_key();
        self.prev_aux = None;
    }

    /// Samples an externally synchronized gait cycle. The outgoing pose
    /// keeps its fade and changing the sample does not emit animation events.
    pub fn sync_gait_phase(&mut self, lib: &AnimLibrary, phase: f32) {
        let clip = self.current_clip(lib);
        if self.state.is_locomotion()
            && self.clip_state.is_locomotion()
            && clip.wrap() == TimeWrap::Loop
            && phase.is_finite()
        {
            self.time = phase.rem_euclid(1.0) * clip.duration;
        }
    }

    pub(crate) fn sync_air_age(&mut self, lib: &AnimLibrary, age: f32) {
        if !matches!(self.state, AnimState::Jump | AnimState::Fall) || !age.is_finite() {
            return;
        }
        let clip = self.current_clip(lib);
        let age = age * clip.speed;
        self.time = if clip.holds_last_key() {
            age.min((clip.duration - 1. / SAMPLE_FPS).max(0.))
        } else if clip.duration > 0. {
            age.rem_euclid(clip.duration)
        } else {
            0.
        };
    }

    pub(crate) fn sync_fire_age(&mut self, lib: &AnimLibrary, seconds: f32) {
        if self.state == AnimState::Fire && seconds.is_finite() {
            let end = (self.current_clip(lib).duration - 1.0 / SAMPLE_FPS).max(0.0);
            self.time = seconds.clamp(0.0, end);
            self.end_emitted = self.time >= end;
        }
    }

    /// Sample a reload owned by the simulation. The machine retains its
    /// cross-fade and the simulation owns completion.
    pub(crate) fn sync_reload_phase(&mut self, lib: &AnimLibrary, phase: f32) {
        if self.state == AnimState::Reload && phase.is_finite() {
            let end = (self.current_clip(lib).duration - 1.0 / SAMPLE_FPS).max(0.0);
            self.time = phase.clamp(0.0, 1.0) * end;
            self.end_emitted = true;
        }
    }

    /// Switches to `state` immediately (no fade) and resets the clip time and
    /// counters; used for teleports/respawns.
    pub fn reset(&mut self, lib: &AnimLibrary, state: AnimState) {
        self.state = state;
        self.clip_state = lib.clip_state(state);
        self.prev_clip_state = self.clip_state;
        self.time = 0.0;
        self.prev_time = 0.0;
        self.prev_striding = false;
        self.prev_holds =
            state.is_oneshot() || lib.clip(self.clip_state).holds_last_key();
        self.prev_aux = None;
        self.fading = false;
        self.fade_elapsed = 0.0;
        self.end_emitted = false;
        self.event_len = 0;
    }

    /// Advances the machine by `dt` seconds under `signals` at the stored
    /// stride rate ([`Self::rate`], `1.0` by default).
    ///
    /// Returns `Some(transition)` when the state changed in this call (the
    /// new clip cross-fades in from the previous clip over
    /// [`Self::fade_time`]; its phase is transferred from the previous clip
    /// when both are locomotion states, otherwise it starts at `0` or is
    /// kept when the resolved clip did not change). Emitted events of this
    /// call are available from [`Self::events`] afterwards. Allocation-free.
    pub fn update(
        &mut self,
        lib: &AnimLibrary,
        signals: &AnimSignals,
        dt: f32,
    ) -> Option<AnimTransition> {
        let target = signals.target_state();
        let rate = self.rate;
        self.update_target(lib, target, dt, rate, None)
    }

    /// [`Self::update`] with an explicit stride `rate` for this call (e.g.
    /// [`stride_rate`] of the target state and the actor's speed).
    ///
    /// The rate is stored ([`Self::rate`] reflects it afterwards) and only
    /// applied to the locomotion states: one-shot `Fire`/`Reload`/`Hit`/
    /// `Death`, `Jump`, `Idle` and `Crouch` always advance at real time. The
    /// outgoing side of a cross-fade keeps the rate it had before the
    /// transition.
    pub fn update_with_rate(
        &mut self,
        lib: &AnimLibrary,
        signals: &AnimSignals,
        dt: f32,
        rate: f32,
    ) -> Option<AnimTransition> {
        let target = signals.target_state();
        self.update_target(lib, target, dt, rate, None)
    }

    /// Advances the machine towards an explicit logical `target` state (used
    /// by the layered player, plan 57/L3, and by scripted playback). Same
    /// transition, phase and rate rules as [`Self::update_with_rate`].
    pub fn update_state(
        &mut self,
        lib: &AnimLibrary,
        target: AnimState,
        dt: f32,
        rate: f32,
    ) -> Option<AnimTransition> {
        self.update_target(lib, target, dt, rate, None)
    }

    /// [`Self::update`] driven by the achieved horizontal path of one step
    /// (plan 57 L2/T1): `delta_path` metres were travelled since the previous
    /// call. Locomotion clip time advances by exactly `delta_path / v_ref` of
    /// the cycle ([`LocomotionProfile::v_ref`], capped at
    /// [`MAX_STRIDE_RATE`]` × dt`), so there is neither a stride-clamp floor
    /// nor any scaling of `dt`; one-shot actions, idle, the cross-fade and the
    /// outgoing side that is not a locomotion cycle advance in real `dt`.
    /// `rate` is stored ([`Self::rate`]) and only used for locomotion states
    /// whose profile has no `v_ref`.
    pub fn update_with_step(
        &mut self,
        lib: &AnimLibrary,
        signals: &AnimSignals,
        dt: f32,
        delta_path: f32,
    ) -> Option<AnimTransition> {
        let target = signals.target_state();
        let rate = self.rate;
        self.update_target(lib, target, dt, rate, Some(delta_path))
    }

    /// [`Self::update_state`] driven by the achieved path ([`Self::update_with_step`]).
    pub fn update_state_step(
        &mut self,
        lib: &AnimLibrary,
        target: AnimState,
        dt: f32,
        rate: f32,
        delta_path: f32,
    ) -> Option<AnimTransition> {
        self.update_target(lib, target, dt, rate, Some(delta_path))
    }

    /// Clip-time advance of a locomotion state for `dt` seconds at `rate`, or
    /// the exact `delta_path / v_ref` when the caller tracks the path.
    /// Non-positive `dt` advances nothing.
    fn locomotion_step(
        &self,
        lib: &AnimLibrary,
        clip_state: AnimState,
        dt: f32,
        rate: f32,
        path: Option<f32>,
    ) -> f32 {
        if !(dt > 0.0) {
            return 0.0;
        }
        match path {
            Some(p) => {
                let p = if p.is_finite() { p.max(0.0) } else { 0.0 };
                match lib.locomotion_profile().v_ref(clip_state) {
                    Some(vref) if vref > 0.0 => (p / vref).min(dt * MAX_STRIDE_RATE),
                    _ => dt * rate,
                }
            }
            None => dt * rate,
        }
    }

    fn update_target(
        &mut self,
        lib: &AnimLibrary,
        target: AnimState,
        dt: f32,
        rate: f32,
        path: Option<f32>,
    ) -> Option<AnimTransition> {
        let dt = if dt.is_finite() {
            dt.clamp(0.0, MAX_DT)
        } else {
            0.0
        };
        self.event_len = 0;
        let new_rate = sanitize_rate(rate);
        // Rate the outgoing clip was advancing at until this call.
        let outgoing_rate = self.rate;
        self.rate = new_rate;
        let mut transition = None;
        if target != self.state {
            let from = self.state;
            let clip_from = self.clip_state;
            let clip_to = lib.clip_state(target);
            let old_time = self.time;
            let same_clip = clip_from == clip_to;
            let restart_action = target.is_oneshot();
            self.transitions += 1;
            if same_clip && !restart_action {
                // Logical state change on the same resolved clip: keep the
                // local phase; a one-shot action is the explicit restart.
                self.state = target;
                self.clip_state = clip_to;
                self.prev_clip_state = clip_to;
                self.prev_time = old_time;
                self.prev_rate = outgoing_rate;
                self.prev_striding = from.is_locomotion() && clip_from == from;
                self.prev_holds = self.clip_of(lib, clip_to).holds_last_key();
                self.prev_aux = None;
                self.fading = false;
                self.fade_elapsed = 0.0;
                self.end_emitted = false;
                transition = Some(AnimTransition {
                    from,
                    to: target,
                    clip_from,
                    clip_to,
                    fade_time: 0.0,
                });
            } else {
                let src_holds =
                    from.is_oneshot() || self.clip_of(lib, clip_from).holds_last_key();
                // Interrupting an active fade: freeze the mixed pose as the
                // brief outgoing source of the new transition.
                let was_fading = self.fading
                    && self.fade_duration > 0.0
                    && self.prev_clip_state != clip_from;
                let aux = if was_fading {
                    Some(PrevAux {
                        clip_state: self.prev_clip_state,
                        time: self.prev_time,
                        holds: self.prev_holds,
                        weight: 1.0 - self.fade_weight(),
                    })
                } else {
                    None
                };
                self.prev_clip_state = clip_from;
                self.prev_time = old_time;
                self.prev_rate = outgoing_rate;
                self.prev_striding = from.is_locomotion() && clip_from == from;
                self.prev_holds = src_holds;
                self.prev_aux = aux;
                self.state = target;
                self.clip_state = clip_to;
                self.time = if restart_action {
                    0.0
                } else if from.is_locomotion() && target.is_locomotion() {
                    transfer_clip_phase(
                        self.clip_of(lib, clip_from),
                        old_time,
                        self.clip_of(lib, clip_to),
                    )
                } else {
                    0.0
                };
                self.end_emitted = false;
                self.fading = clip_from != clip_to && self.fade_duration > 0.0;
                self.fade_elapsed = 0.0;
                transition = Some(AnimTransition {
                    from,
                    to: target,
                    clip_from,
                    clip_to,
                    fade_time: if self.fading { self.fade_duration } else { 0.0 },
                });
            }
            if target == AnimState::Fire {
                self.push_event(AnimEvent::Shot);
            }
        }
        self.advance(lib, dt, new_rate, path);
        transition
    }

    /// Advances the clip time, the cross-fade and the clip-timeline events.
    ///
    /// `rate` is the stride playback rate of the locomotion states (see
    /// [`stride_rate`]): their clip time advances by `dt * rate`, every other
    /// state (one-shot `Fire`/`Reload`/`Hit`/`Death`, `Jump`, `Idle`,
    /// `Crouch`, and locomotion states that fell back to a foreign clip)
    /// advances by the real `dt`. The one-shot end rule is the clip's own
    /// [`ClipEndMode`] (`esmStopAtEnd` or `esmFX`) or the state being a
    /// one-shot action; both sides of a cross-fade use the same time rule,
    /// each at its own captured pace and end mode. The cross-fade itself
    /// always runs in real time.
    fn advance(&mut self, lib: &AnimLibrary, dt: f32, rate: f32, path: Option<f32>) {
        let clip = self.current_clip(lib);
        let duration = clip.duration.max(0.0);
        let holds = self.state.is_oneshot() || clip.holds_last_key();
        let hold_end = (duration - 1.0 / SAMPLE_FPS).max(0.0);
        // Stride-matched time step: only a locomotion state playing its own
        // Stride-matched time step: only a locomotion state playing its own
        // clip follows the actor's horizontal speed (or its achieved path).
        let striding = self.state.is_locomotion() && self.clip_state == self.state;
        let clip_dt = if striding {
            self.locomotion_step(lib, self.clip_state, dt, rate, path)
        } else {
            dt
        };
        let start = self.time;
        if duration <= 0.0 {
            self.time = 0.0;
        } else if holds {
            self.time = (start + clip_dt).min(hold_end);
        } else {
            self.time = (start + clip_dt).rem_euclid(duration);
        }
        // Footsteps of the looping move states: crossings of the cycle marks.
        if clip_dt > 0.0
            && duration > 0.0
            && matches!(
                self.state,
                AnimState::Walk | AnimState::Run | AnimState::WalkAim | AnimState::RunAim
            )
        {
            let mut stepped = false;
            let p0 = start / duration;
            let p1 = p0 + clip_dt / duration;
            let first_cycle = p0.floor() as i64;
            let last_cycle = p1.floor() as i64;
            'cycles: for k in first_cycle..=last_cycle {
                for mark in FOOTSTEP_PHASES {
                    let x = k as f32 + mark;
                    if x > p0 + PHASE_EPS && x <= p1 + PHASE_EPS {
                        self.push_event(AnimEvent::Footstep);
                        stepped = true;
                        break 'cycles;
                    }
                }
            }
            let _ = stepped;
        }
        // One-shot end events: `ReloadDone` / `DeathDone` at the clip end.
        if dt > 0.0 && !self.end_emitted && duration > 0.0 && self.time >= hold_end - PHASE_EPS {
            match self.state {
                AnimState::Reload => {
                    self.end_emitted = true;
                    self.push_event(AnimEvent::ReloadDone);
                }
                AnimState::Death => {
                    self.end_emitted = true;
                    self.push_event(AnimEvent::DeathDone);
                }
                _ => {}
            }
        }
        // Cross-fade progress (real time); the outgoing clip keeps running
        // meanwhile at its own captured stride rate and end rule, unless it
        // is a frozen interrupted source.
        if self.fading {
            if self.prev_aux.is_none() {
                let pdur = self.clip_of(lib, self.prev_clip_state).duration.max(0.0);
                if pdur > 0.0 {
                    let prev_dt = if self.prev_striding {
                        self.locomotion_step(lib, self.prev_clip_state, dt, self.prev_rate, path)
                    } else {
                        dt
                    };
                    if self.prev_holds {
                        let pend = (pdur - 1.0 / SAMPLE_FPS).max(0.0);
                        self.prev_time = (self.prev_time + prev_dt).min(pend);
                    } else {
                        self.prev_time = (self.prev_time + prev_dt).rem_euclid(pdur);
                    }
                }
            }
            self.fade_elapsed += dt;
            if self.fade_elapsed >= self.fade_duration {
                self.fading = false;
                self.prev_aux = None;
            }
        }
    }

    #[inline]
    fn push_event(&mut self, event: AnimEvent) {
        if self.event_len < MAX_EVENTS {
            self.events[self.event_len] = event;
            self.event_len += 1;
        }
    }

    /// Time wrap used for the current clip (its own end rule, tightened by
    /// the state being a one-shot action).
    fn current_wrap(&self, lib: &AnimLibrary) -> TimeWrap {
        let clip = self.current_clip(lib);
        if self.state.is_oneshot() || clip.holds_last_key() {
            TimeWrap::Clamp
        } else {
            clip.wrap()
        }
    }

    /// View of this machine for the parallel skinning batch
    /// ([`crate::sample_skinning_batch`]): while fading, the previous clip is
    /// the primary clip and the current clip is the cross-fade target with
    /// weight [`Self::fade_weight`]. A frozen interrupted source uses the
    /// main outgoing clip (the older component is only visible through
    /// [`Self::sample_pose_into`] / [`Self::sample_skinning`]).
    pub fn actor_anim<'a>(
        &'a self,
        lib: &'a AnimLibrary,
        skeleton: &'a Skeleton,
    ) -> ActorAnim<'a> {
        let clip = self.current_clip(lib);
        if self.fading
            && self.fade_duration > 0.0
            && self.prev_clip_state != self.clip_state
        {
            let prev = self.clip_of(lib, self.prev_clip_state);
            return ActorAnim {
                skeleton,
                clip: prev,
                time: self.prev_time,
                fade_clip: Some(clip),
                fade_time: self.time,
                fade: self.fade_weight(),
            };
        }
        ActorAnim {
            skeleton,
            clip,
            time: self.time,
            fade_clip: None,
            fade_time: 0.0,
            fade: 0.0,
        }
    }

    /// Samples the current (cross-faded) local pose into `out`, reusing
    /// `scratch` (no allocation once the poses are sized).
    pub fn sample_pose_into(
        &self,
        lib: &AnimLibrary,
        skeleton: &Skeleton,
        scratch: &mut PoseScratch,
        out: &mut LocalPose,
    ) {
        let clip = self.current_clip(lib);
        sample_clip_into(skeleton, clip, self.time, self.current_wrap(lib), out);
        if self.fading
            && self.fade_duration > 0.0
            && self.prev_clip_state != self.clip_state
        {
            let prev = self.clip_of(lib, self.prev_clip_state);
            let prev_wrap = if self.prev_holds {
                TimeWrap::Clamp
            } else {
                prev.wrap()
            };
            sample_clip_into(
                skeleton,
                prev,
                self.prev_time,
                prev_wrap,
                &mut scratch.pose,
            );
            if let Some(aux) = self.prev_aux {
                let aux_clip = self.clip_of(lib, aux.clip_state);
                let aux_wrap = if aux.holds {
                    TimeWrap::Clamp
                } else {
                    aux_clip.wrap()
                };
                sample_clip_into(
                    skeleton,
                    aux_clip,
                    aux.time,
                    aux_wrap,
                    &mut scratch.fade,
                );
                // Outgoing source = mix(main prev, older aux, aux.weight).
                blend(&mut scratch.pose, &scratch.fade, aux.weight);
            }
            // `out` holds the target clip: blend towards the outgoing source
            // by the complement of the fade weight.
            blend(out, &scratch.pose, 1.0 - self.fade_weight());
        }
    }

    /// Samples the current local pose into `out` (allocates the fade pose
    /// scratch; use [`Self::sample_pose_into`] in hot loops).
    pub fn sample_pose(&self, lib: &AnimLibrary, skeleton: &Skeleton, out: &mut LocalPose) {
        let mut scratch = PoseScratch::new();
        self.sample_pose_into(lib, skeleton, &mut scratch, out);
    }

    /// Builds the skinning matrices of the current pose into `out`, reusing
    /// `scratch`.
    pub fn sample_skinning(
        &self,
        lib: &AnimLibrary,
        skeleton: &Skeleton,
        scratch: &mut PoseScratch,
        out: &mut Vec<Mat4>,
    ) {
        sample_skinning_actor(&self.actor_anim(lib, skeleton), scratch, out);
    }
}

/// Transfers a clip-local time from one clip to another (plan 57/L4).
///
/// Foot marks (`Left foot` / `Right foot`) are matched by side: when `time`
/// lies inside a stance interval of `from`, the result is the time at the
/// same progress inside the matching side's stance interval of `to` (the
/// interval of the same side with the closest length). This keeps the
/// planted foot on the same side when the clip changes, for example
/// `norm_walk_fwd_0` → `norm_walk_fwd_1`. When either clip has no matching
/// side mark or `time` lies outside a stance interval, the normalised phase
/// `time / from.duration` is mapped onto `to.duration`.
pub fn transfer_clip_phase(from: &AnimationClip, time: f32, to: &AnimationClip) -> f32 {
    let fdur = from.duration.max(0.0);
    let tdur = to.duration.max(0.0);
    if fdur <= 0.0 || tdur <= 0.0 || !time.is_finite() {
        return 0.0;
    }
    let t = time.rem_euclid(fdur);
    for side in ["left", "right"] {
        if let (Some(fm), Some(tm)) = (
            find_side_mark(&from.events, side),
            find_side_mark(&to.events, side),
        ) {
            if let Some((progress, len)) = stance_progress(fm, t, fdur) {
                if let Some(dst) = time_at_stance_progress(tm, progress, tdur, len) {
                    return dst;
                }
            }
        }
    }
    let phase = (t / fdur).rem_euclid(1.0);
    (phase * tdur).rem_euclid(tdur)
}

/// Event range whose name mentions `side` (lower case) and a foot/step/leg.
fn find_side_mark<'a>(events: &'a [ClipEventRange], side: &str) -> Option<&'a ClipEventRange> {
    events.iter().find(|e| {
        let n = e.name.to_ascii_lowercase();
        n.contains(side) && (n.contains("foot") || n.contains("step") || n.contains("leg"))
    })
}

/// `(progress, interval_length)` of `t` inside one of the mark's intervals,
/// or `None` when `t` is outside every interval.
fn stance_progress(mark: &ClipEventRange, t: f32, dur: f32) -> Option<(f32, f32)> {
    for &(a, b) in &mark.intervals {
        let len = b - a;
        if len <= 1e-6 {
            continue;
        }
        for k in [-1.0f32, 0.0, 1.0] {
            let local = t + k * dur;
            if local >= a - 1e-4 && local <= b + 1e-4 {
                let progress = ((local - a) / len).clamp(0.0, 1.0);
                return Some((progress, len));
            }
        }
    }
    None
}

/// Time inside the mark's interval with the length closest to `prefer_len`
/// at `progress`.
fn time_at_stance_progress(
    mark: &ClipEventRange,
    progress: f32,
    dur: f32,
    prefer_len: f32,
) -> Option<f32> {
    let mut best: Option<(f32, f32, f32)> = None;
    for &(a, b) in &mark.intervals {
        let len = b - a;
        if len <= 1e-6 {
            continue;
        }
        let diff = (len - prefer_len).abs();
        if best.map_or(true, |(d, _, _)| diff < d) {
            best = Some((diff, len, a));
        }
    }
    let (_, len, a) = best?;
    Some((a + progress * len).rem_euclid(dur))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clip::BoneTrack;
    use crate::pose::sample_clip;
    use crate::tests_support::ogf_with_bones;
    use glam::{Quat, Vec3};

    const REAL_ROOT: &str = r"D:\Games\GlobalWarRust";

    fn skeleton() -> Skeleton {
        let ogf = ogf_with_bones(&[
            ("root", "", [0.0; 3], [0.0; 3]),
            ("mid", "root", [0.0; 3], [0.0, 1.0, 0.0]),
            ("tip", "mid", [0.0; 3], [0.0, 1.0, 0.0]),
        ]);
        Skeleton::from_ogf(&ogf).expect("skeleton")
    }

    /// Clip rotating the `mid` bone from 0 to `angle` over `key_len` frames.
    fn spin_clip(name: &str, key_len: u32, angle: f32) -> AnimationClip {
        let mut tracks = vec![None; 3];
        let frames = key_len.max(2) - 1;
        let keys: Vec<Quat> = (0..key_len)
            .map(|i| Quat::from_rotation_z(angle * i as f32 / frames as f32))
            .collect();
        let trans: Vec<Vec3> = vec![Vec3::new(0.0, 1.0, 0.0); key_len as usize];
        tracks[1] = Some(BoneTrack::new(keys, trans));
        AnimationClip::from_tracks(name, key_len, tracks)
    }

    /// Real motion names of `stalker_animation.omf` with distinct poses.
    const TEST_NAMES: [(&str, u32, f32); 11] = [
        ("norm_idle_0", 60, 0.0),
        ("norm_walk_fwd_0", 30, 0.2),
        ("norm_run_fwd_0", 24, 0.5),
        ("norm_torso_0_aim_0", 60, 0.7),
        ("norm_torso_1_aim_0", 60, 0.9),
        ("norm_torso_1_attack_0", 10, 1.2),
        ("norm_torso_1_reload_0", 30, 1.5),
        ("norm_damage_0", 12, 1.8),
        ("norm_death_0", 24, 2.2),
        ("norm_jump_idle", 12, 2.5),
        ("norm_jump_idle_", 21, 2.8),
    ];

    fn test_lib() -> AnimLibrary {
        let clips = TEST_NAMES
            .iter()
            .map(|&(n, k, a)| spin_clip(n, k, a))
            .collect();
        AnimLibrary::from_clips(clips, &AnimClipSet::DEFAULT).expect("library")
    }

    fn angles(a: Quat, b: Quat) -> f32 {
        let v = (a * b.conjugate()).xyz().length().min(1.0);
        2.0 * v.asin()
    }

    #[test]
    fn default_signals_are_idle() {
        let lib = test_lib();
        let mut sm = AnimationStateMachine::new(&lib);
        assert_eq!(sm.state(), AnimState::Idle);
        assert_eq!(sm.clip_state(), AnimState::Idle);
        assert_eq!(sm.clip(&lib).name, "norm_idle_0");
        let sig = AnimSignals::default();
        assert_eq!(sig.target_state(), AnimState::Idle);
        for _ in 0..30 {
            assert!(sm.update(&lib, &sig, 1.0 / 60.0).is_none());
        }
        assert_eq!(sm.transitions(), 0);
        assert!(!sm.is_fading());
        assert!(sm.events().is_empty());
        assert!(sm.time() > 0.4);
    }

    #[test]
    fn speed_selects_walk_and_run() {
        let lib = test_lib();
        let mut sm = AnimationStateMachine::new(&lib);
        assert_eq!(AnimSignals::moving(0.1).target_state(), AnimState::Idle);
        assert_eq!(AnimSignals::moving(1.0).target_state(), AnimState::Walk);
        assert_eq!(AnimSignals::moving(3.5).target_state(), AnimState::Run);
        let tr = sm.update(&lib, &AnimSignals::moving(1.0), 1.0 / 60.0).expect("walk");
        assert_eq!((tr.from, tr.to), (AnimState::Idle, AnimState::Walk));
        assert_eq!(sm.clip(&lib).name, "norm_walk_fwd_0");
        let tr = sm.update(&lib, &AnimSignals::moving(3.5), 1.0 / 60.0).expect("run");
        assert_eq!((tr.from, tr.to), (AnimState::Walk, AnimState::Run));
        assert_eq!(sm.clip(&lib).name, "norm_run_fwd_0");
        let tr = sm.update(&lib, &AnimSignals::idle(), 1.0 / 60.0).expect("idle");
        assert_eq!(tr.to, AnimState::Idle);
        assert_eq!(sm.transitions(), 3);
    }

    #[test]
    fn priority_death_beats_everything() {
        let lib = test_lib();
        let sig = AnimSignals {
            speed: 3.5,
            grounded: false,
            crouched: true,
            aiming: true,
            firing: true,
            reloading: true,
            hit_recent: true,
            dead: true,
            ..Default::default()
        };
        assert_eq!(sig.target_state(), AnimState::Death);
        let mut sm = AnimationStateMachine::new(&lib);
        sm.update(&lib, &AnimSignals::moving(3.5), 1.0 / 60.0);
        let tr = sm.update(&lib, &sig, 1.0 / 60.0).expect("death");
        assert_eq!(tr.to, AnimState::Death);
        assert_eq!(sm.clip(&lib).name, "norm_death_0");
        // Death sticks while the signals stay dead.
        for _ in 0..10 {
            assert!(sm.update(&lib, &sig, 1.0 / 60.0).is_none());
        }
        assert_eq!(sm.state(), AnimState::Death);
    }

    #[test]
    fn priority_jump_beats_hit_and_fire() {
        let sig = AnimSignals {
            grounded: false,
            hit_recent: true,
            firing: true,
            aiming: true,
            speed: 1.0,
            ..Default::default()
        };
        assert_eq!(sig.target_state(), AnimState::Jump);
        let grounded = AnimSignals {
            grounded: true,
            ..sig
        };
        assert_eq!(grounded.target_state(), AnimState::Hit);
        let lib = test_lib();
        let mut sm = AnimationStateMachine::new(&lib);
        let tr = sm.update(&lib, &sig, 1.0 / 60.0).expect("jump");
        assert_eq!(tr.to, AnimState::Jump);
        assert_eq!(sm.clip(&lib).name, "norm_jump_idle");
    }

    #[test]
    fn priority_hit_beats_fire_and_reload() {
        let hit = AnimSignals {
            hit_recent: true,
            firing: true,
            reloading: true,
            aiming: true,
            speed: 2.5,
            ..Default::default()
        };
        assert_eq!(hit.target_state(), AnimState::Hit);
        let fire = AnimSignals {
            hit_recent: false,
            ..hit
        };
        assert_eq!(fire.target_state(), AnimState::Fire);
        let reload = AnimSignals {
            firing: false,
            ..fire
        };
        assert_eq!(reload.target_state(), AnimState::Reload);
        let crouch = AnimSignals {
            reloading: false,
            crouched: true,
            ..reload
        };
        assert_eq!(crouch.target_state(), AnimState::Crouch);
    }

    #[test]
    fn aim_states_while_moving_and_standing() {
        let walk_aim = AnimSignals {
            aiming: true,
            speed: 1.0,
            ..Default::default()
        };
        assert_eq!(walk_aim.target_state(), AnimState::WalkAim);
        let run_aim = AnimSignals {
            aiming: true,
            speed: 3.0,
            ..Default::default()
        };
        assert_eq!(run_aim.target_state(), AnimState::RunAim);
        let stand_aim = AnimSignals {
            aiming: true,
            ..Default::default()
        };
        assert_eq!(stand_aim.target_state(), AnimState::WalkAim);
        let lib = test_lib();
        let mut sm = AnimationStateMachine::new(&lib);
        let tr = sm.update(&lib, &walk_aim, 1.0 / 60.0).expect("walk aim");
        assert_eq!(tr.to, AnimState::WalkAim);
        assert_eq!(sm.clip(&lib).name, "norm_torso_0_aim_0");
        let tr = sm.update(&lib, &run_aim, 1.0 / 60.0).expect("run aim");
        assert_eq!(tr.to, AnimState::RunAim);
        assert_eq!(sm.clip(&lib).name, "norm_torso_1_aim_0");
        let tr = sm.update(&lib, &stand_aim, 1.0 / 60.0).expect("stand aim");
        assert_eq!(tr.to, AnimState::WalkAim);
    }

    #[test]
    fn crouch_falls_back_to_idle_clip() {
        let lib = test_lib();
        assert!(lib.is_fallback(AnimState::Crouch));
        assert_eq!(lib.clip_state(AnimState::Crouch), AnimState::Idle);
        assert_eq!(lib.clip(AnimState::Crouch).name, "norm_idle_0");
        assert_eq!(lib.fallback_states(), &[AnimState::Crouch]);
        let summary = lib.summary_line();
        assert!(summary.contains("npc anim: 11 clips"), "{summary}");
        assert!(summary.contains("crouch->idle"), "{summary}");
        assert!(summary.contains("fallback for 1 state(s)"), "{summary}");

        let mut sm = AnimationStateMachine::new(&lib);
        let sig = AnimSignals {
            crouched: true,
            ..Default::default()
        };
        let tr = sm.update(&lib, &sig, 1.0 / 60.0).expect("crouch");
        assert_eq!(tr.to, AnimState::Crouch);
        assert_eq!(tr.clip_to, AnimState::Idle);
        assert_eq!(sm.state(), AnimState::Crouch);
        assert_eq!(sm.clip_state(), AnimState::Idle);
        assert_eq!(sm.clip(&lib).name, "norm_idle_0");
        // Same clip before and after: no cross-fade is needed.
        assert!(!sm.is_fading());
        assert_eq!(tr.fade_time, 0.0);
    }

    #[test]
    fn fade_blends_then_reaches_target_clip() {
        let skel = skeleton();
        let lib = test_lib();
        let mut sm = AnimationStateMachine::new(&lib);
        sm.set_fade_time(0.2);
        sm.seek(&lib, 0.0);
        let mut scratch = PoseScratch::new();
        let mut pose = LocalPose::bind(&skel);
        let idle_pose = sample_clip(&skel, lib.clip(AnimState::Idle), 0.0);

        let tr = sm
            .update(&lib, &AnimSignals::moving(3.5), 0.05)
            .expect("run transition");
        assert_eq!(tr.to, AnimState::Run);
        assert!((tr.fade_time - 0.2).abs() < 1e-6);
        assert!(sm.is_fading());
        assert!((sm.fade_progress() - 0.25).abs() < 1e-4, "{}", sm.fade_progress());
        let w = sm.fade_weight();
        assert!(w > 0.0 && w < 1.0, "weight {w}");

        // Mid-fade: the pose is a blend, different from both clip endpoints.
        sm.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
        let mid = pose.bone(1).unwrap().rotation;
        let run_now = sample_clip(&skel, lib.clip(AnimState::Run), sm.time());
        let run_rot = run_now.bone(1).unwrap().rotation;
        let idle_rot = idle_pose.bone(1).unwrap().rotation;
        let d_idle = angles(mid, idle_rot);
        let d_run = angles(mid, run_rot);
        assert!(d_idle > 1e-3 && d_run > 1e-3, "mid idle {d_idle} run {d_run}");
        // Expected: slerp(idle -> run, weight).
        let expected = idle_rot.slerp(run_rot, w);
        assert!(angles(mid, expected) < 1e-4, "blend {mid:?} vs {expected:?}");

        // After the fade duration the pose equals the pure target clip.
        sm.update(&lib, &AnimSignals::moving(3.5), 0.2);
        assert!(!sm.is_fading());
        assert_eq!(sm.fade_weight(), 1.0);
        sm.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
        let target = sample_clip(&skel, lib.clip(AnimState::Run), sm.time());
        for (a, b) in pose.bones.iter().zip(target.bones.iter()) {
            assert!(angles(a.rotation, b.rotation) < 1e-5);
            assert!((a.translation - b.translation).length() < 1e-5);
        }
        // The batch view stops fading too.
        let anim = sm.actor_anim(&lib, &skel);
        assert!(anim.fade_clip.is_none());
        assert_eq!(anim.fade, 0.0);
    }

    #[test]
    fn events_shot_and_reload_done_and_death_done() {
        let lib = test_lib();
        let skel = skeleton();
        let mut scratch = PoseScratch::new();
        let mut out: Vec<Mat4> = Vec::new();
        let dt = 1.0 / 60.0;

        // --- Fire: Shot on entry, no repeat while holding Fire.
        let mut sm = AnimationStateMachine::new(&lib);
        let fire = AnimSignals {
            firing: true,
            aiming: true,
            ..Default::default()
        };
        sm.update(&lib, &fire, dt);
        assert_eq!(sm.state(), AnimState::Fire);
        assert_eq!(sm.events(), &[AnimEvent::Shot]);
        let mut shots = 1;
        for _ in 0..20 {
            sm.update(&lib, &fire, dt);
            shots += sm.events().iter().filter(|e| **e == AnimEvent::Shot).count();
        }
        assert_eq!(shots, 1, "Shot must fire once per Fire entry");
        // Firing ends -> back to Idle; re-entering Fire fires Shot again.
        sm.update(&lib, &AnimSignals::idle(), dt);
        assert_eq!(sm.state(), AnimState::Idle);
        sm.update(&lib, &fire, dt);
        assert_eq!(sm.events(), &[AnimEvent::Shot]);

        // --- Reload: ReloadDone exactly once at the clip end.
        let reload = AnimSignals {
            reloading: true,
            ..Default::default()
        };
        let mut done_frames = Vec::new();
        let mut other: Vec<AnimEvent> = Vec::new();
        for frame in 0..120 {
            sm.update(&lib, &reload, dt);
            for e in sm.events() {
                match e {
                    AnimEvent::ReloadDone => done_frames.push(frame),
                    other_e => other.push(*other_e),
                }
            }
        }
        assert_eq!(sm.state(), AnimState::Reload);
        assert_eq!(done_frames.len(), 1, "ReloadDone emitted once: {done_frames:?}");
        // Reload clip: 30 frames = 1 s, last key at 29/30 s -> ~58 updates.
        assert_eq!(done_frames[0], 57, "ReloadDone frame");
        assert!(!other.contains(&AnimEvent::ReloadDone));
        // Sample still works on the clamped one-shot clip.
        sm.sample_skinning(&lib, &skel, &mut scratch, &mut out);
        assert_eq!(out.len(), skel.bone_count());
        assert!(out.iter().all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));

        // --- Death: DeathDone exactly once at the clip end.
        let dead = AnimSignals {
            dead: true,
            ..Default::default()
        };
        let mut death_done = 0usize;
        for _ in 0..120 {
            sm.update(&lib, &dead, dt);
            death_done += sm
                .events()
                .iter()
                .filter(|e| **e == AnimEvent::DeathDone)
                .count();
        }
        assert_eq!(sm.state(), AnimState::Death);
        assert_eq!(death_done, 1, "DeathDone emitted once");
    }

    #[test]
    fn footstep_events_follow_walk_timeline() {
        let lib = test_lib();
        let skel = skeleton();
        let mut sm = AnimationStateMachine::new(&lib);
        let walk = AnimSignals::moving(1.0);
        let dt = 1.0 / 60.0;
        let mut steps: Vec<f32> = Vec::new();
        // Walk clip: 30 frames = 1 s. Run one full cycle.
        let mut t = 0.0f32;
        for _ in 0..60 {
            sm.update(&lib, &walk, dt);
            t += dt;
            for e in sm.events() {
                if *e == AnimEvent::Footstep {
                    steps.push(t);
                }
            }
        }
        assert_eq!(sm.state(), AnimState::Walk);
        assert_eq!(steps.len(), 2, "two footsteps per cycle: {steps:?}");
        assert!((steps[0] - 0.2).abs() < 0.02, "first step at {:.3}", steps[0]);
        assert!((steps[1] - 0.7).abs() < 0.02, "second step at {:.3}", steps[1]);
        // Idle emits no footsteps.
        sm.update(&lib, &AnimSignals::idle(), dt);
        for _ in 0..120 {
            sm.update(&lib, &AnimSignals::idle(), dt);
            assert!(sm.events().iter().all(|e| *e != AnimEvent::Footstep));
        }
        // Jump is not a move state either.
        let air = AnimSignals {
            grounded: false,
            ..Default::default()
        };
        for _ in 0..60 {
            sm.update(&lib, &air, dt);
            assert!(sm.events().iter().all(|e| *e != AnimEvent::Footstep));
        }
        let _ = skel;
    }

    #[test]
    fn one_shot_fire_holds_last_frame() {
        let lib = test_lib();
        let skel = skeleton();
        let mut sm = AnimationStateMachine::new(&lib);
        let fire = AnimSignals {
            firing: true,
            ..Default::default()
        };
        for _ in 0..60 {
            sm.update(&lib, &fire, 1.0 / 60.0);
        }
        assert_eq!(sm.state(), AnimState::Fire);
        let clip = lib.clip(AnimState::Fire);
        let hold_end = clip.duration - 1.0 / SAMPLE_FPS;
        assert!((sm.time() - hold_end).abs() < 1e-5, "time {} vs {hold_end}", sm.time());
        // Two samples an update apart are identical (last key is held).
        let mut scratch = PoseScratch::new();
        let mut a = LocalPose::bind(&skel);
        let mut b = LocalPose::bind(&skel);
        sm.sample_pose_into(&lib, &skel, &mut scratch, &mut a);
        sm.update(&lib, &fire, 1.0 / 60.0);
        assert!((sm.time() - hold_end).abs() < 1e-5);
        sm.sample_pose_into(&lib, &skel, &mut scratch, &mut b);
        for (x, y) in a.bones.iter().zip(b.bones.iter()) {
            assert!(angles(x.rotation, y.rotation) < 1e-6);
            assert!((x.translation - y.translation).length() < 1e-6);
        }
        // The held pose is the last key of the clip.
        let last = sample_clip(&skel, clip, hold_end);
        for (x, y) in a.bones.iter().zip(last.bones.iter()) {
            assert!(angles(x.rotation, y.rotation) < 1e-5);
        }
    }

    #[test]
    fn missing_clips_fall_back_without_panic() {
        let skel = skeleton();
        let idle = spin_clip("norm_idle_0", 30, 0.0);
        let lib = AnimLibrary::from_clips(vec![idle], &AnimClipSet::DEFAULT).expect("library");
        assert_eq!(lib.len(), 1);
        assert!(!lib.is_fallback(AnimState::Idle));
        for state in AnimState::ALL.iter().skip(1) {
            assert!(lib.is_fallback(*state), "{state:?} must be a fallback");
            assert_eq!(lib.clip_name(*state), "norm_idle_0");
            assert_eq!(lib.clip_state(*state), AnimState::Idle);
        }
        assert_eq!(lib.fallback_states().len(), AnimState::COUNT - 1);
        let summary = lib.summary_line();
        assert!(summary.contains("fallback for 11 state(s)"), "{summary}");

        // Driving through every signal combination never panics and always
        // reports the requested state (the clip stays the idle fallback).
        let mut sm = AnimationStateMachine::new(&lib);
        let mut scratch = PoseScratch::new();
        let mut skin: Vec<Mat4> = Vec::new();
        let mut pose = LocalPose::bind(&skel);
        let scripts = [
            AnimSignals {
                dead: true,
                ..Default::default()
            },
            AnimSignals {
                grounded: false,
                ..Default::default()
            },
            AnimSignals {
                hit_recent: true,
                ..Default::default()
            },
            AnimSignals {
                firing: true,
                ..Default::default()
            },
            AnimSignals {
                reloading: true,
                ..Default::default()
            },
            AnimSignals {
                crouched: true,
                ..Default::default()
            },
            AnimSignals::moving(3.0),
            AnimSignals::moving(1.0),
            AnimSignals::idle(),
        ];
        for sig in scripts {
            let tr = sm.update(&lib, &sig, 1.0 / 60.0);
            assert_eq!(sm.state(), sig.target_state());
            assert_eq!(sm.clip_state(), AnimState::Idle);
            assert_eq!(sm.clip(&lib).name, "norm_idle_0");
            if tr.is_some() {
                assert!(!sm.is_fading());
            }
            sm.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
            sm.sample_skinning(&lib, &skel, &mut scratch, &mut skin);
            assert!(pose
                .bones
                .iter()
                .all(|b| b.rotation.is_finite() && b.translation.is_finite()));
            assert!(skin
                .iter()
                .all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
        }
        // No clips at all is an error, not a panic.
        assert!(matches!(
            AnimLibrary::from_clips(Vec::new(), &AnimClipSet::DEFAULT),
            Err(AnimError::NoClips)
        ));
    }

    #[test]
    fn fallback_chain_is_transitive() {
        // Only idle + walk available: Run -> Walk (resolves to walk clip),
        // WalkAim -> Walk, Fire -> WalkAim -> Walk, Death -> Idle.
        let clips = vec![
            spin_clip("norm_idle_0", 30, 0.0),
            spin_clip("norm_walk_fwd_0", 30, 0.5),
        ];
        let lib = AnimLibrary::from_clips(clips, &AnimClipSet::DEFAULT).expect("library");
        assert_eq!(lib.clip_state(AnimState::Run), AnimState::Walk);
        assert_eq!(lib.clip_name(AnimState::Run), "norm_walk_fwd_0");
        assert_eq!(lib.clip_state(AnimState::WalkAim), AnimState::Walk);
        assert_eq!(lib.clip_state(AnimState::RunAim), AnimState::Walk);
        assert_eq!(lib.clip_state(AnimState::Fire), AnimState::Walk);
        assert_eq!(lib.clip_state(AnimState::Reload), AnimState::Walk);
        assert_eq!(lib.clip_state(AnimState::Crouch), AnimState::Idle);
        assert_eq!(lib.clip_name(AnimState::Crouch), "norm_idle_0");
        assert_eq!(lib.clip_state(AnimState::Death), AnimState::Idle);
        assert_eq!(lib.clip_name(AnimState::Jump), "norm_idle_0");
        assert!(lib.is_fallback(AnimState::Run));
        assert!(!lib.is_fallback(AnimState::Walk));
        assert!(!lib.is_fallback(AnimState::Idle));
        // A state whose candidate is missing but whose fallback exists keeps
        // the fallback's clip state (not Idle).
        let only_run = AnimLibrary::from_clips(
            vec![spin_clip("norm_idle_0", 30, 0.0), spin_clip("norm_run_fwd_0", 30, 0.5)],
            &AnimClipSet::DEFAULT,
        )
        .expect("library");
        assert_eq!(only_run.clip_name(AnimState::Run), "norm_run_fwd_0");
        assert_eq!(only_run.clip_state(AnimState::RunAim), AnimState::Run);
        assert_eq!(only_run.clip_name(AnimState::RunAim), "norm_run_fwd_0");
    }

    #[test]
    fn deterministic_replay() {
        let skel = skeleton();
        let lib = test_lib();
        let dt = 1.0 / 60.0;
        let mut a = AnimationStateMachine::new(&lib);
        let mut b = AnimationStateMachine::new(&lib);
        let mut scratch_a = PoseScratch::new();
        let mut scratch_b = PoseScratch::new();
        let mut skin_a: Vec<Mat4> = Vec::new();
        let mut skin_b: Vec<Mat4> = Vec::new();
        let mut seen_states: Vec<AnimState> = Vec::new();
        for frame in 0..200u32 {
            let phase = (frame % 130) as u32;
            let base = match phase {
                0..=20 => AnimSignals::idle(),
                21..=45 => AnimSignals::moving(1.0),
                46..=65 => AnimSignals::moving(3.5),
                66..=72 => AnimSignals {
                    speed: 1.0,
                    aiming: true,
                    ..Default::default()
                },
                73..=78 => AnimSignals {
                    aiming: true,
                    firing: true,
                    ..Default::default()
                },
                79..=84 => AnimSignals {
                    aiming: true,
                    reloading: true,
                    ..Default::default()
                },
                85..=90 => AnimSignals {
                    speed: 3.0,
                    hit_recent: true,
                    ..Default::default()
                },
                91..=96 => AnimSignals {
                    grounded: false,
                    ..Default::default()
                },
                97..=101 => AnimSignals {
                    speed: 3.5,
                    aiming: true,
                    ..Default::default()
                },
                102..=106 => AnimSignals {
                    crouched: true,
                    ..Default::default()
                },
                _ => AnimSignals::moving(3.5),
            };
            let sig = if frame >= 160 {
                AnimSignals {
                    dead: true,
                    ..Default::default()
                }
            } else {
                base
            };
            let ta = a.update(&lib, &sig, dt);
            let tb = b.update(&lib, &sig, dt);
            assert_eq!(ta, tb);
            assert_eq!(a.state(), b.state());
            assert_eq!(a.clip_state(), b.clip_state());
            assert_eq!(a.time().to_bits(), b.time().to_bits());
            assert_eq!(a.fade_weight().to_bits(), b.fade_weight().to_bits());
            assert_eq!(a.events(), b.events());
            if let Some(tr) = ta {
                seen_states.push(tr.to);
            }
            a.sample_skinning(&lib, &skel, &mut scratch_a, &mut skin_a);
            b.sample_skinning(&lib, &skel, &mut scratch_b, &mut skin_b);
            assert_eq!(skin_a, skin_b, "frame {frame}");
        }
        // The script visits the main states.
        for state in [
            AnimState::Idle,
            AnimState::Walk,
            AnimState::Run,
            AnimState::WalkAim,
            AnimState::Fire,
            AnimState::Reload,
            AnimState::Hit,
            AnimState::Death,
        ] {
            assert!(seen_states.contains(&state), "state {state:?} never visited: {seen_states:?}");
        }
    }

    #[test]
    fn fall_uses_jump_when_the_descent_clip_is_missing() {
        let clips = vec![
            spin_clip("norm_idle_0", 12, 0.0),
            spin_clip("norm_jump_idle", 12, 2.5),
        ];
        let lib = AnimLibrary::from_clips(clips, &AnimClipSet::DEFAULT).unwrap();
        let signals = AnimSignals {
            grounded: false,
            falling: true,
            ..Default::default()
        };
        let mut sm = AnimationStateMachine::new(&lib);
        sm.update(&lib, &signals, 1.0 / 60.0);
        assert_eq!(sm.state(), AnimState::Fall);
        assert_eq!(sm.clip_state(), AnimState::Jump);
        assert_eq!(sm.current_clip(&lib).name, "norm_jump_idle");
    }

    #[test]
    fn real_omf_library_smoke() {
        if !std::path::Path::new(REAL_ROOT).exists() {
            eprintln!("skip: {REAL_ROOT} is not present");
            return;
        }
        let root = gwe_assets::AssetRoot::open(REAL_ROOT).expect("asset root");
        let ogf_bytes = root
            .read("meshes/actors/stalker_hero/stalker_hero_1.ogf")
            .expect("hero ogf");
        let ogf = gwe_assets_xray::ogf::OgfFile::parse(&ogf_bytes).expect("parse ogf");
        let mut skel = Skeleton::from_ogf(&ogf).expect("skeleton");
        let omf_bytes = root
            .read("meshes/actors/stalker_animation.omf")
            .expect("omf");
        let omf = OmfFile::parse(&omf_bytes).expect("parse omf");
        if let Some(sp) = omf.smparams.as_ref() {
            skel.apply_smparams(sp);
        }
        let t = std::time::Instant::now();
        let lib = AnimLibrary::from_omf(&omf, &skel).expect("anim library");
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "real library: {} clips in {:.1} ms: {}",
            lib.len(),
            ms,
            lib.summary_line()
        );
        assert!(lib.len() >= 9, "clips: {}", lib.len());
        assert!(lib.motions_total() == 990, "motions {}", lib.motions_total());
        assert_eq!(lib.clip_name(AnimState::Idle), "norm_idle_0");
        assert_eq!(lib.clip_name(AnimState::Walk), "norm_walk_fwd_0");
        assert_eq!(lib.clip_name(AnimState::Run), "norm_run_fwd_0");
        assert_eq!(lib.clip_name(AnimState::Fall), "norm_jump_idle_");
        assert_ne!(lib.clip_name(AnimState::Fall), lib.clip_name(AnimState::Jump));
        assert!(lib.is_fallback(AnimState::Crouch));
        assert_eq!(lib.clip_state(AnimState::Crouch), AnimState::Idle);
        let summary = lib.summary_line();
        assert!(summary.starts_with("npc anim: "), "{summary}");

        // Drive the machine through the states on the real clips.
        let mut sm = AnimationStateMachine::new(&lib);
        let mut scratch = PoseScratch::new();
        let mut skin: Vec<Mat4> = Vec::new();
        let scripts = [
            AnimSignals::idle(),
            AnimSignals::moving(1.0),
            AnimSignals::moving(3.5),
            AnimSignals {
                speed: 1.0,
                aiming: true,
                ..Default::default()
            },
            AnimSignals {
                aiming: true,
                firing: true,
                ..Default::default()
            },
            AnimSignals {
                aiming: true,
                firing: true,
                reloading: true,
                ..Default::default()
            },
            AnimSignals {
                hit_recent: true,
                ..Default::default()
            },
            AnimSignals {
                grounded: false,
                ..Default::default()
            },
            AnimSignals {
                crouched: true,
                ..Default::default()
            },
            AnimSignals {
                dead: true,
                ..Default::default()
            },
        ];
        for sig in scripts {
            for _ in 0..12 {
                sm.update(&lib, &sig, 1.0 / 60.0);
                sm.sample_skinning(&lib, &skel, &mut scratch, &mut skin);
                assert_eq!(skin.len(), 47);
                assert!(skin
                    .iter()
                    .all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
            }
            assert_eq!(sm.state(), sig.target_state());
        }
    }

    #[test]
    fn stride_rate_maps_speed_to_reference_speed() {
        // Walk reference 1.1 m/s, run reference 3.0 m/s.
        assert!((stride_rate(AnimState::Walk, 1.1) - 1.0).abs() < 1e-6);
        assert!((stride_rate(AnimState::Run, 3.0) - 1.0).abs() < 1e-6);
        assert!((stride_rate(AnimState::Walk, 2.2) - 2.0).abs() < 1e-6);
        assert!((stride_rate(AnimState::Run, 1.5) - 0.5).abs() < 1e-6);
        assert!((stride_rate(AnimState::WalkAim, 1.1) - 1.0).abs() < 1e-6);
        assert!((stride_rate(AnimState::RunAim, 3.0) - 1.0).abs() < 1e-6);
        // Clamped to the accepted range.
        assert_eq!(stride_rate(AnimState::Walk, 0.0), MIN_STRIDE_RATE);
        assert_eq!(stride_rate(AnimState::Run, 20.0), MAX_STRIDE_RATE);
        // Never finite speed -> neutral rate.
        assert_eq!(stride_rate(AnimState::Run, f32::NAN), 1.0);
        // Non-locomotion states always play at real time.
        for st in [
            AnimState::Idle,
            AnimState::Fire,
            AnimState::Reload,
            AnimState::Hit,
            AnimState::Death,
            AnimState::Crouch,
            AnimState::Jump,
            AnimState::Fall,
        ] {
            assert_eq!(stride_rate(st, 3.0), 1.0, "state {st:?}");
            assert_eq!(stride_rate(st, 0.3), 1.0, "state {st:?}");
        }
        assert!(AnimState::Walk.is_locomotion() && AnimState::RunAim.is_locomotion());
        assert!(!AnimState::Idle.is_locomotion() && !AnimState::Fire.is_locomotion());
    }

    #[test]
    fn authoritative_gait_samples_cycle_without_restarting_fade() {
        let lib = test_lib();
        let mut sm = AnimationStateMachine::new(&lib);
        sm.update_with_step(&lib, &AnimSignals::moving(1.0), 0.05, 0.0);
        let fade = sm.fade_weight();
        assert!(fade > 0.0 && fade < 1.0);
        let duration = sm.current_clip(&lib).duration;
        sm.sync_gait_phase(&lib, 0.75);
        assert_eq!(sm.time(), 0.75 * duration);
        assert_eq!(sm.fade_weight(), fade);
        assert!(!sm.events().contains(&AnimEvent::Footstep));

        sm.reset(&lib, AnimState::Death);
        sm.update_state(&lib, AnimState::Death, 0.05, 1.0);
        let death_time = sm.time();
        sm.sync_gait_phase(&lib, 0.75);
        assert_eq!(sm.time(), death_time);
    }

    #[test]
    fn stride_rate_scales_locomotion_phase() {
        let lib = test_lib();
        // Walk clip: 30 keys = 1.0 s.
        let walk = AnimSignals::moving(1.0);
        let mut sm = AnimationStateMachine::new(&lib);
        sm.reset(&lib, AnimState::Walk);
        assert_eq!(sm.rate(), 1.0);
        sm.set_rate(2.0);
        assert_eq!(sm.rate(), 2.0);
        // 0.1 s of real time at rate 2.0 -> 0.2 s of clip time.
        assert!(sm.update(&lib, &walk, 0.1).is_none());
        assert!((sm.time() - 0.2).abs() < 1e-5, "time {}", sm.time());
        // update_with_rate stores the rate and scales the same way.
        let mut sm2 = AnimationStateMachine::new(&lib);
        sm2.reset(&lib, AnimState::Walk);
        sm2.update_with_rate(&lib, &walk, 0.1, 0.5);
        assert_eq!(sm2.rate(), 0.5);
        assert!((sm2.time() - 0.05).abs() < 1e-5, "time {}", sm2.time());
        // The run clip (30 keys in the test library) follows the same rule.
        let run = AnimSignals::moving(3.5);
        let mut sm3 = AnimationStateMachine::new(&lib);
        sm3.reset(&lib, AnimState::Run);
        sm3.update_with_rate(&lib, &run, 0.1, 1.5);
        assert!((sm3.time() - 0.15).abs() < 1e-5, "time {}", sm3.time());
        // A locomotion state that fell back to a foreign clip keeps real time.
        let idle_only = AnimLibrary::from_clips(
            vec![spin_clip("norm_idle_0", 30, 0.0)],
            &AnimClipSet::DEFAULT,
        )
        .expect("library");
        let mut fallback = AnimationStateMachine::new(&idle_only);
        fallback.reset(&idle_only, AnimState::Run);
        fallback.update_with_rate(&idle_only, &run, 0.1, 2.5);
        assert!(
            (fallback.time() - 0.1).abs() < 1e-5,
            "fallback clip must play at real time: {}",
            fallback.time()
        );
    }

    #[test]
    fn stride_rate_ignores_oneshots_and_idle() {
        let lib = test_lib();
        let dt = 0.1;
        // Fire: one-shot 10-key clip (0.3 s); 0.1 s of clip time at rate 0.5.
        let fire = AnimSignals {
            firing: true,
            ..Default::default()
        };
        let mut sm = AnimationStateMachine::new(&lib);
        sm.reset(&lib, AnimState::Fire);
        sm.update_with_rate(&lib, &fire, dt, 0.5);
        assert_eq!(sm.state(), AnimState::Fire);
        assert!((sm.time() - dt).abs() < 1e-5, "fire time {}", sm.time());
        // Hit: one-shot 12-key clip; a 3.0 rate must not accelerate it.
        let hit = AnimSignals {
            hit_recent: true,
            ..Default::default()
        };
        let mut sh = AnimationStateMachine::new(&lib);
        sh.reset(&lib, AnimState::Hit);
        sh.update_with_rate(&lib, &hit, dt, 3.0);
        assert!((sh.time() - dt).abs() < 1e-5, "hit time {}", sh.time());
        // Death: the clip still reaches its end at real time with a high rate.
        let dead = AnimSignals {
            dead: true,
            ..Default::default()
        };
        let mut sd = AnimationStateMachine::new(&lib);
        let mut death_done_frame = None;
        for frame in 0..200 {
            sd.update_with_rate(&lib, &dead, 1.0 / 60.0, 3.0);
            if sd.events().contains(&AnimEvent::DeathDone) && death_done_frame.is_none() {
                death_done_frame = Some(frame);
            }
        }
        // 24 keys = 0.8 s, hold end at 0.8 - 1/30 s -> ~46 updates at 60 Hz.
        assert_eq!(death_done_frame, Some(45), "DeathDone frame");
        assert_eq!(sd.events(), &[] as &[AnimEvent]);
        // Reload: ReloadDone timing is unchanged by the stride rate.
        let reload = AnimSignals {
            reloading: true,
            ..Default::default()
        };
        let mut sr = AnimationStateMachine::new(&lib);
        sr.reset(&lib, AnimState::Reload);
        let mut done_frame = None;
        for frame in 0..120 {
            sr.update_with_rate(&lib, &reload, 1.0 / 60.0, 2.0);
            if sr.events().contains(&AnimEvent::ReloadDone) && done_frame.is_none() {
                done_frame = Some(frame);
            }
        }
        assert_eq!(done_frame, Some(57), "ReloadDone frame");
        // Idle: looping clip but not locomotion -> real time.
        let mut si = AnimationStateMachine::new(&lib);
        si.reset(&lib, AnimState::Idle);
        si.update_with_rate(&lib, &AnimSignals::idle(), dt, 2.5);
        assert!((si.time() - dt).abs() < 1e-5, "idle time {}", si.time());
        // set_rate clamps and sanitizes.
        let mut sc = AnimationStateMachine::new(&lib);
        sc.set_rate(99.0);
        assert_eq!(sc.rate(), MAX_STRIDE_RATE);
        sc.set_rate(-1.0);
        assert_eq!(sc.rate(), MIN_STRIDE_RATE);
        sc.set_rate(f32::INFINITY);
        assert_eq!(sc.rate(), 1.0);
    }
}
