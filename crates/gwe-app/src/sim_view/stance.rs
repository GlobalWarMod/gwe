//! Horizontal stance correction for marked, nearby local locomotion clips.
//! Work on separate skinning matrices so cached poses are never contaminated.
use super::{SimPose, WorldView};
use glam::{Mat4, Vec3};
use gwe_anim::{
    layers::{layer_clip, sample_view_pose_into, LayeredScratch},
    pose::{compute_global_matrices, compute_skin_matrices, LocalPose},
    AnimLibrary, Skeleton,
};

const LIMIT: usize = 8;
#[derive(Clone, Copy, PartialEq, Debug)]
struct Key {
    identity: (u32, u32),
    epoch: u32,
    foot: usize,
    clip: usize,
    start: f32,
}
#[derive(Clone, Copy)]
struct Lock {
    key: Key,
    frame: u64,
    point: Vec3,
}
fn anchor(old: Option<Lock>, key: Key, frame: u64, point: Vec3) -> Lock {
    let keep = old.filter(|x| {
        x.key == key
            && x.frame.checked_add(1) == Some(frame)
            && x.point.distance_squared(point) < 0.18 * 0.18
    });
    Lock {
        key,
        frame,
        point: keep.map_or(point, |x| x.point),
    }
}
#[derive(Default)]
pub(super) struct Batch {
    locks: [Option<Lock>; LIMIT],
    corrected: [Vec<Mat4>; LIMIT],
    scratch: LayeredScratch,
    pose: LocalPose,
    globals: Vec<Mat4>,
    feet: Option<[Option<usize>; 2]>,
}
impl Batch {
    pub(super) fn skin<'a>(&'a self, slot: usize, base: &'a [Mat4]) -> &'a [Mat4] {
        self.corrected
            .get(slot)
            .filter(|v| !v.is_empty())
            .map_or(base, Vec::as_slice)
    }
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply(
        &mut self,
        world: Option<&WorldView>,
        frame: u64,
        eye: Vec3,
        ids: &[usize],
        models: &[Mat4],
        poses: &[SimPose],
        skins: &[Vec<Mat4>],
        skeleton: &Skeleton,
        lib: &AnimLibrary,
        mask: &[f32],
    ) {
        let previous = std::mem::take(&mut self.locks);
        for skin in &mut self.corrected {
            skin.clear();
        }
        let Some(world) = world else { return };
        let feet = *self.feet.get_or_insert_with(|| {
            ["l_foot", "r_foot"]
                .map(|tag| skeleton.bones().iter().position(|b| b.name.contains(tag)))
        });
        for (i, &id) in ids.iter().take(LIMIT).enumerate() {
            let model = models[i];
            let dist = eye.distance(model.w_axis.truncate());
            if dist >= 12. {
                continue;
            }
            let Some(actor) = world.agent(id) else {
                continue;
            };
            let view = &poses[i];
            if !actor.grounded
                || !actor.alive
                || actor.history_reset
                || view.base.fade_clip.is_some()
            {
                continue;
            }
            let clip = layer_clip(lib, &view.base);
            let time = view.base.time;
            let Some((foot, start, end)) = clip.events.iter().find_map(|event| {
                let side = if event.name.eq_ignore_ascii_case("left foot") {
                    0
                } else if event.name.eq_ignore_ascii_case("right foot") {
                    1
                } else {
                    return None;
                };
                let foot = feet[side]?;
                let &(a, b) = event
                    .intervals
                    .iter()
                    .find(|&&(a, b)| a <= time && time < b)?;
                Some((foot, a, b))
            }) else {
                continue;
            };
            let Some(knee) = skeleton.bones()[foot].parent else {
                continue;
            };
            let Some(hip) = skeleton.bones()[knee].parent else {
                continue;
            };
            let key = Key {
                identity: actor.identity,
                epoch: actor.pair.epoch,
                foot,
                clip: clip as *const _ as usize,
                start,
            };
            let local = (skins[i][foot] * skeleton.bind_global(foot))
                .w_axis
                .truncate();
            let point = model.transform_point3(local);
            let lock = anchor(
                previous.iter().flatten().find(|x| x.key == key).copied(),
                key,
                frame,
                point,
            );
            self.locks[i] = Some(lock);
            let delta = (lock.point - point) * Vec3::new(1., 0., 1.);
            if delta.length_squared() < 1e-6 {
                continue;
            }
            let weight =
                ((end - time).min(time - start) * 20.).clamp(0., 1.) * ((12. - dist) / 4.).min(1.);
            let target = local + model.inverse().transform_vector3(delta);
            self.globals.resize(skeleton.bone_count(), Mat4::IDENTITY);
            sample_view_pose_into(lib, skeleton, view, mask, &mut self.scratch, &mut self.pose);
            compute_global_matrices(skeleton, &self.pose, &mut self.globals);
            let pole = self.globals[knee].w_axis.truncate();
            if gwe_anim::solve_two_bone_ik_with(
                skeleton,
                &mut self.pose,
                hip,
                knee,
                foot,
                target,
                pole,
                weight,
                &mut self.globals,
            ) {
                self.corrected[i].resize(skeleton.bone_count(), Mat4::IDENTITY);
                compute_skin_matrices(skeleton, &self.pose, &mut self.corrected[i]);
            }
        }
    }
}
#[test]
fn stance_releases_after_gap_teleport_or_identity_change() {
    let key = Key {
        identity: (1, 1),
        epoch: 2,
        foot: 3,
        clip: 4,
        start: 0.,
    };
    let old = Some(anchor(None, key, 1, Vec3::ZERO));
    let step = Vec3::X * 0.05;
    assert_eq!(anchor(old, key, 2, step).point, Vec3::ZERO);
    assert_eq!(anchor(old, key, 3, step).point, step);
    assert_eq!(anchor(old, key, 2, Vec3::X).point, Vec3::X);
    assert_eq!(
        anchor(
            old,
            Key {
                identity: (1, 2),
                ..key
            },
            2,
            step
        )
        .point,
        step
    );
}

