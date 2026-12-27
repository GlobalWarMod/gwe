use glam::{Mat4, Vec3};
use gwe_anim::{
    blend, sample_clip, sample_clip_into, AnimationClip, LocalPose, Skeleton, TimeWrap,
};
use gwe_assets::AssetRoot;
use gwe_assets_xray::omf::OmfFile;
use gwe_items::hud::{HudAction as Action, HudOffset};
use gwe_render::{HudLayer, Renderer, SkinnedInstance};
use gwe_viewmodel::hpb_to_quat;

use super::model::ViewModelModel;
use super::profile::GripProfile;
use super::VIEWMODEL_TINT;
use crate::weapon_app::{ReloadAnimation, WeaponVisualFrame};

const SHARED_HANDS_MOTIONS: &str = "meshes/globalwar_weapons/wpn_hand_animations";

#[derive(Clone, Copy, Default)]
pub(crate) struct GripMovement {
    pub speed: f32,
    pub grounded: bool,
    pub sprint: bool,
}

impl GripMovement {
    pub(crate) fn from_player(player: &crate::player::PlayerSystem, sprint: bool) -> Self {
        let player = &player.controller.player;
        Self {
            speed: player.horizontal_velocity.length(),
            grounded: player.grounded,
            sprint,
        }
    }
}

const GAIT_BLEND_SECONDS: f32 = 0.13;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct ActionFrame {
    pub action: Action,
    pub phase: f32,
    pub weight: f32,
}

/// Authored idle, ADS and moving grips attached to the weapon's final pose.
pub(super) struct HandsGrip {
    model: ViewModelModel,
    item_to_hands: Mat4,
    item_attach: HudOffset,
    anchor: usize,
    hip: LocalPose,
    aim: Option<LocalPose>,
    pose: LocalPose,
    moving: Option<AnimationClip>,
    sprint: Option<AnimationClip>,
    actions: [Option<AnimationClip>; Action::COUNT],
    action_pose: LocalPose,
    last_action: Option<ActionFrame>,
    shot_pose: Option<(u64, u64, Action)>,
    gait_pose: LocalPose,
    sprint_pose: LocalPose,
    gait_phase: f32,
    gait_weight: f32,
    sprint_weight: f32,
    weight: f32,
    uploaded: bool,
}

impl HandsGrip {
    pub(super) fn load(root_path: &str, profile: &GripProfile) -> Result<Self, String> {
        let root = AssetRoot::open(root_path).map_err(|e| e.to_string())?;
        let mut model = ViewModelModel::load(root_path, &profile.hands_visual)?;
        let bone = model
            .skeleton
            .find_bone(&profile.anchor)
            .ok_or_else(|| format!("hands anchor '{}' missing", profile.anchor))?;
        let locomotion = [
            Some((profile.idle_motion.as_str(), 1.0, "idle")),
            profile
                .aim_idle_motion
                .as_deref()
                .map(|name| (name, 1.0, "aim")),
            profile
                .moving_motion
                .as_ref()
                .map(|(name, speed)| (name.as_str(), *speed, "moving")),
            profile
                .sprint_motion
                .as_ref()
                .map(|(name, speed)| (name.as_str(), *speed, "sprint")),
        ];
        let motions = std::array::from_fn::<_, { 4 + Action::COUNT }, _>(|i| {
            if let Some(motion) = locomotion.get(i) {
                *motion
            } else {
                profile.action_motions[i - 4].as_ref().map(|alias| {
                    (
                        alias.hands.as_str(),
                        alias.speed,
                        Action::ALL[i - 4].label(),
                    )
                })
            }
        });
        let mut clips = load_clips(&root, &model, bone, motions).into_iter();
        let hip = clips.next().flatten();
        let aim = clips.next().flatten();
        let moving = clips.next().flatten();
        let sprint = clips.next().flatten();
        let actions = std::array::from_fn(|_| clips.next().flatten());
        let hip = hip.ok_or_else(|| {
            format!(
                "hands idle '{}' unavailable for '{}'",
                profile.idle_motion, profile.hands_visual
            )
        })?;
        let hip = sample_clip(&model.skeleton, &hip, 0.0);
        let aim = aim
            .as_ref()
            .map(|clip| sample_clip(&model.skeleton, clip, 0.0));
        model.apply_skin_pose(&hip)?;
        let item_to_hands = inverse_attachment(model.global_bone(bone), profile.item_attach)
            .ok_or("invalid hands attachment transform")?;
        Ok(Self {
            model,
            item_to_hands,
            item_attach: profile.item_attach,
            anchor: bone,
            pose: hip.clone(),
            gait_pose: hip.clone(),
            sprint_pose: hip.clone(),
            action_pose: hip.clone(),
            actions,
            last_action: None,
            shot_pose: None,
            moving,
            sprint,
            gait_phase: 0.0,
            gait_weight: 0.0,
            sprint_weight: 0.0,
            hip,
            aim,
            weight: 0.0,
            uploaded: false,
        })
    }

