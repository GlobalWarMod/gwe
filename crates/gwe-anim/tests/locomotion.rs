//! L1 free-locomotion profile tests (plan 57/L1): synthetic clip selection
//! and stride calibration, A2 fallback to the next candidate when a
//! motion record is truncated, and the real-asset foot-slip measurement.

use std::path::PathBuf;

use glam::{Mat4, Vec3};
use gwe_anim::{
    sample_clip, stride_rate, AnimClipSet, AnimLibrary, AnimSignals, AnimState,
    AnimationStateMachine, AnimationClip, LocomotionProfile, Skeleton, WALK_ALT_STRIDE_SPEED,
    RUN_ALT_STRIDE_SPEED, WALK_STRIDE_SPEED, RUN_STRIDE_SPEED,
};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::{chunk_id, mt_type, OgfFile, OGF_FORMAT_VERSION};
use gwe_assets_xray::omf::OmfFile;

const DATA_INSTALL: &str = r"D:\Games\GlobalWarRust";

// ---------------------------------------------------------------------------
// Synthetic OGF / OMF builders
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

fn header_bytes() -> Vec<u8> {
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
    header
}

fn bone_names_chunk(bones: &[(&str, &str)]) -> Vec<u8> {
    let mut names = Vec::new();
    names.extend_from_slice(&(bones.len() as u32).to_le_bytes());
    for (name, parent) in bones {
        names.extend_from_slice(&z(name));
        names.extend_from_slice(&z(parent));
        for v in [
            1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.1, 0.1, 0.1,
        ] {
            names.extend_from_slice(&v.to_le_bytes());
        }
    }
    names
}

fn three_bone_ogf() -> OgfFile {
    let bones = [("root", ""), ("mid", "root"), ("tip", "mid")];
    let data = [
        chunk(chunk_id::OGF_HEADER, &header_bytes()),
        chunk(chunk_id::OGF_S_BONE_NAMES, &bone_names_chunk(&bones)),
    ]
    .concat();
    OgfFile::parse(&data).expect("synthetic OGF")
}

/// `S_SMPARAMS` v4: one part with `bones`, definitions with `speed`.
fn smparams_with_defs(bones: &[(&str, u32)], defs: &[(&str, f32)]) -> Vec<u8> {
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
    for (i, (name, speed)) in defs.iter().enumerate() {
        p.extend_from_slice(&z(name));
        p.extend_from_slice(&0u32.to_le_bytes()); // flags
        p.extend_from_slice(&0u16.to_le_bytes()); // bone_or_part
        p.extend_from_slice(&(i as u16).to_le_bytes()); // motion chunk index
        p.extend_from_slice(&speed.to_le_bytes());
        for _ in 0..3 {
            p.extend_from_slice(&1.0f32.to_le_bytes());
        }
        p.extend_from_slice(&0u32.to_le_bytes()); // marks
    }
    p
}

/// One constant-rotation channel (`FL_RKEY_ABSENT`) with `init_t`.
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

fn complete_motion(name: &str, phase: f32) -> Vec<u8> {
    let ident = [0.0, 0.0, 0.0, 1.0];
    let ch_root = rot_channel(ident, [0.0, 0.0, 0.0]);
    let ch_mid = rot_channel(ident, [0.0, 1.0, 0.0]);
    let ch_tip = rot_channel(ident, [phase, 0.5, 0.0]);
    motion_payload(name, 30, &[ch_root, ch_mid, ch_tip])
}

