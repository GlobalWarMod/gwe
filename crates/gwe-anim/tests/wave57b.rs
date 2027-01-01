//! Wave 57B tests: A4 clip metadata, L3 layered body, L4 transition phase and
//! rate preservation, L5 directional clips. Real GlobalWar assets are used
//! when `D:\Games\GlobalWarRust` is present; deterministic synthetic data
//! covers every rule on its own as well.

use std::path::PathBuf;

use glam::{Mat4, Quat, Vec3};
use gwe_anim::{
    check_directional_clips, compute_global_matrices, measure_stance_travel, sample_clip,
    stride_rate, transfer_clip_phase, AnimClipSet, AnimEvent, AnimLibrary, AnimSignals, AnimState,
    AnimationClip, AnimationStateMachine, BoneTrack, ClipEndMode, ClipEventRange, ClipLayer,
    DirectionSelector, DirectionalClipSet, LayerMask, LayerProfile, LayeredAnimator,
    LayeredScratch, LocomotionDirection, LocomotionGait, PoseScratch, Skeleton, TimeWrap,
};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::{chunk_id, mt_type, OgfFile, OGF_FORMAT_VERSION};
use gwe_assets_xray::omf::OmfFile;
use gwe_assets_xray::skeleton::{SmBone, SmParams, SmPart};

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";

