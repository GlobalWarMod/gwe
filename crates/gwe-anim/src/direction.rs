//! Directional locomotion clips and selection (plan 57/L5).
//!
//! The motion set already contains eight in-place directional cycles:
//! `norm_walk_fwd_0`, `norm_walk_ls_0`, `norm_walk_rs_0`,
//! `norm_walk_back_0` and the matching `norm_run_*_0` set. This module keeps
//! the table of those clips, a direction selector with switching hysteresis
//! over the local velocity components, and a key-based sign check that
//! verifies a clip really moves in the direction its slot claims (measured
//! from the stance foot slide during the foot marks).
//!
//! Convention of the local motion frame: `+Z` is forward, `+X` is right
//! (`ls` = strafe to the left = travel `-X`, `rs` = strafe to the right =
//! travel `+X`, `back` = travel `-Z`). During stance the planted foot slides
//! opposite to the travel direction in the in-place clip.

use glam::{Mat4, Vec3};

use crate::clip::AnimationClip;
use crate::pose::{compute_global_matrices, sample_clip_with, TimeWrap};
use crate::skeleton::Skeleton;

/// Gait family of a directional cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LocomotionGait {
    /// Walking cycles (`norm_walk_*`).
    Walk,
    /// Running cycles (`norm_run_*`).
    Run,
}

impl LocomotionGait {
    /// Both gaits in table order.
    pub const ALL: [LocomotionGait; 2] = [LocomotionGait::Walk, LocomotionGait::Run];

    /// Dense index (`Walk` = 0, `Run` = 1).
    pub const fn index(self) -> usize {
        match self {
            LocomotionGait::Walk => 0,
            LocomotionGait::Run => 1,
        }
    }

    /// Name prefix used by the motion files (`norm_walk` / `norm_run`).
    pub const fn prefix(self) -> &'static str {
        match self {
            LocomotionGait::Walk => "norm_walk",
            LocomotionGait::Run => "norm_run",
        }
    }
}

/// Travel direction of a directional locomotion cycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LocomotionDirection {
    /// Forward travel (`fwd`, local `+Z`).
    Forward,
    /// Backward travel (`back`, local `-Z`).
    Backward,
    /// Strafe to the left (`ls`, local `-X`).
    Left,
    /// Strafe to the right (`rs`, local `+X`).
    Right,
}

impl LocomotionDirection {
    /// All directions in table order (`fwd`, `ls`, `rs`, `back`).
    pub const ALL: [LocomotionDirection; 4] = [
        LocomotionDirection::Forward,
        LocomotionDirection::Left,
        LocomotionDirection::Right,
        LocomotionDirection::Backward,
    ];

    /// Dense index inside the clips of one gait.
    pub const fn index(self) -> usize {
        match self {
            LocomotionDirection::Forward => 0,
            LocomotionDirection::Left => 1,
            LocomotionDirection::Right => 2,
            LocomotionDirection::Backward => 3,
        }
    }

    /// Suffix of the motion name (`fwd`, `ls`, `rs`, `back`).
    pub const fn suffix(self) -> &'static str {
        match self {
            LocomotionDirection::Forward => "fwd",
            LocomotionDirection::Left => "ls",
            LocomotionDirection::Right => "rs",
            LocomotionDirection::Backward => "back",
        }
    }

    /// Travel axis in the local motion frame `(x right, z forward)`, unit
    /// length.
    pub const fn travel_axis(self) -> (f32, f32) {
        match self {
            LocomotionDirection::Forward => (0.0, 1.0),
            LocomotionDirection::Backward => (0.0, -1.0),
            LocomotionDirection::Left => (-1.0, 0.0),
            LocomotionDirection::Right => (1.0, 0.0),
        }
    }

    /// Signed velocity component along this direction.
    pub fn signed_speed(self, forward: f32, right: f32) -> f32 {
        let f = if forward.is_finite() { forward } else { 0.0 };
        let r = if right.is_finite() { right } else { 0.0 };
        match self {
            LocomotionDirection::Forward => f,
            LocomotionDirection::Backward => -f,
            LocomotionDirection::Left => -r,
            LocomotionDirection::Right => r,
        }
    }

    /// Direction of the dominant local velocity component (no hysteresis);
    /// `None` when both components are zero or non-finite.
    pub fn from_local_velocity(forward: f32, right: f32) -> Option<Self> {
        let f = if forward.is_finite() { forward } else { 0.0 };
        let r = if right.is_finite() { right } else { 0.0 };
        let af = f.abs();
        let ar = r.abs();
        if af.max(ar) <= 0.0 {
            return None;
        }
        if af >= ar {
            Some(if f > 0.0 {
                LocomotionDirection::Forward
            } else {
                LocomotionDirection::Backward
            })
        } else {
            Some(if r > 0.0 {
                LocomotionDirection::Right
            } else {
                LocomotionDirection::Left
            })
        }
    }
}