    pub(super) fn attach(&mut self, renderer: &mut Renderer) {
        match renderer.set_hud_skinned_mesh(HudLayer::Hands, &self.model.mesh, &self.model.texture)
        {
            Ok(stats) => {
                self.uploaded = true;
                log::info!(
                    "hands grip: '{}' uploaded ({} triangles, {} bones)",
                    self.model.path,
                    stats.triangles,
                    stats.bones
                );
            }
            Err(error) => {
                self.uploaded = false;
                renderer.clear_hud_skinned(HudLayer::Hands);
                log::warn!("hands grip disabled: {error}");
            }
        }
    }

    pub(super) fn update(
        &mut self,
        renderer: &mut Renderer,
        weapon_world: Mat4,
        weight: f32,
        movement: GripMovement,
        dt: f32,
        visual: Option<WeaponVisualFrame>,
    ) -> Option<ActionFrame> {
        if !self.uploaded {
            return None;
        }
        let result = self
            .apply_frame(weight, movement, dt, visual)
            .and_then(|()| {
                let instance = SkinnedInstance {
                    model: weapon_world * self.item_to_hands,
                    tint: VIEWMODEL_TINT,
                    skin: &self.model.palette,
                };
                renderer
                    .set_hud_skinned_instance(HudLayer::Hands, &instance)
                    .map_err(|error| error.to_string())
            });
        if let Err(error) = result {
            renderer.clear_hud_skinned_instance(HudLayer::Hands);
            self.uploaded = false;
            log::warn!("hands grip disabled: {error}");
            return None;
        }
        self.last_action
    }

    fn apply_frame(
        &mut self,
        weight: f32,
        movement: GripMovement,
        dt: f32,
        visual: Option<WeaponVisualFrame>,
    ) -> Result<(), String> {
        let action = self.select_action(visual, weight);
        let action_changed = self.last_action != action;
        let aim_weight = if self.aim.is_some() { weight } else { 0.0 };
        let dt = if dt.is_finite() {
            dt.clamp(0.0, 0.05)
        } else {
            0.0
        };
        let speed = if movement.speed.is_finite() {
            movement.speed.max(0.0)
        } else {
            0.0
        };
        let sprinting = movement.sprint && self.sprint.is_some();
        let target = if movement.grounded && (self.moving.is_some() || sprinting) {
            ((speed - 0.15) / 0.85).clamp(0.0, 1.0) * (1.0 - weight * 0.8)
        } else {
            0.0
        };
        let previous_gait = self.gait_weight;
        let step = dt / GAIT_BLEND_SECONDS;
        self.gait_weight = approach(self.gait_weight, target, step);
        if !action_changed
            && self.weight == aim_weight
            && previous_gait == 0.0
            && self.gait_weight == 0.0
        {
            return Ok(());
        }
        if !action_changed && dt == 0.0 && self.weight == aim_weight {
            return Ok(());
        }
        self.pose.bones.copy_from_slice(&self.hip.bones);
        if let Some(aim) = &self.aim {
            blend(&mut self.pose, aim, aim_weight);
        }
        if self.gait_weight > 0.0 {
            if previous_gait == 0.0 {
                log::info!("hands movement: playing an authored locomotion clip");
                self.sprint_weight = f32::from(sprinting);
            }
            self.sprint_weight = approach(self.sprint_weight, f32::from(sprinting), step);
            self.apply_gait(movement.grounded, speed, dt);
            blend(&mut self.pose, &self.gait_pose, self.gait_weight);
        }
        if let Some(frame) = action {
            if self.last_action.map(|previous| previous.action) != Some(frame.action) {
                log::info!("hands action: {}", frame.action.label());
            }
            if let Some(clip) = self.actions[frame.action as usize].as_ref() {
                sample_clip_into(
                    &self.model.skeleton,
                    clip,
                    frame.phase * clip.duration,
                    TimeWrap::Clamp,
                    &mut self.action_pose,
                );
                blend(&mut self.pose, &self.action_pose, frame.weight);
            }
        }
        self.last_action = action;
        self.model.apply_skin_pose(&self.pose)?;
        self.item_to_hands =
            inverse_attachment(self.model.global_bone(self.anchor), self.item_attach)
                .ok_or("invalid hands attachment transform")?;
        self.weight = aim_weight;
        Ok(())
    }