fn root() -> Option<AssetRoot> {
    let p = PathBuf::from(DATA_INSTALL);
    if p.join("gamedata").is_dir() {
        AssetRoot::open(p).ok()
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Synthetic chunk builders
// ---------------------------------------------------------------------------

fn chunk(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.extend_from_slice(&id.to_le_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

fn z(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}

fn qr_key(q: [f32; 4]) -> [u8; 8] {
    let mut b = [0u8; 8];
    for (i, v) in q.iter().enumerate() {
        let k = (v * 32767.0).round() as i16;
        b[i * 2..i * 2 + 2].copy_from_slice(&k.to_le_bytes());
    }
    b
}

fn ogf_bytes(bones: &[(&str, &str, [f32; 3], [f32; 3])]) -> Vec<u8> {
    let mut header = Vec::new();
    header.push(OGF_FORMAT_VERSION);
    header.push(mt_type::MT_SKELETON_ANIM);
    header.extend_from_slice(&0u16.to_le_bytes());
    for v in [0.0f32, 0.0, 0.0, 1.0, 1.0, 1.0] {
        header.extend_from_slice(&v.to_le_bytes());
    }
    for v in [0.0f32, 0.0, 0.0, 1.0] {
        header.extend_from_slice(&v.to_le_bytes());
    }
    let mut names = Vec::new();
    names.extend_from_slice(&(bones.len() as u32).to_le_bytes());
    for (name, parent, _, _) in bones {
        names.extend_from_slice(&z(name));
        names.extend_from_slice(&z(parent));
        for v in [
            1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.1, 0.1, 0.1,
        ] {
            names.extend_from_slice(&v.to_le_bytes());
        }
    }
    let mut ik = Vec::new();
    for (_, _, rot, tr) in bones {
        ik.extend_from_slice(&1u32.to_le_bytes());
        ik.extend_from_slice(&z("default_object"));
        ik.extend_from_slice(&[0u8; 112]);
        ik.extend_from_slice(&0u32.to_le_bytes());
        ik.extend_from_slice(&[0u8; 48]);
        ik.extend_from_slice(&[0u8; 20]);
        ik.extend_from_slice(&0.0f32.to_le_bytes());
        for v in rot {
            ik.extend_from_slice(&v.to_le_bytes());
        }
        for v in tr {
            ik.extend_from_slice(&v.to_le_bytes());
        }
        ik.extend_from_slice(&10.0f32.to_le_bytes());
        for _ in 0..3 {
            ik.extend_from_slice(&0.0f32.to_le_bytes());
        }
    }
    [
        chunk(chunk_id::OGF_HEADER, &header),
        chunk(chunk_id::OGF_S_BONE_NAMES, &names),
        chunk(chunk_id::OGF_S_IKDATA, &ik),
    ]
    .concat()
}

fn three_bone_ogf() -> OgfFile {
    let bytes = ogf_bytes(&[
        ("root", "", [0.0; 3], [0.0; 3]),
        ("mid", "root", [0.0; 3], [0.0, 1.0, 0.0]),
        ("tip", "mid", [0.0; 3], [0.0, 1.0, 0.0]),
    ]);
    OgfFile::parse(&bytes).expect("synthetic OGF")
}

/// One motion definition for the synthetic OMF builder.
struct DefSpec {
    name: &'static str,
    speed: f32,
    flags: u32,
    motion: u16,
    bone_or_part: u16,
}

fn smparams_bytes(bones: &[(&str, u32)], defs: &[DefSpec]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&4u16.to_le_bytes());
    p.extend_from_slice(&1u16.to_le_bytes());
    p.extend_from_slice(&z("default"));
    p.extend_from_slice(&(bones.len() as u16).to_le_bytes());
    for (name, slot) in bones {
        p.extend_from_slice(&z(name));
        p.extend_from_slice(&slot.to_le_bytes());
    }
    p.extend_from_slice(&(defs.len() as u16).to_le_bytes());
    for d in defs {
        p.extend_from_slice(&z(d.name));
        p.extend_from_slice(&d.flags.to_le_bytes());
        p.extend_from_slice(&d.bone_or_part.to_le_bytes());
        p.extend_from_slice(&d.motion.to_le_bytes());
        p.extend_from_slice(&d.speed.to_le_bytes());
        for v in [1.0f32, 0.0, 1.0] {
            p.extend_from_slice(&v.to_le_bytes());
        }
        p.extend_from_slice(&0u32.to_le_bytes());
    }
    p
}

fn rot_channel(rot: [f32; 4], init_t: [f32; 3]) -> Vec<u8> {
    let mut c = Vec::new();
    c.push(0x2);
    c.extend_from_slice(&qr_key(rot));
    for v in init_t {
        c.extend_from_slice(&v.to_le_bytes());
    }
    c
}

fn motion_payload(name: &str, key_len: u32, channels: &[Vec<u8>]) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(&z(name));
    m.extend_from_slice(&key_len.to_le_bytes());
    for c in channels {
        m.extend_from_slice(c);
    }
    m
}

fn complete_motion(name: &str, key_len: u32, phase: f32) -> Vec<u8> {
    let ident = [0.0, 0.0, 0.0, 1.0];
    let ch_root = rot_channel(ident, [0.0, 0.0, 0.0]);
    let ch_mid = rot_channel(ident, [0.0, 1.0, 0.0]);
    let ch_tip = rot_channel(ident, [phase, 0.5, 0.0]);
    motion_payload(name, key_len, &[ch_root, ch_mid, ch_tip])
}

fn synthetic_omf(defs: &[DefSpec], motions: &[Vec<u8>]) -> Vec<u8> {
    let sp = smparams_bytes(&[("root", 0), ("mid", 1), ("tip", 2)], defs);
    let mut set = Vec::new();
    set.extend_from_slice(&0u32.to_le_bytes());
    set.extend_from_slice(&4u32.to_le_bytes());
    set.extend_from_slice(&(motions.len() as u32).to_le_bytes());
    for (i, m) in motions.iter().enumerate() {
        set.extend_from_slice(&((i as u32) + 1).to_le_bytes());
        set.extend_from_slice(&(m.len() as u32).to_le_bytes());
        set.extend_from_slice(m);
    }
    [
        chunk(chunk_id::OGF_S_SMPARAMS, &sp),
        chunk(chunk_id::OGF_S_MOTIONS, &set),
    ]
    .concat()
}

fn decode_omf_clips(bytes: &[u8]) -> (Skeleton, OmfFile, Vec<AnimationClip>) {
    let ogf = three_bone_ogf();
    let mut skel = Skeleton::from_ogf(&ogf).expect("skeleton");
    let omf = OmfFile::parse(bytes).expect("omf");
    skel.apply_smparams(omf.smparams.as_ref().expect("smparams"));
    let clips = AnimationClip::from_omf(&omf, &skel).expect("clips");
    (skel, omf, clips)
}

// ---------------------------------------------------------------------------
// A4: clip metadata
// ---------------------------------------------------------------------------

#[test]
fn a4_reordered_definitions_resolve_by_motion_reference() {
    // Definitions are permuted: `alpha` (motion 0) sits after `beta`
    // (motion 1). Position-based definitions would swap flags and speed.
    let defs = [
        DefSpec {
            name: "beta",
            speed: 2.0,
            flags: 0x2,
            motion: 1,
            bone_or_part: 0xffff,
        },
        DefSpec {
            name: "alpha",
            speed: 0.5,
            flags: 0x1,
            motion: 0,
            bone_or_part: 0xffff,
        },
    ];
    let motions = vec![
        complete_motion("alpha", 30, 0.1),
        complete_motion("beta", 30, 0.2),
    ];
    let (_skel, _omf, clips) = decode_omf_clips(&synthetic_omf(&defs, &motions));
    assert_eq!(clips.len(), 2);
    let alpha = clips.iter().find(|c| c.name == "alpha").expect("alpha");
    let beta = clips.iter().find(|c| c.name == "beta").expect("beta");
    assert!((alpha.speed - 0.5).abs() < 1e-6, "alpha speed {}", alpha.speed);
    assert_eq!(alpha.end_mode, ClipEndMode::HoldLastKey);
    assert!(alpha.is_fx);
    assert!((beta.speed - 2.0).abs() < 1e-6, "beta speed {}", beta.speed);
    assert_eq!(beta.end_mode, ClipEndMode::HoldLastKey);
    assert!(!beta.is_fx);
    assert!(alpha.diagnostics.is_empty(), "{:?}", alpha.diagnostics);
    assert!(beta.diagnostics.is_empty(), "{:?}", beta.diagnostics);

    // Library resolution by name also picks the right definition.
    let ogf = three_bone_ogf();
    let mut skel = Skeleton::from_ogf(&ogf).expect("skeleton");
    let omf = OmfFile::parse(&synthetic_omf(&defs, &motions)).expect("omf");
    skel.apply_smparams(omf.smparams.as_ref().expect("smparams"));
    let mut set = AnimClipSet::DEFAULT;
    set.set_candidates(AnimState::Idle, &["alpha"]);
    let lib = AnimLibrary::from_omf_with(&omf, &skel, &set).expect("library");
    assert_eq!(lib.clip_name(AnimState::Idle), "alpha");
    assert!((lib.clip(AnimState::Idle).speed - 0.5).abs() < 1e-6);
}

#[test]
fn a4_definition_conflicts_are_diagnosed() {
    // Definition references motion 0 but carries a different name.
    let defs = [DefSpec {
        name: "wrong_name",
        speed: 1.0,
        flags: 0x2,
        motion: 0,
        bone_or_part: 0xffff,
    }];
    let motions = vec![complete_motion("alpha", 30, 0.1)];
    let (_skel, _omf, clips) = decode_omf_clips(&synthetic_omf(&defs, &motions));
    let alpha = clips.iter().find(|c| c.name == "alpha").expect("alpha");
    assert!(
        alpha.diagnostics.iter().any(|d| d.contains("conflict")),
        "diagnostics: {:?}",
        alpha.diagnostics
    );
    // The explicit reference still supplies the flags.
    assert_eq!(alpha.end_mode, ClipEndMode::HoldLastKey);

    // A definition that references a motion that does not exist: the clip
    // stays decodable but is diagnosed as having no definition.
    let defs = [DefSpec {
        name: "other",
        speed: 1.0,
        flags: 0,
        motion: 7,
        bone_or_part: 0xffff,
    }];
    let (_skel, _omf, clips) = decode_omf_clips(&synthetic_omf(&defs, &motions));
    let alpha = clips.iter().find(|c| c.name == "alpha").expect("alpha");
    assert!(alpha
        .diagnostics
        .iter()
        .any(|d| d.contains("no motion definition")));
    assert_eq!(alpha.speed, 1.0);
    assert_eq!(alpha.end_mode, ClipEndMode::Loop);

    // The library collects the clip diagnostics.
    let mut skel = Skeleton::from_ogf(&three_bone_ogf()).expect("skeleton");
    let omf = OmfFile::parse(&synthetic_omf(&defs, &motions)).expect("omf");
    skel.apply_smparams(omf.smparams.as_ref().expect("smparams"));
    let lib = AnimLibrary::from_omf_with(&omf, &skel, &AnimClipSet::DEFAULT).expect("library");
    assert!(
        lib.diagnostics()
            .iter()
            .any(|d| d.contains("no motion definition")),
        "library diagnostics: {:?}",
        lib.diagnostics()
    );
}

#[test]
fn a4_single_key_clip_holds_and_flags_drive_end_mode() {
    // Single-key StopAtEnd motion: constant pose, holds at any time.
    let defs = [DefSpec {
        name: "solo",
        speed: 1.0,
        flags: 0x2,
        motion: 0,
        bone_or_part: 0xffff,
    }];
    let motions = vec![complete_motion("solo", 1, 0.4)];
    let (skel, _omf, clips) = decode_omf_clips(&synthetic_omf(&defs, &motions));
    let clip = &clips[0];
    assert_eq!(clip.key_len, 1);
    assert!(clip.holds_last_key());
    assert_eq!(clip.wrap(), TimeWrap::Clamp);
    let a = sample_clip(&skel, clip, 0.0);
    let b = sample_clip(&skel, clip, 0.0 + 1.0 / 30.0);
    let c = sample_clip(&skel, clip, 5.0);
    for ((x, y), z) in a.bones.iter().zip(b.bones.iter()).zip(c.bones.iter()) {
        assert!(2.0 * (x.rotation * y.rotation.conjugate()).xyz().length().min(1.0).asin() < 1e-4);
        assert!((x.translation - y.translation).length() < 1e-5);
        assert!(2.0 * (x.rotation * z.rotation.conjugate()).xyz().length().min(1.0).asin() < 1e-4);
        assert!((x.translation - z.translation).length() < 1e-5);
    }

    // StopAtEnd without FX holds; FX without StopAtEnd holds; neither loops.
    let defs = [
        DefSpec {
            name: "stop_cycle",
            speed: 1.0,
            flags: 0x2,
            motion: 0,
            bone_or_part: 0xffff,
        },
        DefSpec {
            name: "fx_only",
            speed: 1.0,
            flags: 0x1,
            motion: 1,
            bone_or_part: 0xffff,
        },
        DefSpec {
            name: "plain",
            speed: 1.0,
            flags: 0x10,
            motion: 2,
            bone_or_part: 0xffff,
        },
    ];
    let motions = vec![
        complete_motion("stop_cycle", 30, 0.1),
        complete_motion("fx_only", 30, 0.2),
        complete_motion("plain", 30, 0.3),
    ];
    let (_skel, _omf, clips) = decode_omf_clips(&synthetic_omf(&defs, &motions));
    let stop = clips.iter().find(|c| c.name == "stop_cycle").unwrap();
    let fx = clips.iter().find(|c| c.name == "fx_only").unwrap();
    let plain = clips.iter().find(|c| c.name == "plain").unwrap();
    assert!(stop.holds_last_key() && !stop.is_fx);
    assert!(fx.holds_last_key() && fx.is_fx);
    assert!(!plain.holds_last_key() && !plain.is_fx);
    assert_eq!(plain.wrap(), TimeWrap::Loop);
    // Events preserved from marks.
    assert!(plain.events.is_empty());
}

/// Builds a small library via `from_clips` for transition tests.
fn transition_library() -> (Skeleton, AnimLibrary) {
    let skel = Skeleton::from_ogf(&three_bone_ogf()).expect("skeleton");
    let make = |name: &str, key_len: u32, bone: usize, angle: f32| {
        let mut tracks: Vec<Option<BoneTrack>> = vec![None; 3];
        let frames = (key_len.max(2) - 1) as f32;
        let keys: Vec<Quat> = (0..key_len)
            .map(|i| Quat::from_rotation_z(angle * i as f32 / frames))
            .collect();
        tracks[bone] = Some(BoneTrack::new(keys, vec![Vec3::ZERO]));
        AnimationClip::from_tracks(name, key_len, tracks)
    };
    let idle = make("norm_idle_0", 30, 0, 0.3);
    let walk = make("norm_walk_fwd_0", 30, 1, 0.6).with_events(vec![
        ClipEventRange {
            name: "Left foot".into(),
            intervals: vec![(0.2, 0.5)],
        },
        ClipEventRange {
            name: "Right foot".into(),
            intervals: vec![(0.75, 0.9)],
        },
    ]);
    let run = make("norm_run_fwd_0", 24, 2, 0.8).with_events(vec![
        ClipEventRange {
            name: "Left foot".into(),
            intervals: vec![(0.3, 0.55)],
        },
        ClipEventRange {
            name: "Right foot".into(),
            intervals: vec![(0.6, 0.8)],
        },
    ]);
    let walk_aim = make("norm_torso_0_aim_0", 45, 2, 0.9);
    let fire = make("norm_torso_1_attack_0", 12, 1, 1.1).with_end_mode(ClipEndMode::HoldLastKey);
    let reload = make("norm_torso_1_reload_0", 60, 1, 1.2).with_end_mode(ClipEndMode::HoldLastKey);
    let hit = make("norm_damage_0", 12, 0, 1.3).with_end_mode(ClipEndMode::HoldLastKey);
    let death = make("norm_death_0", 24, 0, 1.5).with_end_mode(ClipEndMode::HoldLastKey);
    let jump = make("norm_jump_idle", 12, 1, 0.4);
    let lib = AnimLibrary::from_clips(
        vec![idle, walk, run, walk_aim, fire, reload, hit, death, jump],
        &AnimClipSet::DEFAULT,
    )
    .expect("library");
    (skel, lib)
}

fn max_pose_delta(a: &gwe_anim::LocalPose, b: &gwe_anim::LocalPose) -> f32 {
    a.bones
        .iter()
        .zip(b.bones.iter())
        .map(|(x, y)| {
            let ang = 2.0 * (x.rotation * y.rotation.conjugate()).xyz().length().min(1.0).asin();
            ang.max((x.translation - y.translation).length())
        })
        .fold(0.0f32, f32::max)
}

/// Samples a single-machine pose into a fresh buffer (keeps the test code
/// short; the scratch is reusable).
fn machine_pose(
    sm: &AnimationStateMachine,
    lib: &AnimLibrary,
    skel: &Skeleton,
    scratch: &mut PoseScratch,
) -> gwe_anim::LocalPose {
    let mut out = gwe_anim::LocalPose::bind(skel);
    sm.sample_pose_into(lib, skel, scratch, &mut out);
    out
}

/// Samples a layered pose into a fresh buffer.
fn layered_pose(
    anim: &LayeredAnimator,
    lib: &AnimLibrary,
    skel: &Skeleton,
    scratch: &mut LayeredScratch,
) -> gwe_anim::LocalPose {
    let mut out = gwe_anim::LocalPose::bind(skel);
    anim.sample_pose_into(lib, skel, scratch, &mut out);
    out
}

#[test]
fn a4_held_previous_clip_does_not_wrap_during_fade() {
    let (skel, lib) = transition_library();
    let mut sm = AnimationStateMachine::new(&lib);
    sm.set_fade_time(0.2);
    let fire_sig = AnimSignals {
        firing: true,
        ..Default::default()
    };
    // Enter Fire and hold the last key.
    sm.reset(&lib, AnimState::Fire);
    let fire_clip = lib.clip(AnimState::Fire).clone();
    assert!(fire_clip.holds_last_key());
    for _ in 0..30 {
        sm.update(&lib, &fire_sig, 1.0 / 60.0);
    }
    let hold_end = (fire_clip.duration - 1.0 / 30.0).max(0.0);
    assert!((sm.time() - hold_end).abs() < 1e-4, "fire time {}", sm.time());
    // Leave Fire: the outgoing side keeps holding its last key, never
    // wrapping back to the first frame.
    let idle_sig = AnimSignals::idle();
    let tr = sm.update(&lib, &idle_sig, 0.05).expect("idle");
    assert_eq!((tr.from, tr.to), (AnimState::Fire, AnimState::Idle));
    assert!(sm.is_fading());
    assert!(sm.prev_holds_last_key());
    for _ in 0..6 {
        sm.update(&lib, &idle_sig, 0.05);
        assert!(
            sm.prev_time() <= hold_end + 1e-4,
            "previous time wrapped: {}",
            sm.prev_time()
        );
    }
    let last = sample_clip(&skel, &fire_clip, hold_end);
    // Sample the fade source directly at the start of a new transition is
    // covered by L4; here the held pose must be the last key sample.
    assert!(max_pose_delta(&last, &sample_clip(&skel, &fire_clip, sm.prev_time())) < 1e-4);
}

#[test]
fn a4_disel_generator_speed_multipliers() {
    let mut source: Option<(Skeleton, Vec<AnimationClip>)> = None;
    if let Some(root) = root() {
        let data = root
            .read("meshes/physics/decor/disel_generator.ogf")
            .expect("disel_generator.ogf");
        let ogf = OgfFile::parse(&data).expect("ogf");
        let skel = Skeleton::from_ogf(&ogf).expect("skeleton");
        let clips = AnimationClip::from_ogf_motions(&ogf, &skel).expect("clips");
        let by = |n: &str| clips.iter().find(|c| c.name == n).expect(n);
        assert!((by("work").speed - 1.0).abs() < 1e-6);
        assert!((by("work_0.5").speed - 0.5).abs() < 1e-6);
        assert!((by("work_2x").speed - 2.0).abs() < 1e-6);
        source = Some((skel, clips));
    }
    let owned;
    let (skel, clips) = match source {
        Some(v) => {
            owned = v;
            (owned.0, owned.1)
        }
        None => {
            eprintln!("skip real disel_generator.ogf, using synthetic clips");
            let skel = Skeleton::from_ogf(&three_bone_ogf()).expect("skeleton");
            let mut tracks: Vec<Option<BoneTrack>> = vec![None; 3];
            let frames = 99.0f32;
            let keys: Vec<Quat> = (0..100)
                .map(|i| Quat::from_rotation_z(1.2 * i as f32 / frames))
                .collect();
            tracks[1] = Some(BoneTrack::new(keys, vec![Vec3::new(0.0, 1.0, 0.0)]));
            let base = AnimationClip::from_tracks("work", 100, tracks.clone());
            let clips = vec![
                base.clone(),
                AnimationClip { speed: 0.5, ..base.clone() },
                AnimationClip { speed: 2.0, ..base },
            ];
            (skel, clips)
        }
    };
    let work = clips.iter().find(|c| c.name == "work").expect("work");
    let half = clips.iter().find(|c| c.name == "work_0.5").expect("work_0.5");
    let twice = clips.iter().find(|c| c.name == "work_2x").expect("work_2x");
    assert_eq!(work.key_len, half.key_len);
    assert_eq!(work.key_len, twice.key_len);
    for t in [0.0f32, 0.5, 1.3] {
        let base_at = sample_clip(&skel, work, t);
        let half_at = sample_clip(&skel, half, t);
        let twice_at = sample_clip(&skel, twice, t);
        let base_double = sample_clip(&skel, work, t * 2.0);
        let base_half = sample_clip(&skel, work, t * 0.5);
        assert!(
            max_pose_delta(&twice_at, &base_double) < 1e-3,
            "work_2x at {t} must equal work at 2t"
        );
        assert!(
            max_pose_delta(&half_at, &base_half) < 1e-3,
            "work_0.5 at {t} must equal work at 0.5t"
        );
        if t > 0.0 {
            assert!(
                max_pose_delta(&base_at, &twice_at) > 1e-3,
                "same local time must give different poses for 2x speed"
            );
            assert!(
                max_pose_delta(&base_at, &half_at) > 1e-3,
                "same local time must give different poses for 0.5x speed"
            );
        }
    }
}

#[test]
fn a4_real_hero_metadata_and_simple_cycle() {
    let Some(root) = root() else {
        eprintln!("skip real hero assets, using synthetic metadata check");
        // Synthetic compatibility: a plain loop stays Loop with speed 1.
        let defs = [DefSpec {
            name: "loop",
            speed: 1.0,
            flags: 0x18,
            motion: 0,
            bone_or_part: 0,
        }];
        let motions = vec![complete_motion("loop", 30, 0.1)];
        let (_skel, _omf, clips) = decode_omf_clips(&synthetic_omf(&defs, &motions));
        assert_eq!(clips[0].end_mode, ClipEndMode::Loop);
        assert_eq!(clips[0].speed, 1.0);
        assert_eq!(clips[0].layer, ClipLayer::Part { index: 0, name: "default".into() });
        return;
    };
    let ogf_data = root
        .read("meshes/actors/stalker_hero/stalker_hero_1.ogf")
        .expect("hero ogf");
    let ogf = OgfFile::parse(&ogf_data).expect("parse ogf");
    let mut skel = Skeleton::from_ogf(&ogf).expect("hero skeleton");
    let omf_data = root
        .read("meshes/actors/stalker_animation.omf")
        .expect("stalker_animation.omf");
    let omf = OmfFile::parse(&omf_data).expect("parse omf");
    let sp = omf.smparams.as_ref().expect("smparams");
    assert_eq!(skel.apply_smparams(sp), 47);
    let lib = AnimLibrary::from_omf(&omf, &skel).expect("library");

    // The alternate airborne cycle is authored at half speed.
    for state in AnimState::ALL {
        let speed = lib.clip(state).speed;
        let expected = if state == AnimState::Fall { 0.5 } else { 1.0 };
        assert!((speed - expected).abs() < 1e-6, "{state:?} speed {speed}");
    }
    // Walk: loops, layer `legs`, foot marks become event ranges.
    let walk = lib.clip(AnimState::Walk);
    assert_eq!(walk.name, "norm_walk_fwd_0");
    assert!(!walk.holds_last_key());
    assert_eq!(walk.wrap(), TimeWrap::Loop);
    assert_eq!(walk.layer.part_name(), Some("legs"));
    assert!(
        walk.events.iter().any(|e| e.name.eq_ignore_ascii_case("Left foot")),
        "events: {:?}",
        walk.events
    );
    // Fire/Reload: StopAtEnd without FX -> clamp.
    for state in [AnimState::Fire, AnimState::Reload, AnimState::Hit, AnimState::Death] {
        let clip = lib.clip(state);
        assert!(clip.holds_last_key(), "{state:?} clip {} must hold", clip.name);
    }
    assert!(!lib.clip(AnimState::Fire).is_fx);
    assert!(!lib.clip(AnimState::Death).is_fx);
    assert!(lib.clip(AnimState::Hit).is_fx);
    // Layers of the torso states and whole-body death.
    assert_eq!(lib.clip(AnimState::WalkAim).layer.part_name(), Some("torso"));
    assert_eq!(lib.clip(AnimState::RunAim).layer.part_name(), Some("torso"));
    assert_eq!(lib.clip(AnimState::Fire).layer.part_name(), Some("torso"));
    assert!(lib.clip(AnimState::Death).layer.is_whole_body());

    // `norm_damage_0`: 11 keys in the header, constant tracks, FX flag; the
    // global matrices are identical for every key and it is not rejected.
    let dmg = lib.clip(AnimState::Hit);
    assert_eq!(dmg.name, "norm_damage_0");
    assert_eq!(dmg.key_len, 11);
    assert_eq!(dmg.track_count(), 47);
    assert!(dmg.is_static_pose());
    assert!(dmg.is_fx);
    assert!(dmg.holds_last_key());
    assert!(
        dmg.diagnostics.is_empty(),
        "diagnostics: {:?}",
        dmg.diagnostics
    );
    assert!(lib
        .rejections()
        .iter()
        .all(|r| !r.starts_with("norm_damage_0")));
    let mut g0 = vec![Mat4::IDENTITY; 47];
    let mut gk = vec![Mat4::IDENTITY; 47];
    let pose0 = sample_clip(&skel, dmg, 0.0);
    compute_global_matrices(&skel, &pose0, &mut g0);
    for k in 1..dmg.key_len {
        let p = sample_clip(&skel, dmg, k as f32 / 30.0);
        compute_global_matrices(&skel, &p, &mut gk);
        for (a, b) in g0.iter().zip(gk.iter()) {
            let d = (*a - *b).to_cols_array();
            assert!(d.iter().all(|v| v.abs() < 1e-5), "damage key {k} moved");
        }
        assert!(max_pose_delta(&pose0, &p) < 1e-5);
    }
    // Death holds its last key (41 keys, StopAtEnd, not FX).
    let death = lib.clip(AnimState::Death);
    assert_eq!(death.key_len, 41);
    let held = sample_clip(&skel, death, death.duration * 3.0);
    let last = sample_clip(&skel, death, (death.duration - 1.0 / 30.0).max(0.0));
    assert!(max_pose_delta(&held, &last) < 1e-4);
}

// ---------------------------------------------------------------------------
// L4: transition phase, rates, interruption
// ---------------------------------------------------------------------------

#[test]
fn l4_walk_run_hit_interrupt_is_continuous() {
    let (skel, lib) = transition_library();
    let mut sm = AnimationStateMachine::new(&lib);
    sm.set_fade_time(0.2);
    let walk_rate = 2.09;
    let run_rate = 0.77;
    sm.reset(&lib, AnimState::Walk);
    sm.update_state(&lib, AnimState::Walk, 0.1, walk_rate);
    sm.update_state(&lib, AnimState::Walk, 0.05, walk_rate);
    let tr = sm
        .update_state(&lib, AnimState::Run, 0.05, run_rate)
        .expect("walk->run");
    assert_eq!((tr.from, tr.to), (AnimState::Walk, AnimState::Run));
    assert!(sm.is_fading());
    // Mid-fade (100 ms of the 200 ms fade).
    sm.update_state(&lib, AnimState::Run, 0.05, run_rate);
    assert!(sm.is_fading());
    let mut scratch = PoseScratch::new();
    let mut before = machine_pose(&sm, &lib, &skel, &mut scratch);

    // Interrupt with Hit within 100 ms of the Walk->Run switch (dt = 0).
    let hit = AnimSignals {
        hit_recent: true,
        ..Default::default()
    };
    let tr = sm.update(&lib, &hit, 0.0).expect("hit");
    assert_eq!(tr.to, AnimState::Hit);
    assert!(sm.is_fading());
    assert!(sm.has_interrupted_source(), "frozen mixed source expected");
    let after = machine_pose(&sm, &lib, &skel, &mut scratch);
    let jump = max_pose_delta(&before, &after);
    assert!(jump < 1e-4, "interruption jumped by {jump}");
    // The logical state is Hit and the new clip restarts explicitly.
    assert_eq!(sm.state(), AnimState::Hit);
    assert!(sm.time() < 1e-6);
    let _ = &mut before;
    // Advancing the fade reaches the Hit clip pose.
    let hit_clip = lib.clip(AnimState::Hit).clone();
    for _ in 0..20 {
        sm.update(&lib, &hit, 1.0 / 60.0);
    }
    assert!(!sm.is_fading(), "fade must finish");
    assert!(!sm.has_interrupted_source());
    let pose = machine_pose(&sm, &lib, &skel, &mut scratch);
    let expected = sample_clip(&skel, &hit_clip, sm.time());
    assert!(max_pose_delta(&pose, &expected) < 1e-4);
    assert!(pose.bones.iter().all(|b| b.rotation.is_finite()));
}

#[test]
fn l4_walkaim_to_walk_transfers_phase() {
    let (_skel, lib) = transition_library();
    let mut sm = AnimationStateMachine::new(&lib);
    sm.set_fade_time(0.2);
    sm.reset(&lib, AnimState::WalkAim);
    sm.seek(&lib, 0.6);
    let tr = sm
        .update(&lib, &AnimSignals::moving(1.1), 0.1)
        .expect("walk");
    assert_eq!((tr.from, tr.to), (AnimState::WalkAim, AnimState::Walk));
    assert_eq!(tr.clip_from, AnimState::WalkAim);
    assert_eq!(tr.clip_to, AnimState::Walk);
    // WalkAim clip is 1.5 s, Walk clip 1.0 s: normalised phase 0.4 -> 0.4 s
    // then 0.1 s of advance.
    assert!(
        (sm.time() - 0.5).abs() < 1e-4,
        "walk time after transfer {}",
        sm.time()
    );
}

#[test]
fn l4_fallback_idle_keeps_phase_but_oneshot_restarts() {
    let (skel, lib) = transition_library();
    let mut sm = AnimationStateMachine::new(&lib);
    sm.set_fade_time(0.2);
    let idle_sig = AnimSignals::idle();
    sm.update(&lib, &idle_sig, 0.2);
    sm.update(&lib, &idle_sig, 0.2);
    let t0 = sm.time();
    assert!(t0 > 0.35 && t0 < 0.45, "idle time {t0}");
    let crouch = AnimSignals {
        crouched: true,
        ..Default::default()
    };
    let tr = sm.update(&lib, &crouch, 0.1).expect("crouch");
    assert_eq!(tr.to, AnimState::Crouch);
    assert_eq!((tr.clip_from, tr.clip_to), (AnimState::Idle, AnimState::Idle));
    assert_eq!(tr.fade_time, 0.0);
    assert!(!sm.is_fading());
    assert!(
        (sm.time() - (t0 + 0.1)).abs() < 1e-4,
        "Crouch fallback must keep the idle phase: {} vs {}",
        sm.time(),
        t0 + 0.1
    );
    let tr = sm.update(&lib, &idle_sig, 0.1).expect("idle");
    assert_eq!(tr.to, AnimState::Idle);
    assert_eq!((tr.clip_from, tr.clip_to), (AnimState::Idle, AnimState::Idle));
    assert!(!sm.is_fading());
    assert!((sm.time() - (t0 + 0.2)).abs() < 1e-4);
    assert_eq!(sm.transitions(), 2);

    // A one-shot action is an explicit restart even when it resolves to the
    // same fallback clip.
    let idle_only = AnimLibrary::from_clips(
        vec![AnimationClip::from_tracks(
            "norm_idle_0",
            30,
            {
                let mut t: Vec<Option<BoneTrack>> = vec![None; skel.bone_count()];
                let keys: Vec<Quat> = (0..30)
                    .map(|i| Quat::from_rotation_z(0.5 * i as f32 / 29.0))
                    .collect();
                t[0] = Some(BoneTrack::new(keys, vec![Vec3::ZERO]));
                t
            },
        )],
        &AnimClipSet::DEFAULT,
    )
    .expect("library");
    let mut sm = AnimationStateMachine::new(&idle_only);
    sm.update(&idle_only, &idle_sig, 0.2);
    sm.update(&idle_only, &idle_sig, 0.2);
    assert!(sm.time() > 0.35 && sm.time() < 0.45, "idle time {}", sm.time());
    let dead = AnimSignals {
        dead: true,
        ..Default::default()
    };
    let tr = sm.update(&idle_only, &dead, 0.1).expect("death");
    assert_eq!(tr.to, AnimState::Death);
    assert_eq!((tr.clip_from, tr.clip_to), (AnimState::Idle, AnimState::Idle));
    assert!(
        (sm.time() - 0.1).abs() < 1e-4,
        "one-shot action must restart: {}",
        sm.time()
    );
}

#[test]
fn l4_old_clip_keeps_own_rate_walk_to_run_at_2_3() {
    let (_skel, lib) = transition_library();
    let mut sm = AnimationStateMachine::new(&lib);
    sm.set_fade_time(0.2);
    let walk_rate = 2.3 / 1.1; // legacy walk reference speed
    let run_rate = stride_rate(AnimState::Run, 2.3);
    assert!((run_rate - 2.3 / 3.0).abs() < 1e-6);
    sm.reset(&lib, AnimState::Walk);
    sm.update_state(&lib, AnimState::Walk, 0.05, walk_rate);
    assert!((sm.time() - 0.05 * walk_rate).abs() < 1e-4);
    let walk_time_before = sm.time();
    let tr = sm
        .update_state(&lib, AnimState::Run, 0.1, run_rate)
        .expect("run");
    assert_eq!((tr.from, tr.to), (AnimState::Walk, AnimState::Run));
    assert!(sm.is_fading());
    // The old clip keeps its own 2.09 rate, not the new 0.77.
    assert!(
        (sm.prev_rate() - walk_rate).abs() < 1e-5,
        "prev rate {}",
        sm.prev_rate()
    );
    let expected_prev = walk_time_before + 0.1 * walk_rate;
    assert!(
        (sm.prev_time() - expected_prev).abs() < 1e-4,
        "old clip time {} vs expected {expected_prev}",
        sm.prev_time()
    );
    assert!(
        (sm.prev_time() - (walk_time_before + 0.1 * run_rate)).abs() > 0.1,
        "old clip must not receive the new 0.77 rate"
    );
}

#[test]
fn l4_foot_side_is_preserved_when_switching_0_to_1() {
    // Synthetic `_0`/`_1` pair with different durations/marks.
    let mut skel_tracks: Vec<Option<BoneTrack>> = vec![None; 3];
    skel_tracks[0] = Some(BoneTrack::constant(Quat::IDENTITY, Vec3::ZERO));
    let make = |name: &str, key_len: u32, events: Vec<ClipEventRange>| {
        AnimationClip::from_tracks(name, key_len, skel_tracks.clone()).with_events(events)
    };
    let w0 = make(
        "norm_walk_fwd_0",
        30,
        vec![
            ClipEventRange {
                name: "Left foot".into(),
                intervals: vec![(0.2, 0.5)],
            },
            ClipEventRange {
                name: "Right foot".into(),
                intervals: vec![(0.75, 0.9)],
            },
        ],
    );
    let w1 = make(
        "norm_walk_fwd_1",
        36,
        vec![
            ClipEventRange {
                name: "Left foot".into(),
                intervals: vec![(0.5, 0.9)],
            },
            ClipEventRange {
                name: "Right foot".into(),
                intervals: vec![(0.05, 0.3)],
            },
        ],
    );
    // Left stance at half progress -> walk_1 Left stance at half progress.
    let t = transfer_clip_phase(&w0, 0.35, &w1);
    assert!((t - 0.7).abs() < 1e-4, "left transfer -> {t}");
    // Right stance at one third progress.
    let t = transfer_clip_phase(&w0, 0.8, &w1);
    assert!((t - (0.05 + 0.25 / 3.0)).abs() < 1e-4, "right transfer -> {t}");
    // Outside any stance interval: normalised phase.
    let t = transfer_clip_phase(&w0, 0.6, &w1);
    assert!((t - 0.72).abs() < 1e-4, "swing transfer -> {t}");

    // Real `_0`/`_1` walk clips: the planted side stays planted.
    if let Some(root) = root() {
        let ogf_data = root
            .read("meshes/actors/stalker_hero/stalker_hero_1.ogf")
            .expect("hero ogf");
        let ogf = OgfFile::parse(&ogf_data).expect("ogf");
        let mut skel = Skeleton::from_ogf(&ogf).expect("skeleton");
        let omf_data = root
            .read("meshes/actors/stalker_animation.omf")
            .expect("omf");
        let omf = OmfFile::parse(&omf_data).expect("omf");
        let sp = omf.smparams.as_ref().expect("smparams");
        skel.apply_smparams(sp);
        let ms = omf.motions.as_ref().expect("motions");
        let clip_for = |name: &str| -> AnimationClip {
            let m = ms
                .motions
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(name))
                .expect("motion");
            AnimationClip::from_motion_chunk_with_params(m, Some(sp), &skel).expect("clip")
        };
        let w0 = clip_for("norm_walk_fwd_0");
        let w1 = clip_for("norm_walk_fwd_1");
        let interval_of = |clip: &AnimationClip, side: &str| -> (f32, f32) {
            clip.events
                .iter()
                .find(|e| e.name.eq_ignore_ascii_case(side))
                .and_then(|e| e.intervals.first().copied())
                .expect("mark")
        };
        let in_interval = |t: f32, (a, b): (f32, f32)| t >= a - 1e-3 && t <= b + 1e-3;
        // `_0` left stance at 0.5 s.
        let t = transfer_clip_phase(&w0, 0.5, &w1);
        let (a, b) = interval_of(&w1, "Left foot");
        assert!(
            in_interval(t, (a, b)),
            "walk_1 time {t} must stay in the left stance ({a}..{b})"
        );
        let prog0 = (0.5 - 0.34833336) / (0.64533335 - 0.34833336);
        let prog1 = (t - a) / (b - a);
        assert!((prog0 - prog1).abs() < 0.02, "left progress {prog0} vs {prog1}");
        // `_0` right stance at 0.1 s.
        let t = transfer_clip_phase(&w0, 0.1, &w1);
        let (a, b) = interval_of(&w1, "Right foot");
        assert!(
            in_interval(t, (a, b)),
            "walk_1 time {t} must stay in the right stance ({a}..{b})"
        );
    }
    let _ = skel_tracks;
}

#[test]
fn l4_both_sides_of_a_transition_use_their_end_rule() {
    let (skel, lib) = transition_library();
    let mut sm = AnimationStateMachine::new(&lib);
    sm.set_fade_time(0.2);
    let fire_sig = AnimSignals {
        firing: true,
        ..Default::default()
    };
    sm.reset(&lib, AnimState::Fire);
    for _ in 0..20 {
        sm.update(&lib, &fire_sig, 1.0 / 60.0);
    }
    let hold_end = (lib.clip(AnimState::Fire).duration - 1.0 / 30.0).max(0.0);
    // Leave the held Fire clip: outgoing side holds, never loops.
    sm.update(&lib, &AnimSignals::moving(1.1), 0.05);
    assert!(sm.is_fading());
    assert!(sm.prev_holds_last_key());
    for _ in 0..3 {
        sm.update(&lib, &AnimSignals::moving(1.1), 0.05);
        assert!(sm.prev_time() <= hold_end + 1e-4, "prev time {}", sm.prev_time());
    }
    let held = sample_clip(&skel, lib.clip(AnimState::Fire), sm.prev_time());
    let last = sample_clip(&skel, lib.clip(AnimState::Fire), hold_end);
    assert!(max_pose_delta(&held, &last) < 1e-4);
}

// ---------------------------------------------------------------------------
// L3: layered body
// ---------------------------------------------------------------------------

const L3_BONES: [(&str, &str, [f32; 3], [f32; 3]); 6] = [
    ("root", "", [0.0; 3], [0.0; 3]),
    ("bip01_spine", "root", [0.0; 3], [0.0, 0.5, 0.0]),
    ("bip01_spine1", "bip01_spine", [0.0; 3], [0.0, 0.5, 0.0]),
    ("bip01_r_hand", "bip01_spine1", [0.0; 3], [0.0, 0.4, 0.0]),
    ("bip01_head", "bip01_spine1", [0.0; 3], [0.0, 0.2, 0.0]),
    ("bip01_l_toe0", "root", [0.0; 3], [0.1, 0.1, 0.0]),
];

const L3_TR: [Vec3; 6] = [
    Vec3::new(0.0, 0.0, 0.0),
    Vec3::new(0.0, 0.5, 0.0),
    Vec3::new(0.0, 0.5, 0.0),
    Vec3::new(0.0, 0.4, 0.0),
    Vec3::new(0.0, 0.2, 0.0),
    Vec3::new(0.1, 0.1, 0.0),
];

fn l3_skeleton() -> Skeleton {
    let bytes = ogf_bytes(&L3_BONES);
    let ogf = OgfFile::parse(&bytes).expect("ogf");
    Skeleton::from_ogf(&ogf).expect("skeleton")
}

fn l3_smparams() -> SmParams {
    SmParams {
        version: 4,
        parts: vec![
            SmPart {
                name: "legs".into(),
                bones: vec![
                    SmBone { name: "root".into(), slot: 0 },
                    SmBone { name: "bip01_spine".into(), slot: 1 },
                    SmBone { name: "bip01_l_toe0".into(), slot: 5 },
                ],
            },
            SmPart {
                name: "torso".into(),
                bones: vec![
                    SmBone { name: "bip01_spine1".into(), slot: 2 },
                    SmBone { name: "bip01_r_hand".into(), slot: 3 },
                ],
            },
            SmPart {
                name: "head".into(),
                bones: vec![SmBone { name: "bip01_head".into(), slot: 4 }],
            },
        ],
        motion_defs: Vec::new(),
        slot_count: 6,
    }
}

fn l3_animated(name: &str, key_len: u32, moves: &[(usize, f32)]) -> AnimationClip {
    let frames = (key_len.max(2) - 1) as f32;
    let tracks: Vec<Option<BoneTrack>> = (0..6)
        .map(|b| {
            moves.iter().find(|(i, _)| *i == b).map(|(_, angle)| {
                let keys: Vec<Quat> = (0..key_len)
                    .map(|i| Quat::from_rotation_z(angle * i as f32 / frames))
                    .collect();
                BoneTrack::new(keys, vec![L3_TR[b]])
            })
        })
        .collect();
    AnimationClip::from_tracks(name, key_len, tracks)
}

fn l3_static(name: &str, header_keys: u32, moves: &[(usize, f32)]) -> AnimationClip {
    let tracks: Vec<Option<BoneTrack>> = (0..6)
        .map(|b| {
            moves
                .iter()
                .find(|(i, _)| *i == b)
                .map(|(_, angle)| BoneTrack::constant(Quat::from_rotation_z(*angle), L3_TR[b]))
        })
        .collect();
    let mut clip = AnimationClip::from_tracks(name, header_keys, tracks);
    clip.is_fx = true;
    clip.flags = 1;
    clip.end_mode = ClipEndMode::HoldLastKey;
    clip
}

fn l3_library() -> (Skeleton, SmParams, AnimLibrary) {
    let skel = l3_skeleton();
    let sm = l3_smparams();
    let idle = l3_animated("norm_idle_0", 30, &[(0, 0.2), (1, 0.3), (2, 0.1)]);
    let walk = l3_animated("norm_walk_fwd_0", 30, &[(0, 0.7), (1, 0.9), (2, 0.2)]);
    let run = l3_animated("norm_run_fwd_0", 24, &[(0, 1.1), (1, 1.3), (2, 0.3)]);
    let walk_aim = l3_animated("norm_torso_0_aim_0", 30, &[(0, 0.9), (2, 1.1), (3, 1.2)]);
    let run_aim = l3_animated("norm_torso_1_aim_0", 30, &[(0, 0.9), (2, 1.3), (3, 1.4)]);
    let fire = l3_animated("norm_torso_1_attack_0", 12, &[(0, 0.9), (2, 1.5), (3, 1.6)])
        .with_end_mode(ClipEndMode::HoldLastKey);
    let reload = l3_animated("norm_torso_1_reload_0", 60, &[(0, 0.9), (2, 1.4), (3, 1.5)])
        .with_end_mode(ClipEndMode::HoldLastKey);
    let hit = l3_static("norm_damage_0", 12, &[(0, 0.5), (2, 0.8), (3, 0.4)]);
    let death = l3_animated(
        "norm_death_0",
        24,
        &[(0, 1.2), (1, 1.5), (2, 1.6), (3, 1.7), (5, 0.5)],
    )
    .with_end_mode(ClipEndMode::HoldLastKey);
    let jump = l3_animated("norm_jump_idle", 12, &[(0, 0.4), (2, 0.5)]);
    let lib = AnimLibrary::from_clips(
        vec![idle, walk, run, walk_aim, run_aim, fire, reload, hit, death, jump],
        &AnimClipSet::DEFAULT,
    )
    .expect("library");
    (skel, sm, lib)
}

fn pose_delta_bone(a: &gwe_anim::LocalPose, b: &gwe_anim::LocalPose, bone: usize) -> f32 {
    let x = a.bone(bone).unwrap();
    let y = b.bone(bone).unwrap();
    let ang = 2.0 * (x.rotation * y.rotation.conjugate()).xyz().length().min(1.0).asin();
    ang.max((x.translation - y.translation).length())
}

#[test]
fn l3_mask_and_legacy_parity() {
    let (skel, sm, lib) = l3_library();
    let mask = LayerMask::from_smparams(&skel, &sm, LayerProfile::UPPER_BODY.upper_parts);
    assert_eq!(mask.parts(), &["torso".to_string(), "head".to_string()]);
    for (bone, w) in [(0, 0.0), (1, 0.0), (2, 1.0), (3, 1.0), (4, 1.0), (5, 0.0)] {
        assert!((mask.weight(bone) - w).abs() < 1e-6, "bone {bone} weight {}", mask.weight(bone));
    }
    assert_eq!(mask.len(), 3);

    // Disabled profile: identical to the legacy single-clip machine.
    let mut legacy = AnimationStateMachine::new(&lib);
    let mut layered = LayeredAnimator::new(&lib, &skel, Some(&sm), LayerProfile::LEGACY);
    assert!(!layered.is_layered());
    let dt = 1.0 / 60.0;
    let mut scratch = PoseScratch::new();
    let mut lscratch = LayeredScratch::new();
    let signals = [
        AnimSignals::idle(),
        AnimSignals::moving(1.1),
        AnimSignals::moving(3.2),
        AnimSignals {
            aiming: true,
            speed: 1.1,
            ..Default::default()
        },
        AnimSignals {
            aiming: true,
            firing: true,
            ..Default::default()
        },
        AnimSignals {
            aiming: true,
            reloading: true,
            ..Default::default()
        },
        AnimSignals {
            hit_recent: true,
            ..Default::default()
        },
        AnimSignals {
            crouched: true,
            ..Default::default()
        },
    ];
    for sig in signals {
        for _ in 0..10 {
            let a = legacy.update(&lib, &sig, dt);
            let b = layered.update(&lib, &sig, dt);
            assert_eq!(a, b);
            assert_eq!(legacy.state(), layered.state());
            assert_eq!(legacy.time().to_bits(), layered.base_machine().time().to_bits());
            assert_eq!(legacy.events(), layered.events());
            let pa = machine_pose(&legacy, &lib, &skel, &mut scratch);
            let pb = layered_pose(&layered, &lib, &skel, &mut lscratch);
            assert!(max_pose_delta(&pa, &pb) < 1e-6);
        }
    }
}

#[test]
fn l3_aim_standing_keeps_base_legs_phase() {
    let (skel, sm, lib) = l3_library();
    let mut anim = LayeredAnimator::new(&lib, &skel, Some(&sm), LayerProfile::UPPER_BODY);
    let dt = 1.0 / 60.0;
    let sig = AnimSignals {
        aiming: true,
        ..Default::default()
    };
    for _ in 0..48 {
        anim.update(&lib, &sig, dt);
    }
    assert_eq!(anim.state(), AnimState::WalkAim);
    assert_eq!(anim.base_state(), AnimState::Idle);
    assert_eq!(anim.upper_state(), Some(AnimState::WalkAim));
    assert!((anim.upper_weight() - 1.0).abs() < 1e-6, "weight {}", anim.upper_weight());
    assert!(anim.base_machine().time() > 0.75, "base phase {}", anim.base_machine().time());

    let mut scratch = LayeredScratch::new();
    let mut pose = gwe_anim::LocalPose::bind(&skel);
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    let base_pose = machine_pose(anim.base_machine(), &lib, &skel, &mut PoseScratch::new());
    let upper = anim.upper_machine().expect("upper");
    let upper_clip = lib.clip(upper.clip_state());
    let upper_pose = sample_clip(&skel, upper_clip, upper.time());
    for bone in [0usize, 1, 5] {
        assert!(
            pose_delta_bone(&pose, &base_pose, bone) < 1e-4,
            "base bone {bone} changed by aim"
        );
    }
    for bone in [2usize, 3, 4] {
        assert!(
            pose_delta_bone(&pose, &upper_pose, bone) < 1e-3,
            "upper bone {bone} must come from the aim clip"
        );
    }
    // Legs keep moving while aiming: sample again after advancing.
    let mut pose2 = gwe_anim::LocalPose::bind(&skel);
    for _ in 0..8 {
        anim.update(&lib, &sig, dt);
    }
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose2);
    assert!(
        pose_delta_bone(&pose, &pose2, 0) > 1e-3,
        "leg phase must not freeze while aiming"
    );
    assert!(anim.base_machine().time() > 0.85);
}

