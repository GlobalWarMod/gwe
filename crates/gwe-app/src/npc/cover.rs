use std::collections::BTreeMap;

use glam::Mat4;
use gwe_anim::{
    sample_skinning_actor, ActorAnim, AnimationClip, PoseScratch, Skeleton, SAMPLE_FPS,
};
use gwe_assets::AssetRoot;
use gwe_assets_xray::OmfFile;
use gwe_configs::cover_profiles::CoverProfile;

const BANK: &str = "actors/stalker_smart_cover_animation";
const WOUNDED_BANK: &str = "actors/stalker_scripts_animation";
const WOUNDED_HOLD: &str = "wounded_3_idle_0";

pub(super) fn load_wounded(
    root: &AssetRoot,
    motion_refs: &[String],
    skeleton: &Skeleton,
) -> Option<AnimationClip> {
    let decode = || {
        let reference = motion_refs.iter().map(|name| name.replace('\\', "/").to_ascii_lowercase())
            .find(|name| name.strip_suffix(".omf").unwrap_or(name) == WOUNDED_BANK)?;
        let resource = format!("meshes/{}.omf", reference.strip_suffix(".omf").unwrap_or(&reference));
        let omf = OmfFile::parse(&root.read(&resource).ok()?).ok()?;
        let params = omf.smparams.as_ref()?;
        let motion = omf.motions.as_ref()?.motions.iter().find(|m| m.name == WOUNDED_HOLD)?;
        let mut mapped = skeleton.clone();
        if mapped.apply_smparams(params) != skeleton.bone_count() {
            return None;
        }
        AnimationClip::from_motion_chunk_with_params(motion, Some(params), &mapped).ok()
            .filter(|clip| clip.track_count() == skeleton.bone_count() && clip.duration > 0.0)
    };
    let clip = decode();
    if clip.is_none() {
        log::warn!("npc: no compatible {WOUNDED_HOLD} motion in {WOUNDED_BANK}");
    }
    clip
}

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
    fn preview_actions(&self) -> [(&'static str, &AnimationClip); PREVIEW_ACTIONS] {
        [
            ("enter", &self.enter),
            ("hold", &self.hold),
            ("expose", &self.expose),
            ("aim", &self.aim),
            ("fire", &self.fire),
            ("conceal", &self.conceal),
            ("reload", &self.reload),
        ]
    }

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

const PREVIEW_ACTIONS: usize = 7;

/// Diagnostic playback for decorative actor zero. The normal NPC upload
/// consumes the skinning palette produced here.
#[derive(Default)]
pub(super) struct Preview {
    step: usize,
    frozen: bool,
    elapsed: f32,
    sampled_time: f32,
    logged: Option<usize>,
    scratch: PoseScratch,
    arms: Option<super::weapon_arms::WeaponArms>,
}

impl Preview {
    pub(super) fn new(animations: &CoverAnimations, skeleton: &Skeleton) -> Result<Self, String> {
        for profile in CoverProfile::ALL {
            if animations.get(profile).is_none() {
                return Err(format!(
                    "npc SmartCover preview: missing {profile:?} motion set"
                ));
            }
        }
        let mut preview = Self {
            arms: super::weapon_arms::WeaponArms::new(skeleton),
            ..Self::default()
        };
        if let Ok(value) = std::env::var("GWE_SMARTCOVER_STEP") {
            preview.freeze(&value, animations)?;
        }
        Ok(preview)
    }

    // Freeze halfway through the requested clip, independent of frame rate.
    fn freeze(&mut self, value: &str, animations: &CoverAnimations) -> Result<(), String> {
        let count = PREVIEW_ACTIONS * CoverProfile::ALL.len();
        self.step = value.parse::<usize>().ok().filter(|&step| step < count)
            .ok_or_else(|| format!("GWE_SMARTCOVER_STEP expected 0..{count}"))?;
        let (_, _, clip) = self.action(animations);
        self.elapsed = 0.5 * clip.duration / clip.speed.max(0.01);
        self.frozen = true;
        Ok(())
    }

    pub(super) fn reloading(&self, animations: &CoverAnimations) -> bool {
        self.action(animations).1 == "reload"
    }

    fn action<'a>(
        &self,
        animations: &'a CoverAnimations,
    ) -> (CoverProfile, &'static str, &'a AnimationClip) {
        let profile = CoverProfile::ALL[self.step / PREVIEW_ACTIONS];
        let clips = animations
            .get(profile)
            .expect("validated preview motion set");
        let (action, clip) = clips.preview_actions()[self.step % PREVIEW_ACTIONS];
        (profile, action, clip)
    }

    pub(super) fn sample(
        &mut self,
        dt: f32,
        animations: &CoverAnimations,
        skeleton: &Skeleton,
        palette: &mut Vec<Mat4>,
    ) {
        let (_, action, clip) = self.action(animations);
        let minimum = if matches!(action, "hold" | "aim") {
            0.8
        } else {
            0.35
        };
        let duration = (clip.duration / clip.speed.max(0.01)).max(minimum);
        if self.elapsed >= duration {
            self.step = (self.step + 1) % (CoverProfile::ALL.len() * PREVIEW_ACTIONS);
            self.elapsed = 0.0;
        }
        let (_, action, clip) = self.action(animations);
        let clip_time = self.elapsed * clip.speed.max(0.01);
        self.sampled_time = if matches!(action, "hold" | "aim") {
            clip_time.rem_euclid(clip.duration.max(1.0 / SAMPLE_FPS))
        } else {
            clip_time.min((clip.duration - 1.0 / SAMPLE_FPS).max(0.0))
        };
        sample_skinning_actor(
            &ActorAnim {
                skeleton,
                clip,
                time: self.sampled_time / clip.speed.max(0.01),
                fade_clip: None,
                fade_time: 0.0,
                fade: 0.0,
            },
            &mut self.scratch,
            palette,
        );
        if let Some(arms) = &self.arms {
            arms.clear_head(skeleton, palette);
        }
        if !self.frozen {
            self.elapsed += dt.max(0.0);
        }
    }

    pub(super) fn log_uploaded(&mut self, animations: &CoverAnimations, palette: &[Mat4]) {
        if self.logged == Some(self.step) {
            return;
        }
        self.logged = Some(self.step);
        let (family, pose, clip) = self.action(animations);
        log::info!(
            "npc SmartCover preview: actor=0 family={family:?} pose={pose} clip={} t={:.3}s bones={} finite={}",
            clip.name,
            self.sampled_time,
            palette.len(),
            palette.iter().all(|matrix| matrix.is_finite())
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_assets_xray::ogf::OgfFile;

    #[test]
    #[ignore = "requires installed SmartCover and M16A2 assets"]
    fn grip_is_rigid_across_cover_animations() {
        let root = AssetRoot::open(std::env::var("GWE_TEST_ROOT").unwrap()).unwrap();
        let data = root.read(super::super::HERO_OGF).unwrap();
        let ogf = OgfFile::parse(&data).unwrap();
        let skeleton = Skeleton::from_ogf(&ogf).unwrap();
        let bank = CoverAnimations::load(&root, &ogf.motion_refs, &skeleton);
        let rifle = super::super::preview_weapon::PreviewWeapon::load(&root, &skeleton).unwrap();
        let mut palette = Vec::new();
        let mut preview = Preview::default();
        for step in 0..CoverProfile::ALL.len() * PREVIEW_ACTIONS {
            preview.freeze(&step.to_string(), &bank).unwrap();
            let middle = preview.elapsed;
            for fraction in [0.0, 0.5, 1.0, 1.5, 1.95] {
                preview.elapsed = middle * fraction;
                preview.sample(0.0, &bank, &skeleton, &mut palette);
                let grip = rifle.transform(&skeleton, &palette, preview.reloading(&bank));
                assert!(grip.is_finite() && (grip.determinant() - 1.).abs() < 0.001,
                    "invalid rifle basis at step {step}, sample {fraction}");
            }
        }
    }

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
        let mut preview = Preview::default();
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

            let names = profile.motions();
            for name in [
                names.enter,
                names.hold,
                names.expose,
                names.aim,
                names.fire,
                names.conceal,
                names.reload,
            ] {
                preview.sample(60.0, &bank, &skeleton, &mut a);
                let (sampled_profile, _, sampled_clip) = preview.action(&bank);
                assert_eq!(
                    (sampled_profile, sampled_clip.name.as_str()),
                    (profile, name)
                );
                assert_eq!(a.len(), skeleton.bone_count());
                assert!(a.iter().all(|matrix| matrix.is_finite()));
            }
        }
        preview.sample(60.0, &bank, &skeleton, &mut a);
        assert_eq!(preview.action(&bank).0, CoverProfile::LowWall);
        assert!(preview.freeze("42", &bank).is_err());
        preview.freeze("3", &bank).unwrap();
        preview.sample(60.0, &bank, &skeleton, &mut a);
        let frozen = a.clone();
        preview.sample(1.0, &bank, &skeleton, &mut a);
        assert_eq!(a, frozen);
        assert_eq!(preview.action(&bank).1, "aim");
        ogf.motion_refs.clear();
        assert!(CoverAnimations::load(&root, &ogf.motion_refs, &skeleton)
            .get(CoverProfile::LowWall)
            .is_none());
    }
}
