use gwe_anim::{blend, sample_clip_into, AnimationClip, LocalPose, Skeleton, TimeWrap};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::OgfFile;
use gwe_assets_xray::omf::OmfFile;
use gwe_assets_xray::skeleton::{MotionSet, SmParams};

use super::hands::ActionFrame;
use super::model::{ViewModelModel, SCOPE_BONE};
use super::profile::GripProfile;
use gwe_items::hud::HudAction;

pub(super) struct WeaponParts {
    clips: [Option<AnimationClip>; HudAction::COUNT],
    rest: LocalPose,
    sampled: LocalPose,
    pose: LocalPose,
    protected: Vec<bool>,
    previous: Option<ActionFrame>,
}

impl WeaponParts {
    pub(super) fn load(
        root_path: &str,
        model: &ViewModelModel,
        profile: &GripProfile,
        laser_bone: Option<&str>,
    ) -> Option<Self> {
        let root = AssetRoot::open(root_path).ok()?;
        let aliases = profile
            .action_motions
            .each_ref()
            .map(|alias| alias.as_ref().map(|a| a.item.as_str()));
        let mut clips = std::array::from_fn(|_| None);
        let mut fill = |set: &MotionSet, params: Option<&SmParams>| {
            let mut skeleton = model.skeleton.clone();
            if let Some(params) = params {
                skeleton.apply_smparams(params);
            }
            for (slot, alias) in clips.iter_mut().zip(aliases) {
                if slot.is_some() {
                    continue;
                }
                let Some(alias) = alias else { continue };
                let find = |name: &str| {
                    set.motions
                        .iter()
                        .find(|motion| motion.name.eq_ignore_ascii_case(name))
                };
                let motion =
                    find(alias).or_else(|| (1..=8).find_map(|i| find(&format!("{alias}{i}"))));
                if let Some(motion) = motion {
                    *slot = AnimationClip::from_motion_chunk_with_params(motion, params, &skeleton)
                        .ok();
                }
            }
            clips
                .iter()
                .zip(aliases)
                .all(|(clip, alias)| clip.is_some() || alias.is_none())
        };
        let mut complete = false;
        for reference in &model.motion_refs {
            let reference = reference.replace('\\', "/");
            let path = if reference.to_ascii_lowercase().ends_with(".omf") {
                format!("meshes/{reference}")
            } else {
                format!("meshes/{reference}.omf")
            };
            let Ok(bytes) = root.read(&path) else {
                continue;
            };
            let Ok(bank) = OmfFile::parse(&bytes) else {
                continue;
            };
            if let Some(set) = &bank.motions {
                complete = fill(set, bank.smparams.as_ref());
                if complete {
                    break;
                }
            }
        }
        if !complete {
            if let Ok(bytes) = root.read(&model.virtual_path) {
                if let Ok(ogf) = OgfFile::parse(&bytes) {
                    if let Some(set) = &ogf.motions {
                        fill(set, ogf.smparams.as_ref());
                    }
                }
            }
        }
        if clips.iter().all(Option::is_none) {
            return None;
        }
        for clip in clips.iter().flatten() {
            log::info!("weapon parts: loaded '{}'", clip.name);
        }
        let rest = LocalPose::bind(&model.skeleton);
        Some(Self {
            clips,
            protected: protected_bones(&model.skeleton, laser_bone),
            sampled: rest.clone(),
            pose: rest.clone(),
            rest,
            previous: None,
        })
    }

    pub(super) fn update(
        &mut self,
        model: &mut ViewModelModel,
        frame: Option<ActionFrame>,
    ) -> Result<(), String> {
        let frame = frame.filter(|frame| self.clips[frame.action as usize].is_some());
        if self.previous == frame {
            return Ok(());
        }
        if let Some(frame) = frame {
            let clip = self.clips[frame.action as usize]
                .as_ref()
                .expect("clip checked");
            if self.previous.map(|previous| previous.action) != Some(frame.action) {
                log::info!("weapon parts: playing '{}'", clip.name);
            }
            sample_clip_into(
                &model.skeleton,
                clip,
                frame.phase * clip.duration,
                TimeWrap::Clamp,
                &mut self.sampled,
            );
            self.pose.bones.copy_from_slice(&self.rest.bones);
            blend(&mut self.pose, &self.sampled, frame.weight);
            for (i, &protected) in self.protected.iter().enumerate() {
                if protected {
                    self.pose.bones[i] = self.rest.bones[i];
                }
            }
            model.apply_skin_pose(&self.pose)?;
        } else {
            model.apply_skin_pose(&self.rest)?;
        }
        self.previous = frame;
        Ok(())
    }
}