    fn select_action(
        &mut self,
        visual: Option<WeaponVisualFrame>,
        aim: f32,
    ) -> Option<ActionFrame> {
        let Some(visual) = visual else {
            self.shot_pose = None;
            return None;
        };
        if let Some(reload) = visual.reload {
            self.shot_pose = None;
            let (action, empty, fade_in, fade_out) = match reload.animation {
                ReloadAnimation::Standard => (Action::Reload, Action::ReloadEmpty, true, true),
                ReloadAnimation::Open => (Action::Open, Action::OpenEmpty, true, false),
                ReloadAnimation::Insert => (Action::Insert, Action::InsertEmpty, false, false),
                ReloadAnimation::Close => (Action::Close, Action::CloseEmpty, false, true),
                ReloadAnimation::ClearJam => (Action::ClearJam, Action::ClearJam, true, true),
            };
            let action = if reload.empty && self.actions[empty as usize].is_some() {
                empty
            } else {
                action
            };
            self.actions[action as usize].as_ref()?;
            let elapsed = visual.seconds_since(reload.started)?;
            let duration = reload.ends.checked_sub(reload.started)? as f32 * visual.tick_seconds;
            if elapsed >= duration {
                return None;
            }
            // Fit the animation to the confirmed reload window. Ammo timing
            // and the reload deadline are owned by the weapon simulation.
            return Some(ActionFrame {
                action,
                phase: elapsed / duration,
                weight: (if fade_in { elapsed / 0.05 } else { 1.0 })
                    .min(if fade_out {
                        (duration - elapsed) / 0.10
                    } else {
                        1.0
                    })
                    .clamp(0.0, 1.0),
            });
        }
        let Some(tick) = visual.shot_tick else {
            self.shot_pose = None;
            return None;
        };
        let action = self
            .shot_pose
            .filter(|(epoch, last, _)| *epoch == visual.epoch && *last == tick)
            .map(|(_, _, action)| action)
            .unwrap_or_else(|| {
                if aim >= 0.5 && self.actions[Action::AimShot as usize].is_some() {
                    Action::AimShot
                } else {
                    Action::Shot
                }
            });
        self.shot_pose = Some((visual.epoch, tick, action));
        let clip = self.actions[action as usize].as_ref()?;
        let elapsed = visual.seconds_since(tick)?;
        let remaining = clip.duration / clip.speed - elapsed;
        (remaining > 0.0).then_some(ActionFrame {
            action,
            phase: elapsed * clip.speed / clip.duration,
            weight: (remaining / 0.05).min(1.0),
        })
    }