#[test]
#[ignore = "requires installed NPC skeleton and marked walk clip"]
fn real_stance_reduces_horizontal_slip() {
    use crate::world_view::{AgentView, WorldViewStore};
    let root = std::env::var("GWE_TEST_ROOT").unwrap();
    let v = super::SimNpcView::load(&root, 1).unwrap();
    let sk = &v.model.skeleton;
    let lib = &v.model.library;
    let mask = v.layer_mask.weights();
    let mut view = SimPose::default();
    view.base.clip = gwe_anim::AnimState::Walk;
    let clip = layer_clip(lib, &view.base);
    let mark = clip
        .events
        .iter()
        .find(|e| e.name.eq_ignore_ascii_case("left foot"))
        .expect("left stance");
    let (a, b) = mark.intervals[0];
    view.base.time = (a + b) * 0.5;
    let mut skins = [Vec::new()];
    LayeredScratch::default().sample_view_skinning(lib, sk, &view, mask, &mut skins[0]);
    let foot = sk.find_bone("bip01_l_foot").unwrap();
    let ankle = |skin: &[Mat4]| (skin[foot] * sk.bind_global(foot)).w_axis.truncate();
    let base = ankle(&skins[0]);
    let mut batch = Batch::default();
    let mut world = WorldViewStore::new(1);
    let mut error = 0.;
    for i in 1..=4 {
        let w = world.publish(i, 0., 1, |_| {
            Some(AgentView {
                alive: true,
                grounded: true,
                ..Default::default()
            })
        });
        let shift = if i == 4 { Vec3::X * 0.04 } else { Vec3::ZERO };
        batch.apply(
            Some(w),
            i,
            Vec3::ZERO,
            &[0],
            &[Mat4::from_translation(shift)],
            &[view],
            &skins,
            sk,
            lib,
            mask,
        );
        error = (ankle(batch.skin(0, &skins[0])) + shift - base).length();
    }
    eprintln!("stance drift: 40 -> {:.2} mm", error * 1000.);
    assert!(error < 0.04);
    assert_eq!(ankle(&skins[0]), base);
}