/// Keep every ancestor of the sight, muzzle and laser fixed. The same
/// camera-relative endpoints can be used before the shot and after its pose
/// is displayed. Mechanisms on sibling branches remain animated.
fn protected_bones(skeleton: &Skeleton, laser_bone: Option<&str>) -> Vec<bool> {
    let bones = skeleton.bones();
    let mut protected: Vec<_> = bones.iter().map(|bone| bone.parent.is_none()).collect();
    let names = [SCOPE_BONE, "wpn_scope_2", "dot"]
        .into_iter()
        .chain(crate::weapon_app::muzzle::MUZZLE_BONES.iter().copied())
        .chain(laser_bone);
    for name in names {
        let mut next = skeleton.find_bone(name);
        while let Some(index) = next {
            if protected[index] {
                break;
            }
            protected[index] = true;
            next = bones[index].parent;
        }
    }
    protected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewmodel_app::{HudProfileRequest, HudProfiles};
    use gwe_items::hud::HudAction as Action;
    use std::path::Path;

    #[test]
    fn ak74_moves_the_magazine_and_keeps_muzzle_and_sight_fixed() {
        let root = Path::new("D:/Games/GlobalWarRust");
        if !root.join("gamedata/meshes").is_dir() {
            return;
        }
        let profiles = HudProfiles::from_configs(
            root,
            &HudProfileRequest {
                suit: Some("actor"),
                right_item: Some("wpn_ak74_n"),
                left_item: None,
            },
        );
        let profile = profiles.grip.expect("AK-74 HUD profile");
        let mut model =
            ViewModelModel::load(root.to_str().unwrap(), &profile.weapon_visual).unwrap();
        let mut parts = WeaponParts::load(root.to_str().unwrap(), &model, &profile, None)
            .expect("weapon OMF clips");
        let magazine = model.skeleton.find_bone("magazin").expect("AK-74 magazine");
        let magazine_rest = model.global_bone(magazine);
        let scope = model.skeleton.find_bone(SCOPE_BONE).unwrap();
        let muzzle = model.skeleton.find_bone("muzzle").unwrap();
        let sight_rest = model.global_bone(scope);
        let muzzle_rest = model.global_bone(muzzle);
        let mut moved = false;
        for i in 1..10 {
            parts
                .update(
                    &mut model,
                    Some(ActionFrame {
                        action: Action::ReloadEmpty,
                        phase: i as f32 / 10.0,
                        weight: 1.0,
                    }),
                )
                .unwrap();
            moved |= !model.global_bone(magazine).abs_diff_eq(magazine_rest, 1e-4);
            assert!(model.global_bone(scope).abs_diff_eq(sight_rest, 1e-5));
            assert!(model.global_bone(muzzle).abs_diff_eq(muzzle_rest, 1e-5));
        }
        assert!(moved, "the paired reload clip moves the magazine");
        parts.update(&mut model, None).unwrap();
        assert!(model.global_bone(magazine).abs_diff_eq(magazine_rest, 1e-5));
        let bolt = model.skeleton.find_bone("zatvor").expect("AK-74 bolt");
        let bolt_rest = model.global_bone(bolt);
        for action in [Action::Shot, Action::ClearJam] {
            let frame_count = parts.clips[action as usize]
                .as_ref()
                .expect("paired item action")
                .key_len;
            let mut moved = false;
            for i in 0..frame_count {
                parts
                    .update(
                        &mut model,
                        Some(ActionFrame {
                            action,
                            phase: i as f32 / frame_count as f32,
                            weight: 1.0,
                        }),
                    )
                    .unwrap();
                moved |= !model.global_bone(bolt).abs_diff_eq(bolt_rest, 1e-4);
                assert!(model.global_bone(scope).abs_diff_eq(sight_rest, 1e-5));
                assert!(model.global_bone(muzzle).abs_diff_eq(muzzle_rest, 1e-5));
            }
            assert!(moved, "{action:?} moves the bolt");
            parts.update(&mut model, None).unwrap();
            assert!(model.global_bone(bolt).abs_diff_eq(bolt_rest, 1e-5));
        }
    }
}