    fn apply_gait(&mut self, grounded: bool, speed: f32, dt: f32) {
        let walk = self
            .moving
            .as_ref()
            .or(self.sprint.as_ref())
            .expect("gait has a clip");
        let sprint = self.sprint.as_ref().unwrap_or(walk);
        let rate = |clip: &AnimationClip, nominal_speed: f32| {
            (speed / nominal_speed).clamp(0.35, 2.0) * clip.speed / clip.duration.max(1.0 / 30.0)
        };
        if grounded {
            let walk_rate = rate(walk, 4.0);
            let sprint_rate = rate(sprint, 8.5);
            self.gait_phase = (self.gait_phase
                + dt * (walk_rate + (sprint_rate - walk_rate) * self.sprint_weight))
                .rem_euclid(1.0);
        }
        let first = if self.sprint_weight >= 1.0 {
            sprint
        } else {
            walk
        };
        sample_clip_into(
            &self.model.skeleton,
            first,
            self.gait_phase * first.duration,
            TimeWrap::Loop,
            &mut self.gait_pose,
        );
        if self.sprint_weight > 0.0 && self.sprint_weight < 1.0 && !std::ptr::eq(walk, sprint) {
            sample_clip_into(
                &self.model.skeleton,
                sprint,
                self.gait_phase * sprint.duration,
                TimeWrap::Loop,
                &mut self.sprint_pose,
            );
            blend(&mut self.gait_pose, &self.sprint_pose, self.sprint_weight);
        }
    }
}

fn approach(current: f32, target: f32, step: f32) -> f32 {
    if (target - current).abs() <= step {
        target
    } else {
        current + (target - current).signum() * step
    }
}

fn load_clips<const N: usize>(
    root: &AssetRoot,
    model: &ViewModelModel,
    anchor: usize,
    motions: [Option<(&str, f32, &str)>; N],
) -> [Option<AnimationClip>; N] {
    let mut clips: [Option<AnimationClip>; N] = std::array::from_fn(|_| None);
    for path in motion_paths(root, &model.motion_refs) {
        let Ok(bytes) = root.read(&path) else {
            continue;
        };
        let needed = std::array::from_fn::<_, N, _>(|i| {
            clips[i].is_none()
                && motions[i].is_some_and(|(name, _, _)| {
                    !name.is_empty()
                        && bytes
                            .windows(name.len())
                            .any(|part| part.eq_ignore_ascii_case(name.as_bytes()))
                })
        });
        if !needed.iter().any(|&needed| needed) {
            continue;
        }
        let Ok(bank) = OmfFile::parse(&bytes) else {
            continue;
        };
        for (i, motion) in motions.iter().enumerate() {
            if !needed[i] {
                continue;
            }
            if let Some((name, speed, state)) = *motion {
                clips[i] = load_clip(&bank, &model.skeleton, anchor, name).map(|clip| {
                    let rate = (clip.speed * speed).clamp(0.1, 4.0);
                    log::info!("hands grip: loaded {state} '{name}' from '{path}'");
                    clip.with_speed(rate)
                });
            }
        }
        if clips
            .iter()
            .zip(motions)
            .all(|(clip, motion)| clip.is_some() || motion.is_none())
        {
            break;
        }
    }
    clips
}

fn load_clip(
    bank: &OmfFile,
    skeleton: &Skeleton,
    bone: usize,
    alias: &str,
) -> Option<AnimationClip> {
    let motions = &bank.motions.as_ref()?.motions;
    let find = |name: &str| motions.iter().find(|m| m.name.eq_ignore_ascii_case(name));
    let motion = find(alias).or_else(|| (1..=8).find_map(|i| find(&format!("{alias}{i}"))))?;
    let mut skeleton = skeleton.clone();
    if let Some(params) = &bank.smparams {
        skeleton.apply_smparams(params);
    }
    let clip =
        AnimationClip::from_motion_chunk_with_params(motion, bank.smparams.as_ref(), &skeleton)
            .ok()?;
    clip.track(bone)?;
    Some(clip)
}