/// Table of directional cycle clip names per gait and direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectionalClipSet {
    names: [[&'static str; 4]; 2],
}

impl DirectionalClipSet {
    /// Default table of the `norm_{walk,run}_{fwd,ls,rs,back}_0` motions of
    /// `stalker_animation.omf` (order: `fwd`, `ls`, `rs`, `back`).
    pub const DEFAULT: Self = Self {
        names: [
            [
                "norm_walk_fwd_0",
                "norm_walk_ls_0",
                "norm_walk_rs_0",
                "norm_walk_back_0",
            ],
            [
                "norm_run_fwd_0",
                "norm_run_ls_0",
                "norm_run_rs_0",
                "norm_run_back_0",
            ],
        ],
    };

    /// Clip name of `gait` moving in `direction`.
    pub fn candidate(&self, gait: LocomotionGait, direction: LocomotionDirection) -> &'static str {
        self.names[gait.index()][direction.index()]
    }

    /// All four clip names of `gait` in [`LocomotionDirection::ALL`] order.
    pub fn candidates(&self, gait: LocomotionGait) -> [&'static str; 4] {
        self.names[gait.index()]
    }

    /// Clip name for `forward`/`right` local velocity without hysteresis.
    pub fn name_for_velocity(
        &self,
        gait: LocomotionGait,
        forward: f32,
        right: f32,
    ) -> Option<&'static str> {
        LocomotionDirection::from_local_velocity(forward, right)
            .map(|d| self.candidate(gait, d))
    }
}

impl Default for DirectionalClipSet {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Direction selector with switching hysteresis over the local velocity
/// components `(forward, right)` in m/s.
///
/// Entering a direction from rest needs `enter` m/s on the dominant axis;
/// while a direction is active it is kept until its signed speed drops below
/// `exit` and another axis reaches at least `exit`, or until the competing
/// axis reaches `enter` and exceeds the current axis.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DirectionSelector {
    enter: f32,
    exit: f32,
    current: Option<LocomotionDirection>,
}

impl DirectionSelector {
    /// Default enter threshold (m/s).
    pub const DEFAULT_ENTER: f32 = 0.6;
    /// Default exit threshold (m/s).
    pub const DEFAULT_EXIT: f32 = 0.3;

    /// Selector with explicit thresholds; `exit` is clamped to
    /// `0..=enter`, non-finite values fall back to the defaults.
    pub fn new(enter: f32, exit: f32) -> Self {
        let enter = if enter.is_finite() && enter > 0.0 {
            enter
        } else {
            Self::DEFAULT_ENTER
        };
        let exit = if exit.is_finite() && exit >= 0.0 {
            exit.min(enter)
        } else {
            Self::DEFAULT_EXIT.min(enter)
        };
        Self {
            enter,
            exit,
            current: None,
        }
    }

    /// Current direction (`None` when the actor is not moving).
    pub fn current(&self) -> Option<LocomotionDirection> {
        self.current
    }

    /// Enter threshold (m/s).
    pub fn enter_threshold(&self) -> f32 {
        self.enter
    }

    /// Exit threshold (m/s).
    pub fn exit_threshold(&self) -> f32 {
        self.exit
    }

    /// Reset to no direction (teleport/respawn).
    pub fn reset(&mut self) {
        self.current = None;
    }

