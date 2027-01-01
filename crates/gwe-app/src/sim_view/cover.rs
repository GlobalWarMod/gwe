use glam::Mat4;
use gwe_anim::{sample_clip_into, AnimationClip, LocalPose, Skeleton, TimeWrap, Transform};

use super::lerp_angle;

const FADE_SECONDS: f32 = 0.15;
const TURN_RADIANS_PER_SECOND: f32 = std::f32::consts::TAU * 2.0;

#[derive(Clone, Copy)]
pub(super) struct Target<'a> {
    pub clip: &'a AnimationClip,
    pub time: f32,
    pub hold: bool,
    pub since_tick: u64,
    pub yaw: f32,
}

impl Target<'_> {
    fn key(self) -> (usize, u64) {
        // Clips live in the immutable model bank for the lifetime of this state.
        (std::ptr::from_ref(self.clip) as usize, self.since_tick)
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct State {
    pub pose: LocalPose,
    pub yaw: f32,
    pub last_frame: u64,
    from: LocalPose,
    from_yaw: f32,
    entering_from_base: bool,
    elapsed: f32,
    key: Option<(usize, u64)>,
    time: f32,
}

impl State {
    /// Begin sampling an already active pose after a history discontinuity.
    pub fn snap_to(&mut self, target: Target<'_>) {
        self.key = Some(target.key());
        self.time = target.time;
        self.yaw = target.yaw;
        self.elapsed = FADE_SECONDS;
    }

    /// Update the cover override. Once an exit finishes, the caller displays
    /// the regular palette again and can discard this state.
    pub fn sample(
        &mut self,
        skeleton: &Skeleton,
        target: Option<Target<'_>>,
        base: &[Mat4],
        base_yaw: f32,
        dt: f32,
        scratch: &mut LocalPose,
    ) -> bool {
        let key = target.map(Target::key);
        let switched = self.key != key
            || target.is_some_and(|target| !target.hold && target.time + 0.0001 < self.time);
        if switched {
            self.entering_from_base = self.pose.is_empty();
            self.from_yaw = if self.entering_from_base {
                base_yaw
            } else {
                self.yaw
            };
            self.yaw = self.from_yaw;
            if !self.entering_from_base {
                std::mem::swap(&mut self.from, &mut self.pose);
            }
            self.elapsed = 0.0;
            self.key = key;
        } else {
            self.elapsed += dt;
        }
        let progress = (self.elapsed / FADE_SECONDS).min(1.0);
        let weight = progress * progress * (3.0 - 2.0 * progress);
        let dst_yaw = if let Some(target) = target {
            self.time = target.time;
            // CoverClips resolves key-space time. The shared sampler expects
            // seconds before it applies the authored speed multiplier.
            let time = target.time / target.clip.speed;
            let wrap = if target.hold {
                target.clip.wrap()
            } else {
                TimeWrap::Clamp
            };
            sample_clip_into(skeleton, target.clip, time, wrap, &mut self.pose);
            target.yaw
        } else {
            if progress == 1.0 {
                return false;
            }
            local_from_skin(skeleton, base, &mut self.pose);
            base_yaw
        };
        let yaw = if progress < 1.0 {
            let (source, yaw) = if self.entering_from_base {
                local_from_skin(skeleton, base, scratch);
                (&*scratch, base_yaw)
            } else {
                (&self.from, self.from_yaw)
            };
            gwe_anim::blend(&mut self.pose, source, 1.0 - weight);
            lerp_angle(yaw, dst_yaw, weight)
        } else {
            dst_yaw
        };
        if target.is_some() {
            // Geometry probes can change the entry bearing without changing
            // the reservation or clip. Limit the turn between those updates.
            let delta = lerp_angle(self.yaw, yaw, 1.0) - self.yaw;
            let limit = TURN_RADIANS_PER_SECOND * dt;
            self.yaw += delta.clamp(-limit, limit);
        } else {
            self.yaw = yaw;
        }
        true
    }
}

fn local_from_skin(skeleton: &Skeleton, skin: &[Mat4], out: &mut LocalPose) {
    out.resize_to(skeleton);
    let global = |i| skin[i] * skeleton.bind_global(i);
    for i in 0..skeleton.bone_count() {
        let local = skeleton
            .parent(i)
            .map_or_else(|| global(i), |parent| global(parent).inverse() * global(i));
        *out.bone_mut(i).unwrap() = Transform::from_mat4(&local);
    }
}

#[cfg(test)]
mod tests {
    use glam::{Quat, Vec3};
    use gwe_anim::{BoneTrack, SAMPLE_FPS};

    use super::*;
    use crate::sim_view::tests::t1_skeleton;

    fn root_x(state: &State) -> f32 {
        state.pose.bone(0).unwrap().translation.x
    }

    #[test]
    fn cover_retargets_from_the_displayed_pose_and_fades_back_to_the_live_base() {
        let skeleton = t1_skeleton();
        let base = [Mat4::from_translation(Vec3::X)];
        let first = AnimationClip::from_tracks(
            "cover_a",
            30,
            vec![Some(BoneTrack::constant(Quat::IDENTITY, Vec3::X * 5.0))],
        );
        let second = AnimationClip::from_tracks(
            "cover_b",
            30,
            vec![Some(BoneTrack::constant(Quat::IDENTITY, Vec3::X * 9.0))],
        );
        let first = Target {
            clip: &first,
            time: 0.0,
            hold: false,
            since_tick: 10,
            yaw: -3.1,
        };
        let second = Target {
            clip: &second,
            yaw: 2.8,
            ..first
        };
        let mut state = State::default();
        let mut scratch = LocalPose::new();
        let dt = FADE_SECONDS / 2.0;
        assert!(state.sample(&skeleton, Some(first), &base, 3.1, dt, &mut scratch));
        assert_eq!(root_x(&state), 1.0);
        assert_eq!(state.yaw, 3.1);
        assert!(state.sample(&skeleton, Some(first), &base, 3.1, dt, &mut scratch));
        assert_eq!(root_x(&state), 3.0);
        assert!((state.yaw - std::f32::consts::PI).abs() < 0.001);
        let yaw = state.yaw;
        assert!(state.sample(&skeleton, Some(second), &base, 3.1, dt, &mut scratch));
        assert_eq!(root_x(&state), 3.0);
        assert_eq!(state.yaw, yaw);
        assert!(state.sample(&skeleton, Some(second), &base, 3.1, dt, &mut scratch));
        assert_eq!(root_x(&state), 6.0);
        assert!(state.sample(&skeleton, None, &base, 3.1, dt, &mut scratch));
        assert_eq!(root_x(&state), 6.0);
        let moving_base = [Mat4::from_translation(Vec3::X * 2.0)];
        assert!(state.sample(&skeleton, None, &moving_base, 3.1, dt, &mut scratch));
        assert_eq!(root_x(&state), 4.0);
        assert!(!state.sample(&skeleton, None, &moving_base, 3.1, dt, &mut scratch));
    }

    #[test]
    fn cover_uses_authored_speed_once_and_blends_when_a_one_shot_restarts() {
        let skeleton = t1_skeleton();
        let clip = AnimationClip::from_tracks(
            "fire",
            4,
            vec![Some(BoneTrack::new(
                vec![Quat::IDENTITY],
                vec![Vec3::ZERO, Vec3::X, Vec3::X * 2.0, Vec3::X * 3.0],
            ))],
        )
        .with_speed(2.0);
        let fire = Target {
            clip: &clip,
            time: 1.25 / SAMPLE_FPS,
            hold: false,
            since_tick: 10,
            yaw: 0.0,
        };
        let mut state = State::default();
        let mut scratch = LocalPose::new();
        let base = [Mat4::IDENTITY];
        state.sample(&skeleton, Some(fire), &base, 0.0, 0.0, &mut scratch);
        state.sample(
            &skeleton,
            Some(fire),
            &base,
            0.0,
            FADE_SECONDS,
            &mut scratch,
        );
        let shown = root_x(&state);
        assert!((shown - 1.25).abs() < 0.001);
        state.sample(
            &skeleton,
            Some(Target { time: 0.0, ..fire }),
            &base,
            0.0,
            0.01,
            &mut scratch,
        );
        assert_eq!(root_x(&state), shown);
    }
}
