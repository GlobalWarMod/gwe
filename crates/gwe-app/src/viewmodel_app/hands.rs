use glam::{Mat4, Quat, Vec3};
use gwe_anim::{
    blend, sample_clip, sample_clip_into, AnimationClip, LocalPose, Skeleton, TimeWrap,
};
use gwe_assets::AssetRoot;
use gwe_assets_xray::omf::OmfFile;
use gwe_items::hud::{HudAction as Action, HudOffset};
use gwe_render::{HudLayer, Renderer, SkinnedInstance};
use gwe_viewmodel::hpb_to_quat;

use super::model::{hud_asset_transform, ViewModelModel, HUD_ASSET_BASIS};
use super::profile::GripProfile;
use super::VIEWMODEL_TINT;
use crate::weapon_app::{ReloadAnimation, WeaponVisualFrame};

const SHARED_HANDS_MOTIONS: &str = "meshes/globalwar_weapons/wpn_hand_animations";

#[derive(Clone, Copy, Default)]
pub(crate) struct GripMovement {
    pub speed: f32,
    pub phase: f32,
    pub grounded: bool,
    pub sprint: bool,
}

impl GripMovement {
    pub(crate) fn from_player(player: &crate::player::PlayerSystem, sprint: bool) -> Self {
        let phase = player.controller.gait_cycles_at(player.alpha()).fract() as f32;
        let player = &player.controller.player;
        Self {
            speed: player.horizontal_velocity.length(),
            phase,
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

struct LeftGrip {
    anchor: usize,
    branch: usize,
    arm: Option<(usize, usize)>,
    ik_globals: Vec<Mat4>,
    item_attach: Mat4,
    idle_attachment: Mat4,
    mask: Vec<f32>,
    idle: LocalPose,
    sampled: LocalPose,
    moving: Option<AnimationClip>,
    sprint: Option<AnimationClip>,
    active: bool,
    gait: f32,
}

impl LeftGrip {
    fn load(
        root: &AssetRoot,
        model: &ViewModelModel,
        right_anchor: usize,
        profile: &GripProfile,
    ) -> Result<Self, String> {
        let skeleton = &model.skeleton;
        let anchor = skeleton
            .find_bone(&profile.anchor)
            .ok_or("missing left wrist anchor")?;
        let right_hand = skeleton
            .find_bone("r_hand")
            .ok_or("missing right wrist anchor")?;
        let bones = skeleton.bones();
        let ancestors = |index: usize| std::iter::successors(Some(index), |&i| bones[i].parent);
        let branch = ancestors(anchor)
            .take_while(|index| {
                !ancestors(right_anchor)
                    .chain(ancestors(right_hand))
                    .any(|i| i == *index)
            })
            .last()
            .ok_or("left wrist shares the weapon attachment chain")?;
        let arm = skeleton
            .find_bone("l_upperarm")
            .zip(skeleton.find_bone("l_forearm"))
            .filter(|&(upper, lower)| {
                skeleton.parent(anchor) == Some(lower)
                    && skeleton.parent(lower) == Some(upper)
                    && ancestors(upper).any(|i| i == branch)
            });
        let mask = (0..bones.len())
            .map(|index| f32::from(ancestors(index).any(|i| i == branch)))
            .collect();
        let [idle, moving, sprint] = load_clips(
            root,
            model,
            anchor,
            [
                Some((profile.idle_motion.as_str(), 1.0, "offhand idle")),
                profile
                    .moving_motion
                    .as_ref()
                    .map(|(name, speed)| (name.as_str(), *speed, "offhand moving")),
                profile
                    .sprint_motion
                    .as_ref()
                    .map(|(name, speed)| (name.as_str(), *speed, "offhand sprint")),
            ],
        );
        let idle =
            idle.ok_or_else(|| format!("offhand idle '{}' unavailable", profile.idle_motion))?;
        let idle = sample_clip(skeleton, &idle, 0.0);
        let item_attach =
            item_attachment(profile.item_attach).ok_or("invalid left item attachment")?;
        let idle_attachment = posed_bone(skeleton, &idle, anchor) * item_attach;
        Ok(Self {
            anchor,
            branch,
            arm,
            ik_globals: if arm.is_some() {
                vec![Mat4::IDENTITY; skeleton.bone_count()]
            } else {
                Vec::new()
            },
            item_attach,
            idle_attachment,
            mask,
            sampled: idle.clone(),
            idle,
            moving,
            sprint,
            active: false,
            gait: 0.0,
        })
    }

    fn apply(&mut self, skeleton: &Skeleton, pose: &mut LocalPose, movement: GripMovement) {
        gwe_anim::blend_masked(pose, &self.idle, 1.0, &self.mask);
        if self.gait > 0.0 {
            let clip = if movement.sprint {
                self.sprint.as_ref().or(self.moving.as_ref())
            } else {
                self.moving.as_ref()
            };
            if let Some(clip) = clip {
                sample_clip_into(
                    skeleton,
                    clip,
                    movement.phase * clip.duration,
                    TimeWrap::Loop,
                    &mut self.sampled,
                );
                gwe_anim::blend_masked(pose, &self.sampled, self.gait, &self.mask);
            }
        }
    }

    fn frame_in_left_slot(
        &mut self,
        skeleton: &Skeleton,
        pose: &mut LocalPose,
        hands_camera: Mat4,
        aim: f32,
    ) {
        // Position the idle reference in the left of the view. Clip motion is
        // sampled relative to that reference, including its grip and rotation.
        let position = (hands_camera * self.idle_attachment).w_axis.truncate();
        let depth = -position.z;
        if depth <= 0.05 {
            return;
        }
        let target = Vec3::new(
            (-0.52 - 0.13 * aim) * depth,
            (-0.27 + 0.03 * aim) * depth,
            position.z,
        );
        let turn = Quat::from_rotation_arc(position.normalize(), target.normalize());
        let parent = skeleton.bones()[self.branch]
            .parent
            .map_or(Mat4::IDENTITY, |index| posed_bone(skeleton, pose, index));
        let parent_camera = hands_camera * parent;
        // Pivot about the camera to preserve the angle between the player's eye
        // and the authored grip. Translating sideways would put the sleeve in
        // front of the device.
        let local = parent_camera.inverse()
            * Mat4::from_quat(turn)
            * parent_camera
            * pose.bones[self.branch].to_mat4();
        if local.is_finite() {
            pose.bones[self.branch] = gwe_anim::Transform::from_mat4(&local);
            self.fit_arm(skeleton, pose, hands_camera);
        }
    }

    fn fit_arm(&mut self, skeleton: &Skeleton, pose: &mut LocalPose, hands_camera: Mat4) {
        let Some((upper, lower)) = self.arm else {
            return;
        };
        let wrist = posed_bone(skeleton, pose, self.anchor);
        let target = wrist.w_axis.truncate();
        let wrist_camera = hands_camera.transform_point3(target);
        let scale = hands_camera.x_axis.truncate().length();
        let camera_to_hands = hands_camera.inverse();
        if !camera_to_hands.is_finite() {
            return;
        }
        // Pull the shoulder back below the frame and point the elbow down and
        // out. Keep the authored wrist target and solve with the original
        // upper-arm and forearm lengths.
        let shoulder_camera = wrist_camera + Vec3::new(-0.04, -0.29, 0.25) * scale;
        let pole_camera = shoulder_camera + Vec3::new(-0.19, -0.27, -0.06) * scale;
        let shoulder = camera_to_hands.transform_point3(shoulder_camera);
        let pole = camera_to_hands.transform_point3(pole_camera);
        let parent = skeleton
            .parent(upper)
            .map_or(Mat4::IDENTITY, |index| posed_bone(skeleton, pose, index));
        let shoulder_local = parent.inverse().transform_point3(shoulder);
        if !shoulder_local.is_finite() {
            return;
        }
        let previous = std::mem::replace(&mut pose.bones[upper].translation, shoulder_local);
        if gwe_anim::solve_two_bone_ik_with(
            skeleton,
            pose,
            upper,
            lower,
            self.anchor,
            target,
            pole,
            1.0,
            &mut self.ik_globals,
        ) {
            let forearm = posed_bone(skeleton, pose, lower);
            pose.bones[self.anchor].rotation =
                gwe_anim::Transform::from_mat4(&(forearm.inverse() * wrist)).rotation;
        } else {
            pose.bones[upper].translation = previous;
        }
    }
}

fn posed_bone(skeleton: &Skeleton, pose: &LocalPose, bone: usize) -> Mat4 {
    let mut transform = pose.bones[bone].to_mat4();
    let mut parent = skeleton.bones()[bone].parent;
    while let Some(index) = parent {
        transform = pose.bones[index].to_mat4() * transform;
        parent = skeleton.bones()[index].parent;
    }
    transform
}

// Pivot the arm about the grip, then restore the authored wrist orientation.
// The weapon and every finger keep their attachment even through ADS blending.
fn lower_elbow(
    skeleton: &Skeleton,
    pose: &mut LocalPose,
    camera: Mat4,
    weight: f32,
    left: bool,
    swing_shoulder: bool,
) {
    let (hand_name, forearm_name, upper_name, side) = if left {
        ("l_hand", "l_forearm", "l_upperarm", -1.0)
    } else {
        ("r_hand", "r_forearm", "r_upperarm", 1.0)
    };
    let Some(wrist) = skeleton.find_bone(hand_name) else {
        return;
    };
    let Some(lower) = skeleton.parent(wrist) else {
        return;
    };
    let Some(upper) = skeleton.parent(lower) else {
        return;
    };
    if skeleton.find_bone(forearm_name) != Some(lower)
        || skeleton.find_bone(upper_name) != Some(upper)
    {
        return;
    }
    let hand = posed_bone(skeleton, pose, wrist);
    let pivot = hand.w_axis.truncate();
    let elbow = posed_bone(skeleton, pose, lower).w_axis.truncate();
    let Some(from) = (elbow - pivot).try_normalize() else {
        return;
    };
    let Some(to) = camera
        .inverse()
        .transform_vector3(Vec3::new(side * 0.52, -0.78, 0.35))
        .try_normalize()
    else {
        return;
    };
    let rotation = Quat::IDENTITY.slerp(Quat::from_rotation_arc(from, to), weight);
    let parent = skeleton
        .parent(upper)
        .map_or(Mat4::IDENTITY, |index| posed_bone(skeleton, pose, index));
    let delta = Mat4::from_rotation_translation(rotation, pivot - rotation * pivot);
    let local = parent.inverse() * delta * parent * pose.bones[upper].to_mat4();
    if !local.is_finite() {
        return;
    }
    pose.bones[upper] = gwe_anim::Transform::from_mat4(&local);
    let forearm = posed_bone(skeleton, pose, lower);
    if swing_shoulder {
        // A bent elbow can still point the cut end of the sleeve back
        // into view. Swing the upper arm around the new elbow while
        // preserving the entire forearm transform and both bone lengths.
        let upper_world = parent * local;
        let joint = forearm.w_axis.truncate();
        let shoulder = upper_world.w_axis.truncate();
        let back = camera.inverse().transform_vector3(Vec3::new(-side * 0.22, -0.34, 0.9));
        if let (Some(a), Some(b)) = ((shoulder - joint).try_normalize(), back.try_normalize()) {
            let turn = Quat::IDENTITY.slerp(Quat::from_rotation_arc(a, b), weight);
            let swung = Mat4::from_rotation_translation(turn, joint - turn * joint) * upper_world;
            pose.bones[upper] = gwe_anim::Transform::from_mat4(&(parent.inverse() * swung));
            pose.bones[lower] = gwe_anim::Transform::from_mat4(&(swung.inverse() * forearm));
        }
    }
    pose.bones[wrist].rotation =
        gwe_anim::Transform::from_mat4(&(forearm.inverse() * hand)).rotation;
}

/// Authored idle, ADS and moving grips attached to the weapon's final pose.
pub(super) struct HandsGrip {
    model: ViewModelModel,
    item_to_hands: Mat4,
    idle_to_hands: Mat4,
    stock_grip: Option<Vec3>,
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
    gait_weight: f32,
    sprint_weight: f32,
    weight: f32,
    uploaded: bool,
    left: Option<LeftGrip>,
    arm_framing: Option<Mat4>,
    grip_lock: bool,
    support_globals: Vec<Mat4>,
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
        let support_globals = vec![Mat4::IDENTITY; model.skeleton.bone_count()];
        Ok(Self {
            model,
            item_to_hands,
            idle_to_hands: item_to_hands,
            stock_grip: None,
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
            gait_weight: 0.0,
            sprint_weight: 0.0,
            hip,
            aim,
            weight: 0.0,
            uploaded: false,
            left: None,
            arm_framing: None,
            grip_lock: false,
            support_globals,
        })
    }

    // Shell-by-shell clips can animate lead_gun independently of the
    // gripping hand. Locate the stock neck behind the trigger in the weapon
    // mesh. Vertex positions have already been reflected for the renderer.
    pub(super) fn locate_stock(&mut self, weapon: &ViewModelModel) {
        if self.actions[Action::Insert as usize].is_none() {
            return;
        }
        let Some(trigger) = weapon.skeleton.find_bone("trigger") else { return };
        let mut sum = Vec3::ZERO;
        let mut count = 0;
        for v in &weapon.mesh.vertices {
            if v.bones[0] as usize == trigger {
                sum += Vec3::from_array(v.position);
                count += 1;
            }
        }
        if count > 0 {
            let center = HUD_ASSET_BASIS.transform_point3(sum / count as f32);
            self.stock_grip = Some(center + Vec3::new(0.0, 0.01, -0.052));
        }
    }

    fn palm(&self) -> Option<Vec3> {
        let skeleton = &self.model.skeleton;
        let joint = |name| {
            let bone = skeleton.find_bone(name)?;
            Some(posed_bone(skeleton, &self.pose, bone).w_axis.truncate())
        };
        // Midpoint across the curled middle finger and thumb.
        Some((joint("bip01_r_finger22")? + joint("r_finger01")?) * 0.5)
    }

    fn support_stock(&mut self, frame: ActionFrame) {
        if !matches!(
            frame.action,
            Action::Open | Action::OpenEmpty | Action::Insert | Action::InsertEmpty
                | Action::Close | Action::CloseEmpty
        ) {
            return;
        }
        let Some(stock) = self.stock_grip else { return };
        let skeleton = &self.model.skeleton;
        let Some(upper) = skeleton.find_bone("r_upperarm") else { return };
        let Some(parent) = skeleton.parent(upper) else { return };
        let Some(palm) = self.palm() else { return };
        let Some(item) = item_attachment(self.item_attach) else { return };
        let weapon = posed_bone(skeleton, &self.pose, self.anchor) * item;
        let shift = weapon.transform_point3(stock) - palm;
        let local = posed_bone(skeleton, &self.pose, parent).inverse().transform_vector3(shift);
        if local.is_finite() {
            self.pose.bones[upper].translation += local * frame.weight;
        }
    }

    pub(super) fn set_grip_lock(&mut self, enabled: bool) {
        self.grip_lock = enabled;
    }

    fn support_wrist(&self) -> Option<(usize, usize, usize, Mat4)> {
        let skeleton = &self.model.skeleton;
        let wrist = skeleton.find_bone("l_hand")?;
        let forearm = skeleton.find_bone("l_forearm")?;
        let upper = skeleton.find_bone("l_upperarm")?;
        let reference = posed_bone(skeleton, &self.pose, self.anchor).inverse()
            * posed_bone(skeleton, &self.pose, wrist);
        reference.is_finite().then_some((upper, forearm, wrist, reference))
    }

    fn stabilize_support(&mut self, (upper, forearm, wrist, reference): (usize, usize, usize, Mat4)) {
        let skeleton = &self.model.skeleton;
        let target = posed_bone(skeleton, &self.pose, self.anchor) * reference;
        let pole = posed_bone(skeleton, &self.pose, forearm).w_axis.truncate();
        if gwe_anim::solve_two_bone_ik_with(
            skeleton,
            &mut self.pose,
            upper,
            forearm,
            wrist,
            target.w_axis.truncate(),
            pole,
            1.0,
            &mut self.support_globals,
        ) {
            let local = posed_bone(skeleton, &self.pose, forearm).inverse() * target;
            if local.is_finite() {
                self.pose.bones[wrist].rotation = gwe_anim::Transform::from_mat4(&local).rotation;
            }
        }
    }

    pub(super) fn configure_left(
        &mut self,
        root: &str,
        profile: &GripProfile,
    ) -> Result<(), String> {
        let root = AssetRoot::open(root).map_err(|error| error.to_string())?;
        self.left = Some(LeftGrip::load(&root, &self.model, self.anchor, profile)?);
        Ok(())
    }

    pub(super) fn has_left_grip(&self) -> bool {
        self.left.is_some() && self.uploaded
    }

    pub(super) fn left_item_world(&self, weapon_world: Mat4) -> Option<Mat4> {
        let left = self
            .left
            .as_ref()
            .filter(|left| self.uploaded && left.active)?;
        let item = self.item_to_hands * self.model.global_bone(left.anchor) * left.item_attach;
        Some(weapon_world * hud_asset_transform(item))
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
        weapon_world: &mut Mat4,
        weight: f32,
        movement: GripMovement,
        dt: f32,
        visual: Option<WeaponVisualFrame>,
        hold_left: bool,
    ) -> Option<ActionFrame> {
        if !self.uploaded {
            return None;
        }
        let framing = super::primary_camera(renderer.views())
            .map(|camera| super::camera_world(&camera).inverse() * *weapon_world);
        let result = self
            .apply_frame_with_left(weight, movement, dt, visual, hold_left, framing)
            .and_then(|()| {
                if let Some(delta) = self.reload_motion(self.last_action) {
                    *weapon_world *= delta;
                }
                let instance = SkinnedInstance {
                    model: *weapon_world * hud_asset_transform(self.item_to_hands),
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

    // During a reload, let the authored wrist carry the whole weapon.
    // The usual inverse attachment would cancel this motion. Sample the
    // unblended action so gait and ADS cannot leak into the weapon root.
    fn reload_motion(&self, action: Option<ActionFrame>) -> Option<Mat4> {
        let frame = action?;
        if matches!(frame.action, Action::Shot | Action::AimShot) || frame.weight <= 0.0 {
            return None;
        }
        let wrist = posed_bone(&self.model.skeleton, &self.action_pose, self.anchor);
        let delta = self.idle_to_hands * wrist * item_attachment(self.item_attach)?;
        let (_, rotation, translation) = delta.to_scale_rotation_translation();
        let motion = Mat4::from_rotation_translation(
            Quat::IDENTITY.slerp(rotation.normalize(), frame.weight),
            translation * frame.weight,
        );
        motion.is_finite().then(|| hud_asset_transform(motion))
    }

    fn apply_frame_with_left(
        &mut self,
        weight: f32,
        movement: GripMovement,
        dt: f32,
        visual: Option<WeaponVisualFrame>,
        hold_left: bool,
        weapon_camera: Option<Mat4>,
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
        let mut left_moving = false;
        let left_changed = self.left.as_mut().is_some_and(|left| {
            let active = hold_left && visual.and_then(|frame| frame.reload).is_none();
            let previous_gait = left.gait;
            let target = if active && movement.grounded {
                ((speed - 0.15) / 0.85).clamp(0.0, 1.0) * (1.0 - weight * 0.8)
            } else {
                0.0
            };
            left.gait = approach(left.gait, target, step);
            left_moving = active && (previous_gait > 0.0 || left.gait > 0.0);
            std::mem::replace(&mut left.active, active) != active
        });
        let framing = weapon_camera;
        let framing_changed = match (self.arm_framing, framing) {
            (Some(before), Some(after)) => !before.abs_diff_eq(after, 1e-4),
            (before, after) => before != after,
        };
        let action_changed = action_changed || left_changed || framing_changed;
        self.gait_weight = approach(self.gait_weight, target, step);
        if !action_changed
            && self.weight == aim_weight
            && previous_gait == 0.0
            && self.gait_weight == 0.0
            && !left_moving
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
            let support = if self.grip_lock && action.is_none()
                && !self.left.as_ref().is_some_and(|left| left.active)
            {
                self.support_wrist()
            } else {
                None
            };
            self.apply_gait(movement.phase);
            blend(&mut self.pose, &self.gait_pose, self.gait_weight);
            if let Some(support) = support {
                self.stabilize_support(support);
            }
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
                self.support_stock(frame);
            }
        }
        if let Some(camera) = framing {
            let motion = self.reload_motion(action);
            let skeleton = &self.model.skeleton;
            let anchor = posed_bone(skeleton, &self.pose, self.anchor);
            if let Some(offset) = inverse_attachment(anchor, self.item_attach) {
                let rig = camera * motion.unwrap_or(Mat4::IDENTITY) * HUD_ASSET_BASIS * offset;
                // Keep the open support sleeve below the frame even at hip fire.
                // The detector has its own arm solver and needs the authored pose.
                if !self.left.as_ref().is_some_and(|left| left.active) {
                    lower_elbow(skeleton, &mut self.pose, rig, 1.0, true, true);
                }
                if let (Some(_), Some(frame)) = (motion, action) {
                    lower_elbow(skeleton, &mut self.pose, rig, frame.weight, false, true);
                } else if aim_weight > 0.0 {
                    lower_elbow(skeleton, &mut self.pose, rig, aim_weight, false, false);
                }
            }
        }
        if let Some(left) = self.left.as_mut().filter(|left| left.active) {
            let skeleton = &self.model.skeleton;
            left.apply(skeleton, &mut self.pose, movement);
            if let Some(weapon_camera) = framing {
                let anchor = posed_bone(skeleton, &self.pose, self.anchor);
                let item_to_hands = inverse_attachment(anchor, self.item_attach)
                    .ok_or("invalid hands attachment transform")?;
                left.frame_in_left_slot(
                    skeleton,
                    &mut self.pose,
                    weapon_camera * HUD_ASSET_BASIS * item_to_hands,
                    weight,
                );
            }
        }
        self.arm_framing = framing;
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

    fn apply_gait(&mut self, phase: f32) {
        let walk = self
            .moving
            .as_ref()
            .or(self.sprint.as_ref())
            .expect("gait has a clip");
        let sprint = self.sprint.as_ref().unwrap_or(walk);
        let first = if self.sprint_weight >= 1.0 {
            sprint
        } else {
            walk
        };
        sample_clip_into(
            &self.model.skeleton,
            first,
            phase * first.duration,
            TimeWrap::Loop,
            &mut self.gait_pose,
        );
        if self.sprint_weight > 0.0 && self.sprint_weight < 1.0 && !std::ptr::eq(walk, sprint) {
            sample_clip_into(
                &self.model.skeleton,
                sprint,
                phase * sprint.duration,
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

fn item_attachment(item: HudOffset) -> Option<Mat4> {
    let angles = Vec3::from_array(item.rot).map(f32::to_radians);
    let offset = Vec3::from_array(item.pos);
    (angles.is_finite() && offset.is_finite())
        .then(|| Mat4::from_rotation_translation(hpb_to_quat(angles), offset))
}

fn inverse_attachment(anchor: Mat4, item: HudOffset) -> Option<Mat4> {
    let inverse = (anchor * item_attachment(item)?).inverse();
    inverse.is_finite().then_some(inverse)
}

#[cfg(test)]
mod tests {
    use super::*;

    impl HandsGrip {
        fn apply_frame(
            &mut self,
            weight: f32,
            movement: GripMovement,
            dt: f32,
            visual: Option<WeaponVisualFrame>,
        ) -> Result<(), String> {
            self.apply_frame_with_left(weight, movement, dt, visual, false, None)
        }
    }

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
        let left = hands.model.skeleton.find_bone("l_hand").unwrap();
        let lower = hands.model.skeleton.find_bone("l_forearm").unwrap();
        let upper = hands.model.skeleton.find_bone("l_upperarm").unwrap();
        let original = hands.model.global_bone(left);
        hands.apply_frame_with_left(
            0.0, GripMovement::default(), 0.0, None, false, Some(weapon),
        ).unwrap();
        assert!(hands.model.global_bone(left).abs_diff_eq(original, 1e-4));
        let rig = weapon * HUD_ASSET_BASIS * hands.item_to_hands;
        let at = |i| rig * hands.model.global_bone(i).w_axis;
        assert!(at(lower).y < at(left).y);
        assert!(at(upper).y < at(lower).y && at(upper).z > at(lower).z);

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

        hands
            .apply_frame(1.0, GripMovement::default(), 0.0, None)
            .unwrap();
        let wrist = hands.model.skeleton.find_bone("r_hand").unwrap();
        let elbow = hands.model.skeleton.find_bone("r_forearm").unwrap();
        let grip = hands.model.global_bone(wrist);
        let offset = hands.item_to_hands;
        hands
            .apply_frame_with_left(
                1.0,
                GripMovement::default(),
                0.016,
                None,
                false,
                Some(weapon),
            )
            .unwrap();
        assert!(hands.model.global_bone(wrist).abs_diff_eq(grip, 1e-5));
        assert!(hands.item_to_hands.abs_diff_eq(offset, 1e-5));
        let arm = hands.model.global_bone(elbow).w_axis - grip.w_axis;
        let direction = (weapon * HUD_ASSET_BASIS * offset * arm)
            .truncate()
            .normalize();
        assert!(direction.y < -0.7 && direction.x > 0.4, "{direction:?}");
        hands
            .apply_frame(0.0, GripMovement::default(), 0.0, None)
            .unwrap();
        assert_eq!(hands.model.palette, hip);

        assert!(hands.moving.is_some(), "moving clip must be available");
        assert!(hands.sprint.is_some(), "sprint clip must be available");
        let run = GripMovement {
            speed: 4.4,
            phase: 0.25,
            grounded: true,
            sprint: false,
        };
        for _ in 0..10 {
            hands.apply_frame(0.0, run, 1.0 / 60.0, None).unwrap();
        }
        let running = hands.model.palette.clone();
        assert_eq!(hands.gait_weight, 1.0);
        assert_ne!(running, hip);
        hands.apply_frame(0.0, run, 0.0, None).unwrap();
        assert_eq!(hands.model.palette, running);

        hands.apply_frame(0.0, run, 1.0 / 60.0, None).unwrap();
        assert_eq!(hands.model.palette, running, "repeated phase samples the same pose");
        let later = GripMovement { phase: 0.5, ..run };
        hands.apply_frame(0.0, later, 1.0 / 60.0, None).unwrap();
        assert_ne!(hands.model.palette, running);

        // A moving support wrist stays closer to its authored weapon-space grip.
        let relative = |hands: &HandsGrip| {
            let mount = hands.model.global_bone(hands.anchor);
            mount.inverse().transform_point3(hands.model.global_bone(left).w_axis.truncate())
        };
        let unlocked = relative(&hands);
        let reference = posed_bone(&hands.model.skeleton, &hands.hip, hands.anchor)
            .inverse()
            .transform_point3(posed_bone(&hands.model.skeleton, &hands.hip, left).w_axis.truncate());
        hands.set_grip_lock(true);
        hands.apply_frame(0.0, later, 1.0 / 60.0, None).unwrap();
        assert!(relative(&hands).distance(reference) <= unlocked.distance(reference) + 1e-4);
        hands.set_grip_lock(false);

        // A sprint changes the clip without resetting the normalized phase.
        let sprint = GripMovement {
            speed: 8.5,
            sprint: true,
            ..run
        };
        hands.apply_frame(0.0, sprint, 0.0, None).unwrap();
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
        let air = GripMovement {
            grounded: false,
            ..sprint
        };
        for _ in 0..10 {
            hands.apply_frame(0.0, air, 1.0 / 60.0, None).unwrap();
        }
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
            instance: None,
            shots: Default::default(),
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
    fn reload_carries_weapon_with_wrist_and_returns_to_idle() {
        let root = std::path::Path::new("D:/Games/GlobalWarRust");
        if !root.join("gamedata/meshes").is_dir() {
            return;
        }
        for (section, animation) in [
            ("wpn_ak74_n", ReloadAnimation::Standard),
            ("wpn_mp153_bas", ReloadAnimation::Open),
            ("wpn_mp153_bas", ReloadAnimation::Insert),
            ("wpn_mp153_m1", ReloadAnimation::Insert),
        ] {
            let profile = super::super::HudProfiles::from_configs(
                root,
                &super::super::HudProfileRequest {
                    suit: Some("actor"),
                    right_item: Some(section),
                    left_item: None,
                },
            )
            .grip
            .expect("separate hands");
            let mut hands = HandsGrip::load(root.to_str().unwrap(), &profile).unwrap();
            let weapon = ViewModelModel::load(root.to_str().unwrap(), &profile.weapon_visual).unwrap();
            hands.locate_stock(&weapon);
            let idle = hud_asset_transform(hands.item_to_hands);
            let mut moved = false;
            for tick in [20, 40, 60, 80, 100] {
                let visual = WeaponVisualFrame {
                    tick,
                    fraction: 0.0,
                    tick_seconds: 1.0 / 60.0,
                    epoch: 0,
                    instance: None,
                    shots: Default::default(),
                    shot_tick: None,
                    reload: Some(crate::weapon_app::VisualReload {
                        started: 0,
                        ends: 120,
                        empty: true,
                        animation,
                    }),
                };
                hands.apply_frame(0.0, GripMovement::default(), 0.0, Some(visual)).unwrap();
                let delta = hands.reload_motion(hands.last_action).expect("reload motion");
                moved |= !delta.abs_diff_eq(Mat4::IDENTITY, 1e-3);
                let rig = delta * hud_asset_transform(hands.item_to_hands);
                assert!(rig.abs_diff_eq(idle, 1e-4), "{section} at {tick}");
                let original: Vec<_> = (0..hands.model.skeleton.bone_count())
                    .map(|index| hands.model.global_bone(index))
                    .collect();
                hands.apply_frame_with_left(
                    0.0, GripMovement::default(), 0.0, Some(visual), false, Some(Mat4::IDENTITY),
                ).unwrap();
                if animation != ReloadAnimation::Standard {
                    let palm = hands.item_to_hands.transform_point3(hands.palm().unwrap());
                    // Both MP-153 variants share the same stock geometry.
                    let neck = Vec3::new(0.047, -0.086, 0.132);
                    assert!(palm.distance(neck) < 0.01, "{section} at {tick}: {palm:?}");
                }
                for side in ["l", "r"] {
                    let bone = |name: &str| {
                        hands.model.skeleton.find_bone(&format!("{side}_{name}")).unwrap()
                    };
                    let wrist = bone("hand");
                    let elbow = bone("forearm");
                    let shoulder = bone("upperarm");
                    let at = |i| hands.model.global_bone(i).w_axis;
                    assert!(hands.model.global_bone(wrist).abs_diff_eq(original[wrist], 1e-4));
                    let to_camera = rig * HUD_ASSET_BASIS;
                    assert!((to_camera * (at(elbow) - at(wrist))).y < 0.0);
                    assert!((to_camera * (at(shoulder) - at(elbow))).z > 0.0);
                }
            }
            assert!(moved, "{section}");
            hands.apply_frame(0.0, GripMovement::default(), 0.0, None).unwrap();
            assert!(hands.reload_motion(hands.last_action).is_none());
            assert!(hud_asset_transform(hands.item_to_hands).abs_diff_eq(idle, 1e-5));
        }
    }

    #[test]
    fn detector_follows_the_left_wrist_and_releases_it_for_reload() {
        let root = std::path::Path::new("D:/Games/GlobalWarRust");
        if !root.join("gamedata/meshes").is_dir() {
            return;
        }
        let profiles = super::super::HudProfiles::from_configs(
            root,
            &super::super::HudProfileRequest {
                suit: Some("actor"),
                right_item: Some("wpn_ak74_n"),
                left_item: Some("detector_simple"),
            },
        );
        let weapon = profiles.rig_local(gwe_items::hud::HudSlot::Right);
        let right = profiles.grip.expect("AK-74 HUD profile");
        let left = profiles.left_grip.expect("detector HUD profile");
        assert!(left.weapon_visual.contains("dev_diolator_detector_1_hud"));
        let root = root.to_str().unwrap();
        let mut hands = HandsGrip::load(root, &right).unwrap();
        hands.configure_left(root, &left).unwrap();
        hands.uploaded = true;
        let left_bone = hands.left.as_ref().unwrap().anchor;
        let right_bone = hands.model.skeleton.find_bone("r_hand").unwrap();
        let weapon_anchor = hands.model.global_bone(hands.anchor);
        let right_hand = hands.model.global_bone(right_bone);
        let left_original = hands.model.global_bone(left_bone);
        hands
            .apply_frame_with_left(0.0, GripMovement::default(), 0.0, None, true, Some(weapon))
            .unwrap();
        assert_eq!(hands.model.global_bone(hands.anchor), weapon_anchor);
        assert_eq!(hands.model.global_bone(right_bone), right_hand);
        let left_wrist = hands.model.global_bone(left_bone);
        assert_ne!(left_wrist, left_original);
        let hands_to_camera = weapon * hud_asset_transform(hands.item_to_hands);
        let projected_wrist = |index| {
            let native_bind = hands.model.skeleton.bind_global(index).w_axis;
            let camera = hands_to_camera * hands.model.palette[index] * HUD_ASSET_BASIS * native_bind;
            assert!(camera.z < 0.0, "HUD wrist must be in front of the camera");
            camera.x / -camera.z
        };
        assert!(projected_wrist(left_bone) < 0.0);
        assert!(projected_wrist(right_bone) > 0.0);

        let native_item = hands.item_to_hands * left_wrist * item_attachment(left.item_attach).unwrap();
        let expected = weapon * hud_asset_transform(native_item);
        assert_eq!(hands.left_item_world(weapon), Some(expected));
        assert!(
            expected.w_axis.x < 0.0,
            "the detector stays left of the view"
        );

        let mut visual = WeaponVisualFrame {
            tick: 20,
            tick_seconds: 1.0 / 60.0,
            fraction: 0.0,
            epoch: 0,
            instance: None,
            shots: Default::default(),
            shot_tick: None,
            reload: Some(crate::weapon_app::VisualReload {
                started: 0,
                ends: 120,
                empty: true,
                animation: ReloadAnimation::Standard,
            }),
        };
        hands
            .apply_frame_with_left(
                0.0,
                GripMovement::default(),
                1.0 / 60.0,
                Some(visual),
                true,
                Some(weapon),
            )
            .unwrap();
        assert!(hands.left_item_world(weapon).is_none());
        assert_eq!(hands.last_action.unwrap().action, Action::ReloadEmpty);
        visual.reload = None;
        hands
            .apply_frame_with_left(
                0.0,
                GripMovement::default(),
                1.0 / 60.0,
                Some(visual),
                true,
                Some(weapon),
            )
            .unwrap();
        assert_eq!(hands.left_item_world(weapon), Some(expected));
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