    /// Feed the local velocity `(forward, right)` in m/s and get the selected
    /// direction (`None` when stopped).
    pub fn update(&mut self, forward: f32, right: f32) -> Option<LocomotionDirection> {
        let f = if forward.is_finite() { forward } else { 0.0 };
        let r = if right.is_finite() { right } else { 0.0 };
        let candidate = LocomotionDirection::from_local_velocity(f, r);
        let Some(cand) = candidate else {
            self.current = None;
            return None;
        };
        let cand_mag = cand.signed_speed(f, r);
        let Some(cur) = self.current else {
            if cand_mag >= self.enter {
                self.current = Some(cand);
            }
            return self.current;
        };
        if cur == cand {
            self.current = Some(cur);
            return self.current;
        }
        let cur_mag = cur.signed_speed(f, r);
        let switch = if cur_mag < self.exit {
            cand_mag >= self.exit
        } else {
            cand_mag >= self.enter && cand_mag > cur_mag
        };
        if switch {
            self.current = Some(cand);
        }
        self.current
    }
}

impl Default for DirectionSelector {
    fn default() -> Self {
        Self::new(Self::DEFAULT_ENTER, Self::DEFAULT_EXIT)
    }
}

/// Travel measured from a clip's stance keys: the planted foot slides
/// opposite to the body travel, so the negated foot velocity averaged over
/// the foot-mark intervals is the implied body travel velocity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StanceTravel {
    /// Implied travel speed along local `+X` (m/s, right).
    pub velocity_x: f32,
    /// Implied travel speed along local `+Z` (m/s, forward).
    pub velocity_z: f32,
    /// Implied travel speed magnitude (m/s).
    pub speed: f32,
    /// Stance intervals sampled.
    pub intervals: usize,
}

impl StanceTravel {
    /// Direction of the measured travel (dominant axis), `None` when the
    /// displacement is negligible.
    pub fn direction(&self) -> Option<LocomotionDirection> {
        let ax = self.velocity_x.abs();
        let az = self.velocity_z.abs();
        if ax.max(az) <= 1e-4 {
            return None;
        }
        if az >= ax {
            Some(if self.velocity_z > 0.0 {
                LocomotionDirection::Forward
            } else {
                LocomotionDirection::Backward
            })
        } else {
            Some(if self.velocity_x > 0.0 {
                LocomotionDirection::Right
            } else {
                LocomotionDirection::Left
            })
        }
    }

    /// `true` when the measured direction equals `expected`.
    pub fn agrees_with(&self, expected: LocomotionDirection) -> bool {
        self.direction() == Some(expected)
    }
}

/// Per-clip result of [`check_directional_clips`].
#[derive(Clone, Debug, PartialEq)]
pub struct DirectionCheck {
    /// Clip name from the table.
    pub name: String,
    /// Gait of the slot.
    pub gait: LocomotionGait,
    /// Direction claimed by the table slot.
    pub expected: LocomotionDirection,
    /// Direction measured from the stance keys (`None` when not measurable).
    pub measured: Option<LocomotionDirection>,
    /// Measured travel speed (m/s).
    pub speed: f32,
    /// `true` when the measured direction agrees with the slot.
    pub ok: bool,
}

/// Finds the foot bone matching a mark side (`left` / `right`): prefers a
/// `toe` bone of that side, otherwise a `foot` bone.
fn foot_bone(skeleton: &Skeleton, side: &str) -> Option<usize> {
    let tag = if side == "left" { "l_" } else { "r_" };
    skeleton
        .bones()
        .iter()
        .position(|b| b.name.contains(tag) && b.name.contains("toe"))
        .or_else(|| {
            skeleton
                .bones()
                .iter()
                .position(|b| b.name.contains(tag) && b.name.contains("foot"))
        })
}