#[test]
fn l3_fire_during_acceleration_and_reload_hit() {
    let (skel, sm, lib) = l3_library();
    let mut anim = LayeredAnimator::new(&lib, &skel, Some(&sm), LayerProfile::UPPER_BODY);
    let dt = 1.0 / 60.0;
    let walk = AnimSignals::moving(1.1);
    for _ in 0..20 {
        anim.update(&lib, &walk, dt);
    }
    assert_eq!(anim.base_state(), AnimState::Walk);
    let base_before = anim.base_machine().time();
    let mut scratch = LayeredScratch::new();
    let mut pose_before = gwe_anim::LocalPose::bind(&skel);
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose_before);

    let fire = AnimSignals {
        speed: 2.3,
        aiming: true,
        firing: true,
        ..Default::default()
    };
    let tr = anim.update(&lib, &fire, dt).expect("fire transition");
    assert_eq!(tr.to, AnimState::Fire);
    assert_eq!(anim.state(), AnimState::Fire);
    assert_eq!(anim.upper_state(), Some(AnimState::Fire));
    assert_eq!(anim.base_state(), AnimState::Run);
    assert!(anim.events().contains(&AnimEvent::Shot), "events {:?}", anim.events());
    // The base layer keeps its phase: the Walk->Run transfer preserves the
    // normalised phase and advances at the Run stride rate (no reset).
    let base_after = anim.base_machine().time();
    let walk_clip = lib.clip(AnimState::Walk);
    let run_clip = lib.clip(AnimState::Run);
    let expected_base = (transfer_clip_phase(walk_clip, base_before, run_clip)
        + dt * lib.stride_rate(AnimState::Run, 2.3))
        .rem_euclid(run_clip.duration);
    assert!(
        (base_after - expected_base).abs() < 1e-4,
        "base phase jumped: {base_before} -> {base_after}, expected {expected_base}"
    );
    for _ in 0..30 {
        anim.update(&lib, &fire, dt);
    }
    assert_eq!(anim.base_state(), AnimState::Run);
    assert!(anim.base_machine().time() > base_after);
    assert_eq!(anim.upper_state(), Some(AnimState::Fire));
    let upper = anim.upper_machine().expect("upper");
    let fire_clip = lib.clip(AnimState::Fire);
    let upper_pose = sample_clip(&skel, fire_clip, upper.time());
    let mut pose = gwe_anim::LocalPose::bind(&skel);
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    assert!(pose_delta_bone(&pose, &pose_before, 0) > 1e-3, "legs must keep moving");
    let base_pose = machine_pose(anim.base_machine(), &lib, &skel, &mut PoseScratch::new());
    for bone in [0usize, 1, 5] {
        assert!(pose_delta_bone(&pose, &base_pose, bone) < 1e-4, "leg {bone} must stay base");
    }
    for bone in [2usize, 3, 4] {
        assert!(
            pose_delta_bone(&pose, &upper_pose, bone) < 1e-3,
            "torso {bone} must be the Fire clip"
        );
    }

    // Reload interrupted by Hit: the base keeps running, the flinch is an
    // additive decaying correction, then it vanishes.
    let mut anim = LayeredAnimator::new(&lib, &skel, Some(&sm), LayerProfile::UPPER_BODY);
    let reload = AnimSignals {
        aiming: true,
        reloading: true,
        ..Default::default()
    };
    for _ in 0..30 {
        anim.update(&lib, &reload, dt);
    }
    assert_eq!(anim.upper_state(), Some(AnimState::Reload));
    let hit = AnimSignals {
        aiming: true,
        reloading: true,
        hit_recent: true,
        ..Default::default()
    };
    let mut base_phase = Vec::new();
    let mut mid_deviation = 0.0f32;
    let end_deviation: f32;
    for frame in 0..24 {
        anim.update(&lib, &hit, dt);
        if frame == 6 {
            let mut pose = gwe_anim::LocalPose::bind(&skel);
            anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
            let base_pose = machine_pose(anim.base_machine(), &lib, &skel, &mut PoseScratch::new());
            mid_deviation = pose_delta_bone(&pose, &base_pose, 2);
            for bone in [0usize, 1, 5] {
                assert!(
                    pose_delta_bone(&pose, &base_pose, bone) < 1e-4,
                    "unmasked bone {bone} must keep the base pose"
                );
            }
        }
        base_phase.push(anim.base_machine().time());
    }
    assert_eq!(anim.state(), AnimState::Hit);
    assert_eq!(anim.upper_state(), Some(AnimState::Hit));
    assert!(mid_deviation > 1e-3, "additive flinch expected, got {mid_deviation}");
    // Base advanced during the hit (no freeze) and its phase never reset.
    for w in base_phase.windows(2) {
        assert!(w[1] >= w[0] - 1e-6, "base phase went backwards");
    }
    assert!(base_phase.last().unwrap() > &0.0);
    // At the one-shot end the additive envelope reaches zero.
    let mut pose = gwe_anim::LocalPose::bind(&skel);
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    let base_pose = machine_pose(anim.base_machine(), &lib, &skel, &mut PoseScratch::new());
    end_deviation = pose_delta_bone(&pose, &base_pose, 2);
    assert!(end_deviation < 1e-4, "flinch must decay to zero, got {end_deviation}");
}