/// OMF with 3 slots (`root`=0, `mid`=1, `tip`=2) and the given defs/motions in
/// the same order.
fn synthetic_omf(defs: &[(&str, f32)], motions: &[Vec<u8>]) -> Vec<u8> {
    let sp = smparams_with_defs(&[("root", 0), ("mid", 1), ("tip", 2)], defs);
    let mut set = Vec::new();
    // Chunk 0: motion count.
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

fn decode_library(bytes: &[u8], set: &AnimClipSet) -> AnimLibrary {
    let ogf = three_bone_ogf();
    let mut skel = Skeleton::from_ogf(&ogf).expect("skeleton");
    let omf = OmfFile::parse(bytes).expect("omf");
    skel.apply_smparams(omf.smparams.as_ref().expect("smparams"));
    AnimLibrary::from_omf_with(&omf, &skel, set).expect("library")
}

/// Five synthetic locomotion clips; `norm_walk_fwd_1` has `Def::speed = 2.0`
/// to prove the profile divides by `v_ref` only once.
fn locomotion_omf() -> Vec<u8> {
    let defs: [(&str, f32); 5] = [
        ("norm_idle_0", 1.0),
        ("norm_walk_fwd_0", 1.0),
        ("norm_walk_fwd_1", 2.0),
        ("norm_run_fwd_0", 1.0),
        ("norm_run_fwd_1", 1.0),
    ];
    let motions = vec![
        complete_motion("norm_idle_0", 0.0),
        complete_motion("norm_walk_fwd_0", 0.1),
        complete_motion("norm_walk_fwd_1", 0.2),
        complete_motion("norm_run_fwd_0", 0.3),
        complete_motion("norm_run_fwd_1", 0.4),
    ];
    synthetic_omf(&defs, &motions)
}

fn same_bits(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits()
}

// ---------------------------------------------------------------------------
// Synthetic profile behaviour
// ---------------------------------------------------------------------------

#[test]
fn legacy_profile_keeps_zero_variants_and_old_rate_bit_for_bit() {
    let set = AnimClipSet::DEFAULT;
    assert!(!set.profile().is_enabled());
    assert_eq!(set.candidates(AnimState::Walk)[0], "norm_walk_fwd_0");
    assert_eq!(set.candidates(AnimState::Run)[0], "norm_run_fwd_0");

    let lib = decode_library(&locomotion_omf(), &set);
    assert_eq!(lib.locomotion_profile(), LocomotionProfile::LEGACY);
    assert_eq!(lib.clip_name(AnimState::Walk), "norm_walk_fwd_0");
    assert_eq!(lib.clip_name(AnimState::Run), "norm_run_fwd_0");
    assert_eq!(lib.clip_name(AnimState::Idle), "norm_idle_0");

    // The legacy rate is bit-identical to the free function, including clamps
    // and non-finite inputs.
    for state in AnimState::ALL {
        for speed in [
            0.0f32,
            0.25,
            1.1,
            2.2,
            3.0,
            7.5,
            -1.0,
            f32::NAN,
            f32::INFINITY,
        ] {
            let old = stride_rate(state, speed);
            assert!(same_bits(lib.stride_rate(state, speed), old), "{state:?} @ {speed}");
            assert!(same_bits(
                LocomotionProfile::LEGACY.stride_rate(state, speed),
                old
            ));
        }
    }
    assert!(same_bits(
        lib.stride_rate(AnimState::Walk, 1.1),
        1.0
    ));
    assert!(same_bits(
        lib.stride_rate(AnimState::Run, 3.0),
        1.0
    ));
    assert_eq!(WALK_STRIDE_SPEED, 1.1);
    assert_eq!(RUN_STRIDE_SPEED, 3.0);
}

#[test]
fn free_profile_selects_alt_variants_and_calibrated_rate() {
    let set = AnimClipSet::DEFAULT.with_profile(LocomotionProfile::FREE_ALT);
    assert!(set.profile().is_enabled());
    assert_eq!(set.candidates(AnimState::Walk)[0], "norm_walk_fwd_1");
    assert_eq!(set.candidates(AnimState::Run)[0], "norm_run_fwd_1");
    // Fallback order after the `_1` variant still keeps the `_0` clip.
    assert_eq!(set.candidates(AnimState::Walk)[1], "norm_walk_fwd_0");
    assert_eq!(set.candidates(AnimState::Run)[1], "norm_run_fwd_0");

    let lib = decode_library(&locomotion_omf(), &set);
    assert_eq!(lib.locomotion_profile(), LocomotionProfile::FREE_ALT);
    assert_eq!(lib.clip_name(AnimState::Walk), "norm_walk_fwd_1");
    assert_eq!(lib.clip_name(AnimState::Run), "norm_run_fwd_1");

    // `rate = achieved speed / v_ref`; the authored `MotionDef::speed = 2.0`
    // of `norm_walk_fwd_1` is already inside `v_ref` and not applied twice.
    let walk_rate = lib.stride_rate(AnimState::Walk, 1.1);
    assert!(
        (walk_rate - 1.1 / WALK_ALT_STRIDE_SPEED).abs() < 1e-6,
        "walk rate {walk_rate}"
    );
    let run_rate = lib.stride_rate(AnimState::Run, 3.0);
    assert!(
        (run_rate - 3.0 / RUN_ALT_STRIDE_SPEED).abs() < 1e-6,
        "run rate {run_rate}"
    );
    // Clamped like the legacy rate and neutral for non-locomotion states.
    assert_eq!(lib.stride_rate(AnimState::Walk, 100.0), 3.0);
    assert_eq!(lib.stride_rate(AnimState::Walk, 0.0), 0.25);
    assert_eq!(lib.stride_rate(AnimState::Fire, 3.0), 1.0);
    assert_eq!(lib.stride_rate(AnimState::Walk, f32::NAN), 1.0);

    // Explicit `v_ref` values override the trial constants.
    let custom = LocomotionProfile::with_v_refs(1.25, 3.5);
    assert_eq!(custom.v_ref(AnimState::Walk), Some(1.25));
    assert_eq!(custom.v_ref(AnimState::RunAim), Some(3.5));
    assert_eq!(custom.v_ref(AnimState::Idle), None);
    assert!((custom.stride_rate(AnimState::Walk, 1.25) - 1.0).abs() < 1e-6);
    // Invalid v_ref falls back to the `_1` constants.
    let sanitized = LocomotionProfile::with_v_refs(f32::NAN, -2.0);
    assert_eq!(sanitized.v_ref(AnimState::Walk), Some(WALK_ALT_STRIDE_SPEED));
    assert_eq!(sanitized.v_ref(AnimState::Run), Some(RUN_ALT_STRIDE_SPEED));

    // The state machine advances the locomotion phase by `dt * rate`.
    let mut sm = AnimationStateMachine::new(&lib);
    sm.reset(&lib, AnimState::Walk);
    let walk = AnimSignals::moving(1.1);
    sm.update_with_rate(&lib, &walk, 0.1, walk_rate);
    assert!(
        (sm.time() - 0.1 * walk_rate).abs() < 1e-5,
        "time {}",
        sm.time()
    );

    // Disabling the profile restores the legacy candidates.
    let mut restored = set.clone();
    restored.set_profile(LocomotionProfile::LEGACY);
    assert_eq!(restored.candidates(AnimState::Walk)[0], "norm_walk_fwd_0");
    assert_eq!(restored.candidates(AnimState::Run)[0], "norm_run_fwd_0");
    let legacy_lib = decode_library(&locomotion_omf(), &restored);
    assert_eq!(legacy_lib.clip_name(AnimState::Walk), "norm_walk_fwd_0");
}

#[test]
fn truncated_alt_motion_is_rejected_and_next_candidate_wins() {
    // `norm_walk_fwd_1` is stored with only one of the three slot channels;
    // `norm_walk_fwd_0` is complete.
    let truncated = motion_payload(
        "norm_walk_fwd_1",
        30,
        &[rot_channel([0.0, 0.0, 0.0, 1.0], [0.0, 0.0, 0.0])],
    );
    let defs: [(&str, f32); 5] = [
        ("norm_idle_0", 1.0),
        ("norm_walk_fwd_0", 1.0),
        ("norm_walk_fwd_1", 1.0),
        ("norm_run_fwd_0", 1.0),
        ("norm_run_fwd_1", 1.0),
    ];
    let motions = vec![
        complete_motion("norm_idle_0", 0.0),
        complete_motion("norm_walk_fwd_0", 0.1),
        truncated,
        complete_motion("norm_run_fwd_0", 0.3),
        complete_motion("norm_run_fwd_1", 0.4),
    ];
    let bytes = synthetic_omf(&defs, &motions);
    let set = AnimClipSet::DEFAULT.with_profile(LocomotionProfile::FREE_ALT);
    let lib = decode_library(&bytes, &set);
    assert_eq!(lib.clip_name(AnimState::Walk), "norm_walk_fwd_0");
    // One diagnostic for the rejected resource, naming the reason.
    let rejected: Vec<&String> = lib
        .rejections()
        .iter()
        .filter(|r| r.starts_with("norm_walk_fwd_1:"))
        .collect();
    assert_eq!(rejected.len(), 1, "rejections: {:?}", lib.rejections());
    assert!(
        rejected[0].contains("incomplete"),
        "diagnostic: {}",
        rejected[0]
    );
    assert!(
        lib.rejections().iter().all(|r| !r.starts_with("norm_walk_fwd_0:")),
        "valid clips must not be rejected: {:?}",
        lib.rejections()
    );
}

// ---------------------------------------------------------------------------
// Real-asset foot-slip measurement (plan 57 L1 / §10)
// ---------------------------------------------------------------------------

fn root() -> Option<AssetRoot> {
    let p = PathBuf::from(DATA_INSTALL);
    if p.join("gamedata").is_dir() {
        AssetRoot::open(p).ok()
    } else {
        None
    }
}

/// One bind-space vertex with its skin influences.
struct FootVertex {
    pos: Vec3,
    weights: Vec<(usize, f32)>,
}

fn collect_feet(ogf: &OgfFile, skel: &Skeleton) -> (Vec<FootVertex>, Vec<FootVertex>) {
    let l_foot = skel.find_bone("bip01_l_foot").expect("left foot bone");
    let l_toe = skel.find_bone("bip01_l_toe0").expect("left toe bone");
    let r_foot = skel.find_bone("bip01_r_foot").expect("right foot bone");
    let r_toe = skel.find_bone("bip01_r_toe0").expect("right toe bone");

    let mut left_raw: Vec<FootVertex> = Vec::new();
    let mut right_raw: Vec<FootVertex> = Vec::new();
    for child in &ogf.children {
        let (Some(v), Some(ind)) = (child.vertices.as_ref(), child.indices.as_ref()) else {
            continue;
        };
        if v.count == 0 || v.stride == 0 {
            continue;
        }
        let stride = v.stride as usize;
        let mut used = vec![false; v.count as usize];
        for c in ind.raw.chunks_exact(2) {
            let idx = u16::from_le_bytes([c[0], c[1]]) as usize;
            if idx < used.len() {
                used[idx] = true;
            }
        }
        let fmt = v.format;
        if fmt != 2 && fmt != 3 {
            continue;
        }
        let id_count = fmt as usize;
        let pos_off = id_count * 2;
        let w_off = pos_off + 12 + 36;
        for i in 0..v.count as usize {
            if !used[i] {
                continue;
            }
            let base = i * stride;
            if base + stride > v.raw.len() {
                break;
            }
            let rec = &v.raw[base..base + stride];
            let f = |off: usize| {
                f32::from_le_bytes(rec[off..off + 4].try_into().expect("f32 bytes"))
            };
            let pos = Vec3::new(f(pos_off), f(pos_off + 4), f(pos_off + 8));
            let mut ids = Vec::with_capacity(id_count);
            for k in 0..id_count {
                let id = u16::from_le_bytes(rec[k * 2..k * 2 + 2].try_into().expect("u16"))
                    as usize;
                ids.push(id);
            }
            let mut weights = vec![0.0f32; id_count];
            if fmt == 2 {
                let w = f(w_off);
                weights[0] = 1.0 - w;
                weights[1] = w;
            } else {
                weights[0] = f(w_off);
                weights[1] = f(w_off + 4);
                weights[2] = (1.0 - weights[0] - weights[1]).max(0.0);
            }
            let infl: Vec<(usize, f32)> = ids
                .into_iter()
                .zip(weights)
                .filter(|&(_, w)| w > 0.0)
                .collect();
            let l_sum: f32 = infl
                .iter()
                .filter(|&&(b, _)| b == l_foot || b == l_toe)
                .map(|&(_, w)| w)
                .sum();
            let r_sum: f32 = infl
                .iter()
                .filter(|&&(b, _)| b == r_foot || b == r_toe)
                .map(|&(_, w)| w)
                .sum();
            if l_sum > 0.95 {
                left_raw.push(FootVertex { pos, weights: infl });
            } else if r_sum > 0.95 {
                right_raw.push(FootVertex { pos, weights: infl });
            }
        }
    }
    fn lowest(verts: Vec<FootVertex>) -> Vec<FootVertex> {
        let low = verts
            .iter()
            .map(|v| v.pos.y)
            .fold(f32::INFINITY, f32::min);
        verts
            .into_iter()
            .filter(|v| v.pos.y < low + 0.01)
            .collect()
    }
    (lowest(left_raw), lowest(right_raw))
}

/// Per-sample trajectories of one foot over its stance interval.
struct Trial {
    t: Vec<f32>,
    sole: Vec<Vec3>,
    toe: Vec<Vec3>,
}

fn trial(
    skel: &Skeleton,
    clip: &AnimationClip,
    feet: &[FootVertex],
    toe_bone: usize,
    marks: &gwe_assets_xray::skeleton::MotionDef,
    mark_name: &str,
) -> Trial {
    let mark = marks
        .marks
        .iter()
        .find(|m| m.name.eq_ignore_ascii_case(mark_name))
        .unwrap_or_else(|| {
            panic!(
                "mark '{mark_name}' missing on '{}'; have {:?}",
                marks.name,
                marks.marks.iter().map(|m| m.name.as_str()).collect::<Vec<_>>()
            )
        });
    let dur = clip.duration;
    let (start, end) = match mark.intervals.as_slice() {
        [a, b] => {
            assert!(a.0 <= 0.0 && dur - b.1 <= 1.0 / 30.0 + 1e-4, "unexpected two-span mark");
            (b.0, dur + a.1)
        }
        [(a, b)] => (*a, *b),
        other => panic!("unexpected mark intervals {other:?}"),
    };
    let start = start.max(0.0);
    let samples = 301usize;
    let mut t = Vec::with_capacity(samples);
    let mut sole = Vec::with_capacity(samples);
    let mut toe = Vec::with_capacity(samples);
    let mut skin = vec![Mat4::IDENTITY; skel.bone_count()];
    for i in 0..samples {
        let time = start + (end - start) * i as f32 / (samples - 1) as f32;
        let pose = sample_clip(skel, clip, time);
        gwe_anim::compute_skin_matrices(skel, &pose, &mut skin);
        let mut sum = Vec3::ZERO;
        for v in feet {
            let mut p = Vec3::ZERO;
            for &(bone, w) in &v.weights {
                p += w * skin[bone].transform_point3(v.pos);
            }
            sum += p;
        }
        sole.push(sum / feet.len() as f32);
        let mut globals = vec![Mat4::IDENTITY; skel.bone_count()];
        gwe_anim::compute_global_matrices(skel, &pose, &mut globals);
        toe.push(globals[toe_bone].transform_point3(Vec3::ZERO));
        t.push(time);
    }
    Trial { t, sole, toe }
}

/// Peak horizontal slip in cm over the stance for a body travel speed
/// `v_ref` (plan 57 §10): `hypot(dx, dz + v_ref * (t - t0))`.
fn peak_cm(t: &[f32], points: &[Vec3], v_ref: f32) -> f32 {
    let p0 = points[0];
    let t0 = t[0];
    let mut peak = 0.0f32;
    for (p, &ti) in points.iter().zip(t.iter()) {
        let dx = p.x - p0.x;
        let dz = p.z - p0.z + v_ref * (ti - t0);
        peak = peak.max((dx * dx + dz * dz).sqrt());
    }
    100.0 * peak
}

#[test]
fn real_assets_free_locomotion_calibration() {
    let Some(root) = root() else {
        eprintln!("skip: {DATA_INSTALL} not present");
        return;
    };
    let ogf_data = root
        .read("meshes/actors/stalker_hero/stalker_hero_1.ogf")
        .expect("hero ogf");
    let ogf = OgfFile::parse(&ogf_data).expect("parse hero ogf");
    let mut skel = Skeleton::from_ogf(&ogf).expect("hero skeleton");
    let omf_data = root
        .read("meshes/actors/stalker_animation.omf")
        .expect("stalker_animation.omf");
    let omf = OmfFile::parse(&omf_data).expect("parse omf");
    skel.apply_smparams(omf.smparams.as_ref().expect("omf smparams"));

    let (left, right) = collect_feet(&ogf, &skel);
    eprintln!("foot vertices: left {} right {}", left.len(), right.len());
    assert!(left.len() > 10 && right.len() > 10, "feet: {} / {}", left.len(), right.len());

    let motions = omf.motions.as_ref().expect("motions");
    let defs = &omf.smparams.as_ref().expect("smparams").motion_defs;
    let clip_for = |name: &str| -> (AnimationClip, &gwe_assets_xray::skeleton::MotionDef) {
        let idx = motions
            .motions
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name))
            .unwrap_or_else(|| panic!("motion {name}"))
            .index as usize;
        let motion = motions
            .motions
            .iter()
            .find(|m| m.index as usize == idx)
            .expect("motion by index");
        let def = &defs[idx];
        assert!(def.speed == 1.0, "{name}: MotionDef.speed = {}", def.speed);
        let clip = AnimationClip::from_motion_chunk_with_def(motion, Some(def), &skel)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        (clip, def)
    };

    let l_toe = skel.find_bone("bip01_l_toe0").expect("l toe");
    let r_toe = skel.find_bone("bip01_r_toe0").expect("r toe");

    let measure = |name: &str, speed: f32, v_ref: f32| -> (f32, f32, f32, f32) {
        let (clip, def) = clip_for(name);
        let tr = trial(&skel, &clip, &left, l_toe, def, "left foot");
        let tr_r = trial(&skel, &clip, &right, r_toe, def, "right foot");
        let ls = peak_cm(&tr.t, &tr.sole, v_ref);
        let lt = peak_cm(&tr.t, &tr.toe, v_ref);
        let rs = peak_cm(&tr_r.t, &tr_r.sole, v_ref);
        let rt = peak_cm(&tr_r.t, &tr_r.toe, v_ref);
        eprintln!(
            "{name} body={speed:.2} v_ref={v_ref:.2}: sole {ls:.2} / {rs:.2} cm, toe {lt:.2} / {rt:.2} cm"
        );
        (ls, lt, rs, rt)
    };

    let walk0 = measure("norm_walk_fwd_0", 1.1, 1.1);
    let run0 = measure("norm_run_fwd_0", 3.0, 3.0);
    let walk1_body = measure("norm_walk_fwd_1", 1.1, 1.1);
    let run1_body = measure("norm_run_fwd_1", 3.0, 3.0);

    // Scan the calibration speed for the `_1` variants: minimise the worst of
    // the two sole peaks (the metric of §10 with a candidate `v_ref`).
    let scan = |name: &str, lo: f32, hi: f32| -> (f32, f32, f32) {
        let (clip, def) = clip_for(name);
        let tl = trial(&skel, &clip, &left, l_toe, def, "left foot");
        let tr = trial(&skel, &clip, &right, r_toe, def, "right foot");
        let mut best = (f32::INFINITY, 0.0f32, 0.0f32);
        let steps = 4000;
        for i in 0..=steps {
            let v = lo + (hi - lo) * i as f32 / steps as f32;
            let ls = peak_cm(&tl.t, &tl.sole, v);
            let rs = peak_cm(&tr.t, &tr.sole, v);
            let worst = ls.max(rs);
            if worst < best.0 {
                best = (worst, v, ls.min(rs));
            }
        }
        eprintln!(
            "{name}: best v_ref ~ {:.3} m/s -> sole peak {:.2} cm (better leg {:.2} cm)",
            best.1, best.0, best.2
        );
        let (ls, _, rs, _) = measure(name, if name.contains("walk") { 1.1 } else { 3.0 }, best.1);
        (best.1, ls, rs)
    };
    let walk_best = scan("norm_walk_fwd_1", 0.5, 1.8);
    let run_best = scan("norm_run_fwd_1", 1.5, 4.5);

    // The trial profile constants should be the measured calibration speeds
    // (within a small tolerance); the `_1` peaks must clear the `_0` ones.
    assert!(
        (WALK_ALT_STRIDE_SPEED - walk_best.0).abs() < 0.1,
        "WALK_ALT_STRIDE_SPEED {WALK_ALT_STRIDE_SPEED} vs measured {:.3}",
        walk_best.0
    );
    assert!(
        (RUN_ALT_STRIDE_SPEED - run_best.0).abs() < 0.1,
        "RUN_ALT_STRIDE_SPEED {RUN_ALT_STRIDE_SPEED} vs measured {:.3}",
        run_best.0
    );
    let measured_walk1 = measure("norm_walk_fwd_1", 1.1, WALK_ALT_STRIDE_SPEED);
    let measured_run1 = measure("norm_run_fwd_1", 3.0, RUN_ALT_STRIDE_SPEED);
    let walk0_max = walk0.0.max(walk0.2);
    let run0_max = run0.0.max(run0.2);
    let walk1_max = measured_walk1.0.max(measured_walk1.2);
    let run1_max = measured_run1.0.max(measured_run1.2);
    eprintln!(
        "sole peak max over legs: walk _0 {walk0_max:.2} cm -> _1@v_ref {walk1_max:.2} cm (_1 at body speed {walk1_max:.2}, body-speed sample {:.2} cm)",
        walk1_body.0.max(walk1_body.2)
    );
    eprintln!(
        "sole peak max over legs: run _0 {run0_max:.2} cm -> _1@v_ref {run1_max:.2} cm (body-speed sample {:.2} cm)",
        run1_body.0.max(run1_body.2)
    );
    assert!(
        walk1_max < walk0_max,
        "walk _1 {walk1_max:.2} cm must beat _0 {walk0_max:.2} cm"
    );
    assert!(
        run1_max < run0_max,
        "run _1 {run1_max:.2} cm must beat _0 {run0_max:.2} cm"
    );
    assert!(walk1_max <= 5.0, "walk _1 peak {walk1_max:.2} cm");
    assert!(run1_max <= 5.0, "run _1 peak {run1_max:.2} cm");
}