/// Measures the implied body travel of `clip` from the stance foot slide
/// during its `Left foot` / `Right foot` marks (`None` when the clip has no
/// usable marks or foot bones).
pub fn measure_stance_travel(skeleton: &Skeleton, clip: &AnimationClip) -> Option<StanceTravel> {
    let mut globals = vec![Mat4::IDENTITY; skeleton.bone_count()];
    let mut sum_x = 0.0f32;
    let mut sum_z = 0.0f32;
    let mut total_len = 0.0f32;
    let mut intervals = 0usize;
    let dur = clip.duration.max(0.0);
    if dur <= 0.0 || skeleton.bone_count() == 0 {
        return None;
    }
    for side in ["left", "right"] {
        let Some(bone) = foot_bone(skeleton, side) else {
            continue;
        };
        for event in &clip.events {
            let n = event.name.to_ascii_lowercase();
            if !n.contains(side) || !(n.contains("foot") || n.contains("step")) {
                continue;
            }
            for &(a, b) in &event.intervals {
                let len = b - a;
                if len <= 1e-4 {
                    continue;
                }
                let pa = {
                    let pose = sample_clip_with(skeleton, clip, a, TimeWrap::Loop);
                    compute_global_matrices(skeleton, &pose, &mut globals);
                    globals[bone].transform_point3(Vec3::ZERO)
                };
                let pb = {
                    let pose = sample_clip_with(skeleton, clip, b, TimeWrap::Loop);
                    compute_global_matrices(skeleton, &pose, &mut globals);
                    globals[bone].transform_point3(Vec3::ZERO)
                };
                let d = pb - pa;
                // Foot slides opposite to the body travel in an in-place cycle.
                let vx = -d.x / len;
                let vz = -d.z / len;
                sum_x += vx * len;
                sum_z += vz * len;
                total_len += len;
                intervals += 1;
            }
        }
    }
    if intervals == 0 || total_len <= 0.0 {
        return None;
    }
    let velocity_x = sum_x / total_len;
    let velocity_z = sum_z / total_len;
    let speed = (velocity_x * velocity_x + velocity_z * velocity_z).sqrt();
    Some(StanceTravel {
        velocity_x,
        velocity_z,
        speed,
        intervals,
    })
}

/// Checks that every directional clip in `clips` moves in the direction of
/// its [`DirectionalClipSet`] slot, using the key data
/// ([`measure_stance_travel`]). Clips that are missing from `clips` are
/// skipped; a clip without measurable marks is reported with
/// `measured: None, ok: false`.
pub fn check_directional_clips(
    skeleton: &Skeleton,
    set: &DirectionalClipSet,
    clips: &[AnimationClip],
) -> Vec<DirectionCheck> {
    let mut out = Vec::new();
    for gait in LocomotionGait::ALL {
        for dir in LocomotionDirection::ALL {
            let name = set.candidate(gait, dir);
            let Some(clip) = clips
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(name))
            else {
                continue;
            };
            let travel = measure_stance_travel(skeleton, clip);
            let measured = travel.and_then(|t| t.direction());
            let speed = travel.map_or(0.0, |t| t.speed);
            out.push(DirectionCheck {
                name: name.to_owned(),
                gait,
                expected: dir,
                measured,
                speed,
                ok: measured == Some(dir),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_velocity_maps_dominant_axis_and_sign() {
        assert_eq!(
            LocomotionDirection::from_local_velocity(1.0, 0.0),
            Some(LocomotionDirection::Forward)
        );
        assert_eq!(
            LocomotionDirection::from_local_velocity(0.0, -1.0),
            Some(LocomotionDirection::Left)
        );
        assert_eq!(
            LocomotionDirection::from_local_velocity(-2.0, 0.5),
            Some(LocomotionDirection::Backward)
        );
        assert_eq!(
            LocomotionDirection::from_local_velocity(0.2, 1.0),
            Some(LocomotionDirection::Right)
        );
        assert_eq!(LocomotionDirection::from_local_velocity(0.0, 0.0), None);
        assert_eq!(
            LocomotionDirection::from_local_velocity(f32::NAN, f32::INFINITY),
            None
        );
    }

    #[test]
    fn selector_has_enter_exit_hysteresis() {
        let mut sel = DirectionSelector::new(0.6, 0.3);
        // Below enter: no direction yet.
        assert_eq!(sel.update(0.4, 0.0), None);
        // Enter forward.
        assert_eq!(sel.update(0.7, 0.0), Some(LocomotionDirection::Forward));
        // Small lateral drift below enter does not switch while forward is strong.
        assert_eq!(sel.update(0.5, 0.5), Some(LocomotionDirection::Forward));
        // Lateral above enter and dominant switches.
        assert_eq!(sel.update(0.3, 0.8), Some(LocomotionDirection::Right));
        // Forward below exit, lateral above exit switches back.
        assert_eq!(sel.update(-0.1, 0.4), Some(LocomotionDirection::Right));
        assert_eq!(sel.update(0.5, 0.0), Some(LocomotionDirection::Forward));
        // Backward enters from rest only above enter.
        sel.reset();
        assert_eq!(sel.update(-0.5, 0.0), None);
        assert_eq!(sel.update(-0.7, 0.0), Some(LocomotionDirection::Backward));
        // Stop clears the direction.
        assert_eq!(sel.update(0.0, 0.0), None);
        assert_eq!(sel.current(), None);
    }
}