#[test]
fn l3_death_is_full_body() {
    let (skel, sm, lib) = l3_library();
    let mut anim = LayeredAnimator::new(&lib, &skel, Some(&sm), LayerProfile::UPPER_BODY);
    let dt = 1.0 / 60.0;
    let aim = AnimSignals {
        aiming: true,
        firing: true,
        speed: 2.3,
        ..Default::default()
    };
    for _ in 0..20 {
        anim.update(&lib, &aim, dt);
    }
    assert!(anim.upper_state().is_some());
    let dead = AnimSignals {
        dead: true,
        aiming: true,
        firing: true,
        speed: 2.3,
        ..Default::default()
    };
    anim.update(&lib, &dead, dt);
    assert_eq!(anim.state(), AnimState::Death);
    assert_eq!(anim.base_state(), AnimState::Death);
    assert_eq!(anim.upper_state(), None);
    assert_eq!(anim.upper_weight(), 0.0);
    for _ in 0..20 {
        anim.update(&lib, &dead, dt);
    }
    let mut scratch = LayeredScratch::new();
    let mut pose = gwe_anim::LocalPose::bind(&skel);
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    let death_clip = lib.clip(AnimState::Death);
    let expected = sample_clip(&skel, death_clip, anim.base_machine().time());
    assert!(max_pose_delta(&pose, &expected) < 1e-4);
}

