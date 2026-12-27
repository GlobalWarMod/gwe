use glam::{Mat4, Vec3};
use gwe_anim::{AnimationClip, LocalPose, Skeleton, blend, sample_clip};
use gwe_assets::AssetRoot;
use gwe_assets_xray::omf::OmfFile;
use gwe_items::hud::HudOffset;
use gwe_render::{HudLayer, Renderer, SkinnedInstance};
use gwe_viewmodel::hpb_to_quat;

use super::VIEWMODEL_TINT;
use super::model::ViewModelModel;
use super::profile::GripProfile;

const SHARED_HANDS_MOTIONS: &str = "meshes/globalwar_weapons/wpn_hand_animations";

/// Authored idle and ADS grips, sampled once and blended only as aim changes.
pub(super) struct HandsGrip {
    model: ViewModelModel,
    item_to_hands: Mat4,
    item_attach: HudOffset,
    anchor: usize,
    hip: LocalPose,
    aim: Option<LocalPose>,
    pose: LocalPose,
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
        let paths = motion_paths(&root, &model.motion_refs);
        let mut hip = None;
        let mut aim = None;
        for path in paths {
            let Ok(bytes) = root.read(&path) else {
                continue;
            };
            let contains = |name: &str| {
                !name.is_empty()
                    && bytes
                        .windows(name.len())
                        .any(|part| part.eq_ignore_ascii_case(name.as_bytes()))
            };
            let hip_name = hip
                .is_none()
                .then_some(profile.idle_motion.as_str())
                .filter(|name| contains(name));
            let aim_name = profile
                .aim_idle_motion
                .as_deref()
                .filter(|name| aim.is_none() && contains(name));
            if hip_name.is_none() && aim_name.is_none() {
                continue;
            }
            let Ok(bank) = OmfFile::parse(&bytes) else {
                continue;
            };
            if let Some(name) = hip_name {
                hip = sample_grip(&bank, &model.skeleton, bone, name);
                if hip.is_some() {
                    log::info!("hands grip: loaded idle '{name}' from '{path}'");
                }
            }
            if let Some(name) = aim_name {
                aim = sample_grip(&bank, &model.skeleton, bone, name);
                if aim.is_some() {
                    log::info!("hands grip: loaded aim '{name}' from '{path}'");
                }
            }
            if hip.is_some() && (aim.is_some() || profile.aim_idle_motion.is_none()) {
                break;
            }
        }
        let hip = hip.ok_or_else(|| {
            format!(
                "hands idle '{}' unavailable for '{}'",
                profile.idle_motion, profile.hands_visual
            )
        })?;
        model.apply_skin_pose(&hip)?;
        let item_to_hands = inverse_attachment(model.global_bone(bone), profile.item_attach)
            .ok_or("invalid hands attachment transform")?;
        Ok(Self {
            model,
            item_to_hands,
            item_attach: profile.item_attach,
            anchor: bone,
            pose: hip.clone(),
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

    pub(super) fn update(&mut self, renderer: &mut Renderer, weapon_world: Mat4, weight: f32) {
        if !self.uploaded {
            return;
        }
        let result = self.apply_aim_weight(weight).and_then(|()| {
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
        }
    }

    fn apply_aim_weight(&mut self, weight: f32) -> Result<(), String> {
        let Some(aim) = self.aim.as_ref().filter(|_| self.weight != weight) else {
            return Ok(());
        };
        self.pose.bones.copy_from_slice(&self.hip.bones);
        blend(&mut self.pose, aim, weight);
        self.model.apply_skin_pose(&self.pose)?;
        self.item_to_hands =
            inverse_attachment(self.model.global_bone(self.anchor), self.item_attach)
                .ok_or("invalid hands attachment transform")?;
        self.weight = weight;
        Ok(())
    }
}

fn sample_grip(bank: &OmfFile, skeleton: &Skeleton, bone: usize, alias: &str) -> Option<LocalPose> {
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
    Some(sample_clip(&skeleton, &clip, 0.0))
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
    fn ak74_grip_tracks_the_item_through_the_ads_blend() {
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
                .apply_aim_weight(weight)
                .expect("valid interpolated pose");
            let hand_world = weapon * hands.item_to_hands;
            assert!(
                (hand_world * hands.model.global_bone(hands.anchor) * item)
                    .abs_diff_eq(weapon, 1e-5)
            );
            assert!(hands.model.palette.iter().all(|bone| bone.is_finite()));
        }
        assert_eq!(hands.model.palette, hip);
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