fn motion_paths(root: &AssetRoot, refs: &[String]) -> Vec<String> {
    let mut paths: Vec<_> = refs
        .iter()
        .map(|name| {
            let name = name.replace('\\', "/");
            if name.to_ascii_lowercase().ends_with(".omf") {
                format!("meshes/{name}")
            } else {
                format!("meshes/{name}.omf")
            }
        })
        .collect();
    if let Ok(mut shared) = root.list_dir(SHARED_HANDS_MOTIONS) {
        shared.sort_unstable_by_key(|name| name.to_ascii_lowercase());
        paths.extend(
            shared
                .into_iter()
                .filter(|name| name.to_ascii_lowercase().ends_with(".omf"))
                .map(|name| format!("{SHARED_HANDS_MOTIONS}/{name}")),
        );
    }
    paths
}

fn inverse_attachment(anchor: Mat4, item: HudOffset) -> Option<Mat4> {
    let angles = Vec3::from_array(item.rot).map(f32::to_radians);
    let offset = Vec3::from_array(item.pos);
    if !angles.is_finite() || !offset.is_finite() {
        return None;
    }
    let attachment = anchor * Mat4::from_rotation_translation(hpb_to_quat(angles), offset);
    let inverse = attachment.inverse();
    inverse.is_finite().then_some(inverse)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ak74_grip_tracks_the_item_during_aiming_and_locomotion() {
        let root = std::path::Path::new("D:/Games/GlobalWarRust");
        if !root.join("gamedata/meshes").is_dir() {
            return;
        }
        let profiles = super::super::HudProfiles::from_configs(
            root,
            &super::super::HudProfileRequest {
                suit: Some("actor"),
                right_item: Some("wpn_ak74_n"),
                left_item: None,
            },
        );
        let profile = profiles.grip.expect("AK-74 separate hands profile");
        let (moving_clip, scale) = profile.moving_motion.as_ref().expect("AK-74 moving alias");
        assert_eq!(moving_clip, "ak74_eft_ins_idle_moving");
        assert_eq!(*scale, 0.9, "honor the hands speed in the HUD alias");
        let mut hands = HandsGrip::load(root.to_str().unwrap(), &profile).expect("AK-74 grip");
        assert!(hands.aim.is_some(), "ADS clip must be available");
        let hip = hands.model.palette.clone();
        let item = Mat4::from_rotation_translation(
            hpb_to_quat(Vec3::from_array(profile.item_attach.rot).map(f32::to_radians)),
            Vec3::from_array(profile.item_attach.pos),
        );
        let weapon = Mat4::from_translation(Vec3::new(0.1, 0.06, -0.5));
        for weight in [0.0, 0.25, 0.5, 1.0, 0.5, 0.0] {
            hands
                .apply_frame(weight, GripMovement::default(), 0.0, None)
                .expect("valid interpolated pose");
            let hand_world = weapon * hands.item_to_hands;
            assert!((hand_world * hands.model.global_bone(hands.anchor) * item)
                .abs_diff_eq(weapon, 1e-5));
            assert!(hands.model.palette.iter().all(|bone| bone.is_finite()));
        }
        assert_eq!(hands.model.palette, hip);

        assert!(hands.moving.is_some(), "moving clip must be available");
        assert!(hands.sprint.is_some(), "sprint clip must be available");
        let run = GripMovement {
            speed: 4.4,
            grounded: true,
            sprint: false,
        };
        for _ in 0..10 {
            hands.apply_frame(0.0, run, 1.0 / 60.0, None).unwrap();
        }
        let phase = hands.gait_phase;
        let running = hands.model.palette.clone();
        assert_eq!(hands.gait_weight, 1.0);
        assert_ne!(running, hip);
        hands.apply_frame(0.0, run, 0.0, None).unwrap();
        assert_eq!(hands.gait_phase, phase, "pause freezes the clip");
        assert_eq!(hands.model.palette, running);

        // A sprint changes the clip without resetting the normalized phase.
        let sprint = GripMovement {
            speed: 8.5,
            sprint: true,
            ..run
        };
        hands.apply_frame(0.0, sprint, 0.0, None).unwrap();
        assert_eq!(hands.gait_phase, phase);
        for _ in 0..10 {
            hands.apply_frame(0.0, sprint, 1.0 / 60.0, None).unwrap();
            assert!(
                (weapon * hands.item_to_hands * hands.model.global_bone(hands.anchor) * item)
                    .abs_diff_eq(weapon, 1e-5)
            );
        }
        assert_eq!(hands.sprint_weight, 1.0);
        assert_ne!(hands.model.palette, running);

        // Airborne speed does not continue a ground gait.
        let phase = hands.gait_phase;
        let air = GripMovement {
            grounded: false,
            ..sprint
        };
        for _ in 0..10 {
            hands.apply_frame(0.0, air, 1.0 / 60.0, None).unwrap();
        }
        assert_eq!(hands.gait_phase, phase);
        assert_eq!(hands.gait_weight, 0.0);
        assert_eq!(hands.model.palette, hip);

        for _ in 0..10 {
            hands.apply_frame(1.0, run, 1.0 / 60.0, None).unwrap();
        }
        assert!(
            (hands.gait_weight - 0.2).abs() < 1e-5,
            "ADS dampens locomotion"
        );

        use crate::weapon_app::VisualReload;
        let mut visual = WeaponVisualFrame {
            tick: 20,
            fraction: 0.25,
            tick_seconds: 1.0 / 60.0,
            epoch: 0,
            shot_tick: Some(20),
            reload: None,
        };
        let shot = hands
            .select_action(Some(visual), 1.0)
            .expect("aimed shot clip");
        assert!(shot.action == Action::AimShot);
        assert!(hands.select_action(Some(visual), 0.0) == Some(shot));
        visual.epoch += 1;
        assert!(hands.select_action(Some(visual), 0.0).unwrap().action == Action::Shot);
        let clip = hands.actions[Action::Shot as usize].as_ref().unwrap();
        let shot_ticks = (clip.duration / clip.speed / visual.tick_seconds).ceil() as u64;
        visual.tick += shot_ticks + 1;
        assert!(hands.select_action(Some(visual), 1.0).is_none());
        visual.shot_tick = None;
        visual.tick = 80;
        visual.reload = Some(VisualReload {
            started: 20,
            ends: 140,
            empty: true,
            animation: ReloadAnimation::Standard,
        });
        let reload = hands
            .select_action(Some(visual), 0.0)
            .expect("empty reload clip");
        assert!(reload.action == Action::ReloadEmpty);
        assert!((reload.phase - 60.25 / 120.0).abs() < 1e-5);
        hands
            .apply_frame(0.0, GripMovement::default(), 0.0, Some(visual))
            .unwrap();
        assert!(
            (weapon * hands.item_to_hands * hands.model.global_bone(hands.anchor) * item)
                .abs_diff_eq(weapon, 1e-5)
        );
        assert!(hands.last_action == Some(reload));
        visual.tick = 140;
        assert!(hands.select_action(Some(visual), 0.0).is_none());
        visual.reload = None;
        assert!(hands.select_action(Some(visual), 0.0).is_none());
    }

    #[test]
    fn aligns_the_authored_item_to_the_weapon_in_every_camera_pose() {
        let anchor = Mat4::from_rotation_y(0.7) * Mat4::from_translation(Vec3::new(0.1, 0.2, 0.3));
        let item = HudOffset::new([0.06, 0.02, -0.02], [90.0, 0.0, 0.0]);
        let forward = anchor
            * Mat4::from_rotation_translation(
                hpb_to_quat(Vec3::new(std::f32::consts::FRAC_PI_2, 0.0, 0.0)),
                Vec3::from_array(item.pos),
            );
        let inverse = inverse_attachment(anchor, item).expect("finite attachment");
        for weapon in [
            Mat4::from_translation(Vec3::new(0.5, 0.1, -0.4)),
            Mat4::from_rotation_x(0.3) * Mat4::from_translation(Vec3::new(0.0, 0.2, -0.5)),
        ] {
            assert!((weapon * inverse * forward).abs_diff_eq(weapon, 1e-5));
        }
    }
}