#[test]
fn l3_real_hero_layering() {
    let Some(root) = root() else {
        eprintln!("skip real hero assets: synthetic L3 tests cover the rules");
        return;
    };
    let ogf_data = root
        .read("meshes/actors/stalker_hero/stalker_hero_1.ogf")
        .expect("hero ogf");
    let ogf = OgfFile::parse(&ogf_data).expect("ogf");
    let mut skel = Skeleton::from_ogf(&ogf).expect("skeleton");
    let omf_data = root
        .read("meshes/actors/stalker_animation.omf")
        .expect("omf");
    let omf = OmfFile::parse(&omf_data).expect("omf");
    let sp = omf.smparams.as_ref().expect("smparams");
    skel.apply_smparams(sp);
    let lib = AnimLibrary::from_omf(&omf, &skel).expect("library");

    // Mask from the hero OMF partitions: legs (bip01_spine, pelvis, thighs,
    // root) stay with the base; spine1/spine2 and the arms/head are upper.
    let mask = LayerMask::upper_body(&skel, sp);
    assert_eq!(mask.parts(), &["torso".to_string(), "head".to_string()]);
    assert_eq!(mask.len(), 34, "torso 30 + head 4 bones");
    for name in ["bip01_spine", "bip01_pelvis", "root_stalker", "bip01_l_thigh", "bip01_l_toe0"] {
        let b = skel.find_bone(name).expect(name);
        assert_eq!(mask.weight(b), 0.0, "{name} must stay in the base layer");
    }
    for name in ["bip01_spine1", "bip01_spine2", "bip01_r_hand", "bip01_l_hand", "bip01_head"] {
        let b = skel.find_bone(name).expect(name);
        assert_eq!(mask.weight(b), 1.0, "{name} must be an upper bone");
    }

    let damage = lib.clip(AnimState::Hit);
    assert!(damage.is_static_pose() && damage.is_fx);
    assert_eq!(damage.name, "norm_damage_0");

    let dt = 1.0 / 60.0;
    let mut scratch = LayeredScratch::new();
    let mut pose = gwe_anim::LocalPose::bind(&skel);
    let mut base_pose = gwe_anim::LocalPose::bind(&skel);
    let mut globals = vec![Mat4::IDENTITY; skel.bone_count()];

    // Standing aim: the legs keep the base Idle pose; the torso comes from
    // the aim clip.
    let toe = skel.find_bone("bip01_l_toe0").expect("left toe");
    let mut anim = LayeredAnimator::new(&lib, &skel, Some(sp), LayerProfile::UPPER_BODY);
    let aim = AnimSignals {
        aiming: true,
        ..Default::default()
    };
    for _ in 0..48 {
        anim.update(&lib, &aim, dt);
    }
    assert_eq!(anim.state(), AnimState::WalkAim);
    assert_eq!(anim.base_state(), AnimState::Idle);
    assert_eq!(anim.upper_state(), Some(AnimState::WalkAim));
    assert!(
        (anim.upper_weight() - 1.0).abs() < 1e-6,
        "weight {}",
        anim.upper_weight()
    );
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    let upper = anim.upper_machine().expect("upper");
    let upper_clip = lib.clip(upper.clip_state());
    let upper_pose = sample_clip(&skel, upper_clip, upper.time());
    let base_pose_now = machine_pose(anim.base_machine(), &lib, &skel, &mut PoseScratch::new());
    for bone in 0..skel.bone_count() {
        if mask.weight(bone) == 0.0 {
            assert!(
                pose_delta_bone(&pose, &base_pose_now, bone) < 1e-4,
                "base bone {} must keep base pose",
                skel.bone_name(bone)
            );
        } else {
            assert!(
                pose_delta_bone(&pose, &upper_pose, bone) < 5e-3,
                "upper bone {} must come from the aim clip",
                skel.bone_name(bone)
            );
        }
    }
    // The leg phase keeps advancing while standing aimed.
    let leg_pose_before = pose.clone();
    for _ in 0..8 {
        anim.update(&lib, &aim, dt);
    }
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    let thigh = skel.find_bone("bip01_l_thigh").expect("left thigh");
    assert!(
        pose_delta_bone(&pose, &leg_pose_before, thigh) > 1e-5,
        "leg phase must not freeze while aiming"
    );
    // Walking aim: the legs keep the base walk (large foot travel), the torso
    // is the aim clip. The legacy aim clip freezes the legs (foot Z ~0.1 mm).
    let mut walk_anim = LayeredAnimator::new(&lib, &skel, Some(sp), LayerProfile::UPPER_BODY);
    let mut walk_legacy = AnimationStateMachine::new(&lib);
    let walk_aim = AnimSignals {
        aiming: true,
        speed: 1.1,
        ..Default::default()
    };
    let mut layered_z = Vec::new();
    let mut legacy_z = Vec::new();
    for frame in 0..120 {
        walk_anim.update(&lib, &walk_aim, dt);
        walk_legacy.update(&lib, &walk_aim, dt);
        walk_anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
        let lp = machine_pose(&walk_legacy, &lib, &skel, &mut PoseScratch::new());
        if frame >= 30 {
            compute_global_matrices(&skel, &pose, &mut globals);
            layered_z.push(globals[toe].transform_point3(Vec3::ZERO).z);
            compute_global_matrices(&skel, &lp, &mut globals);
            legacy_z.push(globals[toe].transform_point3(Vec3::ZERO).z);
        }
    }
    let range = |v: &[f32]| {
        let mn = v.iter().cloned().fold(f32::INFINITY, f32::min);
        let mx = v.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
        mx - mn
    };
    let layered_range = range(&layered_z);
    let legacy_range = range(&legacy_z);
    eprintln!(
        "walking aim foot Z range: layered {layered_range:.4} m, legacy {legacy_range:.5} m"
    );
    assert_eq!(walk_anim.state(), AnimState::WalkAim);
    assert_eq!(walk_anim.base_state(), AnimState::Walk);
    assert!(
        layered_range > legacy_range * 10.0 && layered_range > 0.2,
        "layered aim foot range {layered_range} vs legacy {legacy_range}"
    );
    // Restore the standing aim pose for the seam and grip checks below.
    let mut anim = LayeredAnimator::new(&lib, &skel, Some(sp), LayerProfile::UPPER_BODY);
    for _ in 0..48 {
        anim.update(&lib, &aim, dt);
    }
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    let upper = anim.upper_machine().expect("upper");
    let upper_clip = lib.clip(upper.clip_state());
    let upper_pose = sample_clip(&skel, upper_clip, upper.time());
    // Seam and grip: hierarchy is finite, the hand stays attached to the
    // layered spine chain, and the hand local equals the upper clip local.
    compute_global_matrices(&skel, &pose, &mut globals);
    assert!(globals.iter().all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
    let spine1 = skel.find_bone("bip01_spine1").unwrap();
    let spine2 = skel.find_bone("bip01_spine2").unwrap();
    let r_hand = skel.find_bone("bip01_r_hand").unwrap();
    let hand_pos = globals[r_hand].transform_point3(Vec3::ZERO);
    let spine_pos = globals[spine2].transform_point3(Vec3::ZERO);
    let reach = (hand_pos - spine_pos).length();
    assert!(reach > 0.05 && reach < 1.0, "hand reach {reach}");
    let expected_parent = globals[spine1] * pose.bone(spine2).unwrap().to_mat4();
    let d = (globals[spine2] - expected_parent).to_cols_array();
    assert!(d.iter().all(|v| v.abs() < 1e-4), "spine seam mismatch");
    assert!(
        pose_delta_bone(&pose, &upper_pose, r_hand) < 5e-3,
        "grip hand must be the upper clip hand"
    );

    // Aim while walking: torso from the aim clip, legs keep walking.
    let mut anim = LayeredAnimator::new(&lib, &skel, Some(sp), LayerProfile::UPPER_BODY);
    let walk_aim = AnimSignals {
        aiming: true,
        speed: 1.1,
        ..Default::default()
    };
    for _ in 0..60 {
        anim.update(&lib, &walk_aim, dt);
    }
    assert_eq!(anim.base_state(), AnimState::Walk);
    assert_eq!(anim.upper_state(), Some(AnimState::WalkAim));
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    let upper = anim.upper_machine().expect("upper");
    let upper_clip = lib.clip(upper.clip_state());
    let upper_pose = sample_clip(&skel, upper_clip, upper.time());
    let base_time = anim.base_machine().time();
    anim.base_machine()
        .sample_pose(&lib, &skel, &mut base_pose);
    for bone in 0..skel.bone_count() {
        if mask.weight(bone) == 0.0 {
            assert!(pose_delta_bone(&pose, &base_pose, bone) < 1e-4);
        } else {
            assert!(pose_delta_bone(&pose, &upper_pose, bone) < 5e-3);
        }
    }
    assert!(base_time > 0.0);
    // Walk phase was not reset by the aim overlay.
    for _ in 0..10 {
        anim.update(&lib, &walk_aim, dt);
    }
    assert!(anim.base_machine().time() != base_time);
    // Fire while accelerating: the base Walk->Run transition does not reset
    // the legs; the upper overlay is the Fire clip and emits Shot.
    let fire = AnimSignals {
        aiming: true,
        firing: true,
        speed: 2.3,
        ..Default::default()
    };
    let base_before = anim.base_machine().time();
    let tr = anim.update(&lib, &fire, dt).expect("fire");
    assert_eq!(tr.to, AnimState::Fire);
    assert!(anim.events().contains(&AnimEvent::Shot));
    assert_eq!(anim.base_state(), AnimState::Run);
    assert_eq!(anim.upper_state(), Some(AnimState::Fire));
    let base_after = anim.base_machine().time();
    let walk_clip = lib.clip(AnimState::Walk);
    let run_clip = lib.clip(AnimState::Run);
    let expected_base = (transfer_clip_phase(walk_clip, base_before, run_clip)
        + dt * lib.stride_rate(AnimState::Run, 2.3))
        .rem_euclid(run_clip.duration);
    assert!(
        (base_after - expected_base).abs() < 1e-3,
        "base phase {base_before} -> {base_after}, expected {expected_base}"
    );
    for _ in 0..30 {
        anim.update(&lib, &fire, dt);
    }
    assert_eq!(anim.base_state(), AnimState::Run);
    assert!(anim.base_machine().time() != base_after);

    // Reload interrupted by Hit.
    let mut anim = LayeredAnimator::new(&lib, &skel, Some(sp), LayerProfile::UPPER_BODY);
    let reload = AnimSignals {
        aiming: true,
        reloading: true,
        ..Default::default()
    };
    for _ in 0..30 {
        anim.update(&lib, &reload, dt);
    }
    assert_eq!(anim.upper_state(), Some(AnimState::Reload));
    let hit = AnimSignals {
        aiming: true,
        reloading: true,
        hit_recent: true,
        ..Default::default()
    };
    let base_t0 = anim.base_machine().time();
    for _ in 0..8 {
        anim.update(&lib, &hit, dt);
    }
    assert_eq!(anim.state(), AnimState::Hit);
    assert_eq!(anim.upper_state(), Some(AnimState::Hit));
    assert!(
        anim.base_machine().time() != base_t0,
        "base must keep animating during the hit"
    );
    anim.sample_pose_into(&lib, &skel, &mut scratch, &mut pose);
    let base_pose = machine_pose(anim.base_machine(), &lib, &skel, &mut PoseScratch::new());
    let r_hand = skel.find_bone("bip01_r_hand").unwrap();
    let deviation = pose_delta_bone(&pose, &base_pose, r_hand);
    assert!(deviation > 1e-3, "additive hit correction expected, got {deviation}");
    for bone in 0..skel.bone_count() {
        if mask.weight(bone) == 0.0 {
            assert!(pose_delta_bone(&pose, &base_pose, bone) < 1e-4);
        }
    }
}

// ---------------------------------------------------------------------------
// L5: directional clips
// ---------------------------------------------------------------------------

#[test]
fn l5_synthetic_directional_signs() {
    let ogf_file = OgfFile::parse(&ogf_bytes(&[
        ("root", "", [0.0; 3], [0.0; 3]),
        ("bip01_l_toe0", "root", [0.0; 3], [0.0, 0.0, 0.0]),
        ("bip01_r_toe0", "root", [0.0; 3], [0.0, 0.0, 0.0]),
    ]))
    .expect("ogf");
    let skel = Skeleton::from_ogf(&ogf_file).expect("skeleton");
    let foot_clip = |name: &str, dir: LocomotionDirection| -> AnimationClip {
        let keys = 30usize;
        let (ax, az) = dir.travel_axis();
        // During stance the foot slides opposite to the travel direction.
        let translations: Vec<Vec3> = (0..keys)
            .map(|i| {
                let t = i as f32 / (keys - 1) as f32;
                let d = 0.4 * (t - 0.5);
                Vec3::new(-ax * d, 0.0, -az * d)
            })
            .collect();
        let mut tracks: Vec<Option<BoneTrack>> = vec![None; 3];
        tracks[1] = Some(BoneTrack::new(vec![Quat::IDENTITY; keys], translations));
        AnimationClip::from_tracks(name, keys as u32, tracks).with_events(vec![ClipEventRange {
            name: "Left foot".into(),
            intervals: vec![(0.0, 0.9)],
        }])
    };
    let mut clips = Vec::new();
    for gait in LocomotionGait::ALL {
        for dir in LocomotionDirection::ALL {
            let name = DirectionalClipSet::DEFAULT.candidate(gait, dir);
            clips.push(foot_clip(name, dir));
        }
    }
    let report = check_directional_clips(&skel, &DirectionalClipSet::DEFAULT, &clips);
    assert_eq!(report.len(), 8);
    for c in &report {
        assert!(c.ok, "{:?}", c);
        assert_eq!(c.measured, Some(c.expected));
        assert!(c.speed > 0.2, "speed {}", c.speed);
    }
    // A clip with the wrong sign is reported as a mismatch.
    let wrong = foot_clip("norm_run_back_0", LocomotionDirection::Forward);
    let report = check_directional_clips(
        &skel,
        &DirectionalClipSet::DEFAULT,
        &[wrong],
    );
    assert_eq!(report.len(), 1);
    assert_eq!(report[0].expected, LocomotionDirection::Backward);
    assert_eq!(report[0].measured, Some(LocomotionDirection::Forward));
    assert!(!report[0].ok);
    // Table names.
    assert_eq!(
        DirectionalClipSet::DEFAULT.candidate(LocomotionGait::Walk, LocomotionDirection::Left),
        "norm_walk_ls_0"
    );
    assert_eq!(
        DirectionalClipSet::DEFAULT.candidate(LocomotionGait::Run, LocomotionDirection::Backward),
        "norm_run_back_0"
    );
    assert_eq!(
        DirectionalClipSet::DEFAULT.name_for_velocity(LocomotionGait::Walk, 0.0, 1.0),
        Some("norm_walk_rs_0")
    );
    assert_eq!(
        DirectionalClipSet::DEFAULT.name_for_velocity(LocomotionGait::Walk, 0.0, 0.0),
        None
    );
    // Selector API round trip.
    let mut sel = DirectionSelector::default();
    assert_eq!(sel.update(1.0, 0.0), Some(LocomotionDirection::Forward));
    assert_eq!(sel.update(0.1, 1.2), Some(LocomotionDirection::Right));
}

#[test]
fn l5_real_directional_clips_check_signs() {
    let Some(root) = root() else {
        eprintln!("skip real directional clips: synthetic L5 test covers the signs");
        return;
    };
    let ogf_data = root
        .read("meshes/actors/stalker_hero/stalker_hero_1.ogf")
        .expect("hero ogf");
    let ogf = OgfFile::parse(&ogf_data).expect("ogf");
    let mut skel = Skeleton::from_ogf(&ogf).expect("skeleton");
    let omf_data = root
        .read("meshes/actors/stalker_animation.omf")
        .expect("omf");
    let omf = OmfFile::parse(&omf_data).expect("omf");
    let sp = omf.smparams.as_ref().expect("smparams");
    skel.apply_smparams(sp);
    let ms = omf.motions.as_ref().expect("motions");
    let mut clips = Vec::new();
    for gait in LocomotionGait::ALL {
        for dir in LocomotionDirection::ALL {
            let name = DirectionalClipSet::DEFAULT.candidate(gait, dir);
            let m = ms
                .motions
                .iter()
                .find(|m| m.name.eq_ignore_ascii_case(name))
                .unwrap_or_else(|| panic!("motion {name} missing"));
            let clip = AnimationClip::from_motion_chunk_with_params(m, Some(sp), &skel)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                clip.events.iter().any(|e| e.name.to_ascii_lowercase().contains("foot")),
                "{name} has no foot marks"
            );
            clips.push(clip);
        }
    }
    let report = check_directional_clips(&skel, &DirectionalClipSet::DEFAULT, &clips);
    assert_eq!(report.len(), 8);
    for c in &report {
        eprintln!(
            "{}: expected {:?}, measured {:?}, speed {:.2} m/s, ok {}",
            c.name, c.expected, c.measured, c.speed, c.ok
        );
        assert!(c.ok, "{c:?}");
        assert!(c.speed > 0.5, "{}: implausible travel speed {}", c.name, c.speed);
    }
    // Spot-check a single clip measurement API.
    let walk_fwd = clips
        .iter()
        .find(|c| c.name == "norm_walk_fwd_0")
        .expect("walk fwd");
    let travel = measure_stance_travel(&skel, walk_fwd).expect("travel");
    assert!(travel.agrees_with(LocomotionDirection::Forward));
    assert!(travel.speed > 0.8, "walk forward speed {}", travel.speed);
}







