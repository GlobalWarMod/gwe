use std::collections::BTreeMap;

use gwe_anim::{AnimationClip, Skeleton, SAMPLE_FPS};
use gwe_assets::AssetRoot;
use gwe_assets_xray::OmfFile;
use gwe_configs::cover_profiles::CoverProfile;

const BANK: &str = "actors/stalker_smart_cover_animation";

#[derive(Default)]
pub(crate) struct CoverAnimations(BTreeMap<CoverProfile, CoverClips>);

pub(crate) struct CoverClips {
    enter: AnimationClip,
    hold: AnimationClip,
    expose: AnimationClip,
    aim: AnimationClip,
    fire: AnimationClip,
    conceal: AnimationClip,
    reload: AnimationClip,
}

impl CoverAnimations {
    pub(super) fn load(root: &AssetRoot, motion_refs: &[String], skeleton: &Skeleton) -> Self {
        let Some(reference) = motion_refs
            .iter()
            .map(|name| name.replace('\\', "/").to_ascii_lowercase())
            .find(|name| name.strip_suffix(".omf").unwrap_or(name) == BANK)
        else {
            return Self::default();
        };
        let resource = format!(
            "meshes/{}.omf",
            reference.strip_suffix(".omf").unwrap_or(&reference)
        );
        let Ok(bytes) = root.read(&resource) else {
            log::warn!("npc SmartCover: missing {resource}");
            return Self::default();
        };
        let Ok(OmfFile {
            smparams: Some(params),
            motions: Some(motions),
            ..
        }) = OmfFile::parse(&bytes)
        else {
            log::warn!("npc SmartCover: invalid motion bank {resource}");
            return Self::default();
        };
        let mut mapped = skeleton.clone();
        if mapped.apply_smparams(&params) != skeleton.bone_count() {
            log::warn!("npc SmartCover: incompatible skeleton in {resource}");
            return Self::default();
        }
        let decode = |name| {
            let motion = motions.motions.iter().find(|m| m.name == name)?;
            AnimationClip::from_motion_chunk_with_params(motion, Some(&params), &mapped)
                .ok()
                .filter(|clip| clip.track_count() == skeleton.bone_count())
        };
        let profiles = CoverProfile::ALL.into_iter().filter_map(|profile| {
            let names = profile.motions();
            let clips = (|| {
                Some(CoverClips {
                    enter: decode(names.enter)?,
                    hold: decode(names.hold)?,
                    expose: decode(names.expose)?,
                    aim: decode(names.aim)?,
                    fire: decode(names.fire)?,
                    conceal: decode(names.conceal)?,
                    reload: decode(names.reload)?,
                })
            })();
            if clips.is_none() {
                log::warn!("npc SmartCover: incomplete {profile:?} motion set in {resource}");
            }
            clips.map(|clips| (profile, clips))
        });
        Self(profiles.collect())
    }

    pub(crate) fn get(&self, profile: CoverProfile) -> Option<&CoverClips> {
        self.0.get(&profile)
    }
}

impl CoverClips {
    /// Resolve a visual action from elapsed simulation time, preserving its
    /// phase when an actor becomes visible halfway through a hold.
    pub(crate) fn sample(
        &self,
        held: f32,
        reload: Option<f32>,
        shot: Option<f32>,
    ) -> (&AnimationClip, f32) {
        let duration = |clip: &AnimationClip| clip.duration / clip.speed.max(0.01);
        let once = |clip: &AnimationClip, elapsed: f32| {
            (elapsed * clip.speed.max(0.01)).min((clip.duration - 1. / SAMPLE_FPS).max(0.0))
        };
        if let Some(reload) = reload {
            return (&self.reload, once(&self.reload, reload));
        }
        if let Some(shot) = shot {
            let aim_duration = 0.1;
            let mut step = shot;
            for (clip, real_duration) in [
                (&self.expose, duration(&self.expose)),
                (&self.fire, duration(&self.fire)),
                (&self.aim, aim_duration),
                (&self.conceal, duration(&self.conceal)),
            ] {
                if step < real_duration {
                    return (clip, once(clip, step));
                }
                step -= real_duration;
            }
        }
        let entering = duration(&self.enter);
        if held < entering {
            return (&self.enter, once(&self.enter, held));
        }
        (
            &self.hold,
            ((held - entering) * self.hold.speed.max(0.01)).rem_euclid(self.hold.duration),
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use gwe_anim::{sample_skinning_actor, ActorAnim, PoseScratch};
    use gwe_assets_xray::ogf::OgfFile;

    #[test]
    fn real_cover_animation_samples_entry_hold_and_fallback() {
        let local = std::path::Path::new(r"C:\Games\stalker\GW\GlobalWar");
        let archive = std::path::Path::new(r"D:\Games\GlobalWarRust");
        let Some(path) = [local, archive].into_iter().find(|p| p.exists()) else {
            eprintln!("skip: real SmartCover assets are unavailable");
            return;
        };
        let root = AssetRoot::open(path).unwrap();
        let data = root.read(super::super::HERO_OGF).unwrap();
        let mut ogf = OgfFile::parse(&data).unwrap();
        let skeleton = Skeleton::from_ogf(&ogf).unwrap();
        let bank = CoverAnimations::load(&root, &ogf.motion_refs, &skeleton);
        let mut a = Vec::new();
        let mut b = Vec::new();
        let mut scratch = PoseScratch::new();
        for profile in CoverProfile::ALL {
            let clips = bank
                .get(profile)
                .unwrap_or_else(|| panic!("missing {profile:?} motion set"));
            let (enter, enter_time) = clips.sample(0., None, None);
            let held = enter.duration / enter.speed.max(0.01) + 0.1;
            let (hold, hold_time) = clips.sample(held, None, None);
            assert_eq!(enter.name, profile.motions().enter);
            assert_eq!(hold.name, profile.motions().hold);
            assert_eq!(
                clips.sample(held, Some(0.), None).0.name,
                profile.motions().reload
            );
            assert_eq!(
                clips.sample(held, None, Some(0.)).0.name,
                profile.motions().expose
            );
            for (clip, time, out) in [(enter, enter_time, &mut a), (hold, hold_time, &mut b)] {
                sample_skinning_actor(
                    &ActorAnim {
                        skeleton: &skeleton,
                        clip,
                        time,
                        fade_clip: None,
                        fade_time: 0.0,
                        fade: 0.0,
                    },
                    &mut scratch,
                    out,
                );
            }
            assert_eq!(a.len(), skeleton.bone_count());
            assert!(a.iter().chain(&b).all(|m| m.is_finite()));
            assert_ne!(a, b, "{profile:?} entry and hold");
        }
        ogf.motion_refs.clear();
        assert!(CoverAnimations::load(&root, &ogf.motion_refs, &skeleton)
            .get(CoverProfile::LowWall)
            .is_none());
    }
}
