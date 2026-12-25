//! Animation pipeline tests: synthetic chunk streams (OGF skeleton + IK data,
//! OMF/embedded motions) and smoke checks on the real GlobalWar assets.

use std::path::PathBuf;

use glam::{Mat4, Quat, Vec3};
use gwe_anim::{
    blend, compute_global_matrices, compute_skin_matrices, sample_clip, sample_clip_with,
    sample_skinning_actor, sample_skinning_batch, sample_skinning_batch_seq, ActorAnim,
    AnimationClip, BindPoseSource, BoneTrack, PoseScratch, Skeleton, TimeWrap, SAMPLE_FPS,
};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::{chunk_id, mt_type, OgfFile, OGF_FORMAT_VERSION};
use gwe_assets_xray::omf::OmfFile;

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

type BoneDef<'a> = (&'a str, &'a str, [f32; 3], [f32; 3]);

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

fn bone_names_chunk(bones: &[BoneDef<'_>]) -> Vec<u8> {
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
    names
}

fn ikdata_chunk(bones: &[BoneDef<'_>]) -> Vec<u8> {
    let mut ik = Vec::new();
    for (_, _, rot, tr) in bones {
        ik.extend_from_slice(&1u32.to_le_bytes()); // OGF_IKDATA_VERSION
        ik.extend_from_slice(&z("default_object"));
        ik.extend_from_slice(&[0u8; 112]); // SBoneShape
        ik.extend_from_slice(&0u32.to_le_bytes()); // joint type
        ik.extend_from_slice(&[0u8; 48]); // 3 x SJointLimit
        ik.extend_from_slice(&[0u8; 20]); // spring/damping/flags/break forces
        ik.extend_from_slice(&0.0f32.to_le_bytes()); // friction (version 1)
        for v in rot {
            ik.extend_from_slice(&v.to_le_bytes());
        }
        for v in tr {
            ik.extend_from_slice(&v.to_le_bytes());
        }
        ik.extend_from_slice(&10.0f32.to_le_bytes()); // mass
        for _ in 0..3 {
            ik.extend_from_slice(&0.0f32.to_le_bytes()); // center of mass
        }
    }
    ik
}

/// `S_SMPARAMS` version 4 with one partition holding `bones` at their file
/// order slots and no motion definitions.
fn smparams_chunk(bones: &[(&str, u32)]) -> Vec<u8> {
    let mut p = Vec::new();
    p.extend_from_slice(&4u16.to_le_bytes()); // version
    p.extend_from_slice(&1u16.to_le_bytes()); // part count
    p.extend_from_slice(&z("default"));
    p.extend_from_slice(&(bones.len() as u16).to_le_bytes());
    for (name, slot) in bones {
        p.extend_from_slice(&z(name));
        p.extend_from_slice(&slot.to_le_bytes());
    }
    p.extend_from_slice(&0u16.to_le_bytes()); // motion def count
    p
}

/// Key frame for `CKeyQR`: `q = [x, y, z, w]` scaled by 32767.
fn qr_key(q: [f32; 4]) -> [u8; 8] {
    let mut b = [0u8; 8];
    for (i, v) in q.iter().enumerate() {
        let k = (v * 32767.0).round() as i16;
        b[i * 2..i * 2 + 2].copy_from_slice(&k.to_le_bytes());
    }
    b
}

// ---------------------------------------------------------------------------
// Skeleton from OGF
// ---------------------------------------------------------------------------

#[test]
fn skeleton_from_ogf_builds_hierarchy_and_bind_pose() {
    let bones: [BoneDef<'_>; 3] = [
        ("root", "", [0.0; 3], [0.0; 3]),
        ("mid", "root", [0.0; 3], [0.0, 1.0, 0.0]),
        ("tip", "mid", [0.0; 3], [0.0, 2.0, 0.0]),
    ];
    let data = [
        chunk(chunk_id::OGF_HEADER, &header_bytes()),
        chunk(chunk_id::OGF_S_BONE_NAMES, &bone_names_chunk(&bones)),
        chunk(chunk_id::OGF_S_IKDATA, &ikdata_chunk(&bones)),
    ]
    .concat();
    let ogf = OgfFile::parse(&data).unwrap();
    assert_eq!(ogf.ikdata.len(), 3);
    assert_eq!(ogf.ikdata[1].rest_translate, [0.0, 1.0, 0.0]);

    let skel = Skeleton::from_ogf(&ogf).unwrap();
    assert_eq!(skel.bone_count(), 3);
    assert_eq!(skel.bone_name(0), "root");
    assert_eq!(skel.bone_name(1), "mid");
    assert_eq!(skel.parent(0), None);
    assert_eq!(skel.parent(1), Some(0));
    assert_eq!(skel.parent(2), Some(1));
    assert_eq!(skel.root(), Some(0));
    assert_eq!(skel.bind_source(), BindPoseSource::IkData);
    assert!(skel.warnings().is_empty(), "{:?}", skel.warnings());
    assert_eq!(skel.topo_order(), &[0, 1, 2]);
    // Bind globals accumulate down the hierarchy.
    assert!((skel.bind_global(2).transform_point3(Vec3::ZERO) - Vec3::new(0.0, 3.0, 0.0)).length() < 1e-6);
    // Inverse bind inverts the global bind.
    let prod = skel.bind_global(2) * skel.inv_bind(2);
    let d = (prod - Mat4::IDENTITY).to_cols_array();
    assert!(d.iter().all(|v| v.abs() < 1e-5), "{prod:?}");
    // No S_SMPARAMS yet.
    assert!(skel.slot_to_bone().is_empty());
}

#[test]
fn skeleton_without_ikdata_falls_back_to_identity() {
    let bones: [BoneDef<'_>; 2] = [
        ("root", "", [0.0; 3], [0.0; 3]),
        ("child", "root", [0.0; 3], [0.0, 1.0, 0.0]),
    ];
    let data = [
        chunk(chunk_id::OGF_HEADER, &header_bytes()),
        chunk(chunk_id::OGF_S_BONE_NAMES, &bone_names_chunk(&bones)),
    ]
    .concat();
    let ogf = OgfFile::parse(&data).unwrap();
    let skel = Skeleton::from_ogf(&ogf).unwrap();
    assert_eq!(skel.bind_source(), BindPoseSource::Fallback);
    assert_eq!(skel.bind_local_translation(1), Vec3::ZERO);
    assert!(skel.warnings().is_empty(), "no IK data at all is not a warning");
}

#[test]
fn skeleton_rejects_visual_without_bones() {
    let data = chunk(chunk_id::OGF_HEADER, &header_bytes());
    let ogf = OgfFile::parse(&data).unwrap();
    assert!(matches!(Skeleton::from_ogf(&ogf), Err(gwe_anim::AnimError::NoBones)));
}

// ---------------------------------------------------------------------------
// Clips from motions
// ---------------------------------------------------------------------------

/// Build a one-motion `S_MOTIONS` chunk: `key_len` frames, the given
/// per-slot channel payloads.
fn motions_chunk(key_len: u32, name: &str, channels: &[Vec<u8>]) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(&z(name));
    m.extend_from_slice(&key_len.to_le_bytes());
    for c in channels {
        m.extend_from_slice(c);
    }
    let mut set = Vec::new();
    set.extend_from_slice(&chunk(0, &1u32.to_le_bytes()));
    set.extend_from_slice(&chunk(1, &m));
    set
}

/// Channel payload: rotation keys (crc + keys) or a single absent key, then
/// init_t (and optional translation keys).
fn channel_rot(keys: &[[f32; 4]], init_t: [f32; 3]) -> Vec<u8> {
    let mut c = Vec::new();
    if keys.len() == 1 {
        c.push(0x2); // flRKeyAbsent
        c.extend_from_slice(&qr_key(keys[0]));
    } else {
        c.push(0x0);
        c.extend_from_slice(&0u32.to_le_bytes()); // crc
        for k in keys {
            c.extend_from_slice(&qr_key(*k));
        }
    }
    for v in init_t {
        c.extend_from_slice(&v.to_le_bytes());
    }
    c
}

fn channel_rot_t16(rot: [f32; 4], keys: &[[i16; 3]], size_t: [f32; 3], init_t: [f32; 3]) -> Vec<u8> {
    let mut c = Vec::new();
    c.push(0x2 | 0x1 | 0x4); // flRKeyAbsent | flTKeyPresent | flTKey16IsBit
    c.extend_from_slice(&qr_key(rot));
    c.extend_from_slice(&0u32.to_le_bytes()); // crc
    for k in keys {
        for v in k {
            c.extend_from_slice(&v.to_le_bytes());
        }
    }
    for v in size_t {
        c.extend_from_slice(&v.to_le_bytes());
    }
    for v in init_t {
        c.extend_from_slice(&v.to_le_bytes());
    }
    c
}

fn three_bone_ogf() -> OgfFile {
    let bones: [BoneDef<'_>; 3] = [
        ("root", "", [0.0; 3], [0.0; 3]),
        ("mid", "root", [0.0; 3], [0.0, 1.0, 0.0]),
        ("tip", "mid", [0.0; 3], [0.0, 1.0, 0.0]),
    ];
    let data = [
        chunk(chunk_id::OGF_HEADER, &header_bytes()),
        chunk(chunk_id::OGF_S_BONE_NAMES, &bone_names_chunk(&bones)),
        chunk(chunk_id::OGF_S_IKDATA, &ikdata_chunk(&bones)),
    ]
    .concat();
    OgfFile::parse(&data).unwrap()
}

/// OMF with 3 slots (slot 1 = `mid`, slot 2 = `tip`, slot 0 = `root`) and one
/// `walk` motion of 2 frames:
/// * root: constant rotation, no translation keys (init_t = 0);
/// * mid: 2 rotation keys (identity -> +90 deg about Z in X-Ray), no keys;
/// * tip: constant rotation, 2 x CKeyQT16 translation keys.
fn three_bone_omf() -> Vec<u8> {
    let sp = smparams_chunk(&[("mid", 1), ("tip", 2), ("root", 0)]);
    let ident = [0.0, 0.0, 0.0, 1.0];
    let rot_z90 = [0.0, 0.0, 0.707_106_77, 0.707_106_77];
    let ch_root = channel_rot(&[ident], [0.0, 0.0, 0.0]);
    let ch_mid = {
        let mut c = Vec::new();
        c.push(0x0);
        c.extend_from_slice(&0u32.to_le_bytes());
        c.extend_from_slice(&qr_key(ident));
        c.extend_from_slice(&qr_key(rot_z90));
        for v in [0.0f32, 1.0, 0.0] {
            c.extend_from_slice(&v.to_le_bytes());
        }
        c
    };
    // tip: keys (0, 0, 0) and (0, 8192, 0) with size_t (0, 1/8192, 0), init_t 0.
    let ch_tip = channel_rot_t16(
        ident,
        &[[0, 0, 0], [0, 8192, 0]],
        [0.0, 1.0 / 8192.0, 0.0],
        [0.0, 1.0, 0.0],
    );
    let ms = motions_chunk(2, "walk", &[ch_root, ch_mid, ch_tip]);
    [
        chunk(chunk_id::OGF_S_SMPARAMS, &sp),
        chunk(chunk_id::OGF_S_MOTIONS, &ms),
    ]
    .concat()
}

#[test]
fn clip_decodes_motion_keys_and_slot_map() {
    let omf = OmfFile::parse(&three_bone_omf()).unwrap();
    let sp = omf.smparams.as_ref().unwrap();
    assert_eq!(sp.slot_count, 3);
    assert_eq!(omf.motions.as_ref().unwrap().motions.len(), 1);

    let mut skel = Skeleton::from_ogf(&three_bone_ogf()).unwrap();
    let mapped = skel.apply_smparams(sp);
    assert_eq!(mapped, 3);
    // Slot order is the S_SMPARAMS order: slot 1 -> mid (bone 1), etc.
    assert_eq!(skel.bone_for_slot(1), Some(1));
    assert_eq!(skel.bone_for_slot(2), Some(2));
    assert_eq!(skel.bone_for_slot(0), Some(0));

    let clips = AnimationClip::from_omf(&omf, &skel).unwrap();
    assert_eq!(clips.len(), 1);
    let clip = &clips[0];
    assert_eq!(clip.name, "walk");
    assert_eq!(clip.key_len, 2);
    assert!((clip.duration - 2.0 / SAMPLE_FPS).abs() < 1e-6);
    assert!(!clip.is_fx);
    assert_eq!(clip.wrap(), TimeWrap::Loop);
    assert_eq!(clip.track_count(), 3);
    assert_eq!(clip.animated_translation_tracks(), 1);

    // mid: identity key then a +90 deg key about Z in X-Ray space, which is
    // -90 deg about Z in glam (the key is conjugated).
    let mid = clip.track(1).unwrap();
    assert_eq!(mid.rotations.len(), 2);
    assert!(mid.rotations[0].abs_diff_eq(Quat::IDENTITY, 1e-4), "{:?}", mid.rotations[0]);
    let z_neg90 = Quat::from_rotation_z(-std::f32::consts::FRAC_PI_2);
    assert!(
        mid.rotations[1].abs_diff_eq(z_neg90, 1e-3),
        "mid key = {:?}",
        mid.rotations[1]
    );
    // mid has no translation keys -> constant init_t (0, 1, 0).
    assert!(!mid.translation_animated);
    assert_eq!(mid.translations, vec![Vec3::new(0.0, 1.0, 0.0)]);

    // tip: CKeyQT16 keys decoded as key * size_t + init_t.
    let tip = clip.track(2).unwrap();
    assert!(tip.translation_animated);
    assert_eq!(tip.translations.len(), 2);
    assert!((tip.translations[0] - Vec3::new(0.0, 1.0, 0.0)).length() < 1e-5);
    assert!((tip.translations[1] - Vec3::new(0.0, 2.0, 0.0)).length() < 1e-5);
    assert_eq!(tip.rotations.len(), 1, "flRKeyAbsent stores one key");

    // Sampling half way between frame 0 and 1.
    let pose = sample_clip(&skel, clip, 0.5 / SAMPLE_FPS);
    let mid_pose = pose.bone(1).unwrap();
    let expected = Quat::from_rotation_z(-std::f32::consts::FRAC_PI_4);
    assert!(mid_pose.rotation.abs_diff_eq(expected, 1e-3), "{:?}", mid_pose.rotation);
    assert!((pose.bone(2).unwrap().translation - Vec3::new(0.0, 1.5, 0.0)).length() < 1e-4);
    // root: constant identity, and the bind translation (0,0,0) is replaced by
    // the motion's constant init_t (also 0 here).
    assert_eq!(pose.bone(0).unwrap().translation, Vec3::ZERO);
}

#[test]
fn embedded_ogf_motions_build_clips_with_internal_slot_map() {
    // Same skeleton + S_SMPARAMS + S_MOTIONS, but inside one OGF stream.
    let bones: [BoneDef<'_>; 3] = [
        ("root", "", [0.0; 3], [0.0; 3]),
        ("mid", "root", [0.0; 3], [0.0, 1.0, 0.0]),
        ("tip", "mid", [0.0; 3], [0.0, 1.0, 0.0]),
    ];
    let sp = smparams_chunk(&[("mid", 1), ("tip", 2), ("root", 0)]);
    let ident = [0.0, 0.0, 0.0, 1.0];
    let ms = motions_chunk(
        2,
        "idle",
        &[
            channel_rot(&[ident], [0.0, 0.0, 0.0]),
            channel_rot(&[ident, ident], [0.0, 1.0, 0.0]),
            channel_rot(&[ident], [0.0, 1.0, 0.0]),
        ],
    );
    let data = [
        chunk(chunk_id::OGF_HEADER, &header_bytes()),
        chunk(chunk_id::OGF_S_BONE_NAMES, &bone_names_chunk(&bones)),
        chunk(chunk_id::OGF_S_SMPARAMS, &sp),
        chunk(chunk_id::OGF_S_MOTIONS, &ms),
        chunk(chunk_id::OGF_S_IKDATA, &ikdata_chunk(&bones)),
    ]
    .concat();
    let ogf = OgfFile::parse(&data).unwrap();
    assert!(ogf.motions.is_some());
    let skel = Skeleton::from_ogf(&ogf).unwrap();
    assert_eq!(skel.slot_to_bone().len(), 3);
    assert_eq!(skel.bone_for_slot(0), Some(0));
    assert_eq!(skel.bone_for_slot(1), Some(1));
    let clips = AnimationClip::from_ogf_motions(&ogf, &skel).unwrap();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].name, "idle");
    assert_eq!(clips[0].track_count(), 3);
    assert_eq!(clips[0].key_len, 2);
}

// ---------------------------------------------------------------------------
// Batch
// ---------------------------------------------------------------------------

fn batch_inputs() -> (Skeleton, AnimationClip, AnimationClip) {
    let omf = OmfFile::parse(&three_bone_omf()).unwrap();
    let mut skel = Skeleton::from_ogf(&three_bone_ogf()).unwrap();
    skel.apply_smparams(omf.smparams.as_ref().unwrap());
    let clips = AnimationClip::from_omf(&omf, &skel).unwrap();
    // A second, different clip: the mid bone turns the other way and the tip
    // translation goes down.
    let omf2 = {
        let ident = [0.0, 0.0, 0.0, 1.0];
        let rot_neg = [0.0, 0.0, -0.707_106_77, 0.707_106_77];
        let ch_root = channel_rot(&[ident], [0.0, 0.0, 0.0]);
        let ch_mid = {
            let mut c = Vec::new();
            c.push(0x0);
            c.extend_from_slice(&0u32.to_le_bytes());
            c.extend_from_slice(&qr_key(ident));
            c.extend_from_slice(&qr_key(rot_neg));
            for v in [0.0f32, 1.0, 0.0] {
                c.extend_from_slice(&v.to_le_bytes());
            }
            c
        };
        let ch_tip = channel_rot(&[ident], [0.0, 1.0, 0.0]);
        let ms = motions_chunk(2, "walk_b", &[ch_root, ch_mid, ch_tip]);
        [
            chunk(chunk_id::OGF_S_SMPARAMS, &smparams_chunk(&[("mid", 1), ("tip", 2), ("root", 0)])),
            chunk(chunk_id::OGF_S_MOTIONS, &ms),
        ]
        .concat()
    };
    let omf2 = OmfFile::parse(&omf2).unwrap();
    let clip_b = AnimationClip::from_omf(&omf2, &skel).unwrap().remove(0);
    (skel, clips.into_iter().next().unwrap(), clip_b)
}

#[test]
fn batch_matches_single_actor_and_is_thread_count_independent() {
    let (skel, clip_a, clip_b) = batch_inputs();
    let bodies = 37usize;
    let actors_data: Vec<(f32, f32, f32)> = (0..bodies)
        .map(|i| {
            let f = i as f32;
            (f * 0.031, f * 0.017, (f * 0.29).sin() * 0.5 + 0.5)
        })
        .collect();
    let build = |data: &[(f32, f32, f32)]| -> Vec<ActorAnim<'_>> {
        data.iter()
            .map(|&(t, ft, w)| ActorAnim {
                skeleton: &skel,
                clip: &clip_a,
                time: t,
                fade_clip: Some(&clip_b),
                fade_time: ft,
                fade: w,
            })
            .collect()
    };

    let actors = build(&actors_data);
    // Reference: one actor at a time with a reused scratch.
    let mut scratch = PoseScratch::new();
    let mut reference: Vec<Vec<Mat4>> = Vec::new();
    for actor in &actors {
        let mut out = Vec::new();
        sample_skinning_actor(actor, &mut scratch, &mut out);
        reference.push(out);
    }

    // Sequential batch.
    let mut seq: Vec<Vec<Mat4>> = vec![Vec::new(); bodies];
    sample_skinning_batch_seq(&actors, &mut seq);
    assert_eq!(seq.len(), reference.len());
    for (i, (a, b)) in seq.iter().zip(reference.iter()).enumerate() {
        assert_eq!(a, b, "seq mismatch at actor {i}");
        assert_eq!(a.len(), skel.bone_count());
    }

    // Parallel batch on pools of different sizes: bit-identical results.
    for threads in [1usize, 2, 4, 8] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        let mut par: Vec<Vec<Mat4>> = vec![Vec::new(); bodies];
        pool.install(|| sample_skinning_batch(&actors, &mut par));
        assert_eq!(par, reference, "parallel mismatch with {threads} threads");
    }

    // No fade and weight 0 are the same as the primary clip alone.
    let mut solo: Vec<Vec<Mat4>> = vec![Vec::new(); bodies];
    let mut zero_weight: Vec<Vec<Mat4>> = vec![Vec::new(); bodies];
    let solo_actors: Vec<ActorAnim<'_>> = actors
        .iter()
        .map(|a| ActorAnim {
            fade_clip: None,
            ..*a
        })
        .collect();
    let zero_actors: Vec<ActorAnim<'_>> = actors
        .iter()
        .map(|a| ActorAnim { fade: 0.0, ..*a })
        .collect();
    sample_skinning_batch_seq(&solo_actors, &mut solo);
    sample_skinning_batch_seq(&zero_actors, &mut zero_weight);
    assert_eq!(solo, zero_weight);
}

#[test]
fn skin_matrices_are_finite_and_move_vertices_for_animated_pose() {
    let (skel, clip_a, _) = batch_inputs();
    let mut actor_scratch = PoseScratch::new();
    let actor = ActorAnim {
        skeleton: &skel,
        clip: &clip_a,
        time: 0.5 / SAMPLE_FPS,
        fade_clip: None,
        fade_time: 0.0,
        fade: 0.0,
    };
    let mut out = Vec::new();
    sample_skinning_actor(&actor, &mut actor_scratch, &mut out);
    assert_eq!(out.len(), 3);
    for (i, m) in out.iter().enumerate() {
        assert!(m.to_cols_array().iter().all(|v| v.is_finite()), "bone {i}: {m:?}");
    }
    // The mid bone rotates by -45 deg (glam) about Z, so a bind-space vertex
    // (0, 2, 0) attached to mid lands at (0,1,0) + R_z(-45) * (0,1,0).
    let bind_vertex = Vec3::new(0.0, 2.0, 0.0);
    let got = out[1].transform_point3(bind_vertex);
    let expected = Vec3::new(0.0, 1.0, 0.0) + Quat::from_rotation_z(-std::f32::consts::FRAC_PI_4) * Vec3::new(0.0, 1.0, 0.0);
    assert!((got - expected).length() < 1e-4, "got {got:?}, expected {expected:?}");

    // Blend 0/0.5/1 through the public API.
    let a = sample_clip(&skel, &clip_a, 0.0);
    let b = sample_clip_with(&skel, &clip_a, 1.0 / SAMPLE_FPS, TimeWrap::Clamp);
    let mut p = a.clone();
    blend(&mut p, &b, 0.0);
    assert_eq!(p, a);
    let mut p = a.clone();
    blend(&mut p, &b, 1.0);
    assert_eq!(p, b);
    let mut p = a.clone();
    blend(&mut p, &b, 0.5);
    let q = p.bone(1).unwrap().rotation;
    let expect_mid = Quat::from_rotation_z(-std::f32::consts::FRAC_PI_4);
    assert!(q.abs_diff_eq(expect_mid, 1e-3), "{q:?}");
}

// ---------------------------------------------------------------------------
// Real assets (smoke)
// ---------------------------------------------------------------------------

#[test]
fn real_stalker_hero_with_omf_motions() {
    let Some(root) = root() else {
        eprintln!("skip: {DATA_INSTALL} not present");
        return;
    };
    let ogf_data = root.read("meshes/actors/stalker_hero/stalker_hero_1.ogf").unwrap();
    let ogf = OgfFile::parse(&ogf_data).unwrap();
    let mut skel = Skeleton::from_ogf(&ogf).unwrap();
    assert_eq!(skel.bone_count(), 47);
    assert_eq!(skel.bone_name(0), "root_stalker");
    assert_eq!(skel.parent(1), Some(0));
    let pelvis = skel.find_bone("bip01_pelvis").expect("pelvis bone");
    let toe = skel.find_bone("bip01_l_toe0").expect("toe bone");
    assert_eq!(skel.bind_source(), BindPoseSource::IkData);
    assert!(skel.warnings().is_empty(), "{:?}", skel.warnings());
    assert!(skel.slot_to_bone().is_empty(), "OGF has no S_SMPARAMS");
    // The rest pose has the pelvis at hip height and the root turned by 180
    // degrees (`rest_rotate = (0, -pi, 0)`).
    let pelvis_bind = skel.bind_global(pelvis).transform_point3(Vec3::ZERO);
    assert!((pelvis_bind.y - 0.984).abs() < 0.01, "pelvis bind = {pelvis_bind:?}");

    let omf_data = root.read("meshes/actors/stalker_animation.omf").unwrap();
    let omf = OmfFile::parse(&omf_data).unwrap();
    let sp = omf.smparams.as_ref().expect("S_SMPARAMS of the OMF");
    assert_eq!(sp.slot_count, 47);
    assert_eq!(sp.motion_defs.len(), omf.motions.as_ref().unwrap().motions.len());
    assert!(sp.motion_defs.iter().any(|d| !d.marks.is_empty()), "motion marks are parsed");
    assert_eq!(skel.apply_smparams(sp), 47);
    assert_eq!(skel.slot_to_bone().iter().filter(|s| s.is_some()).count(), 47);

    let clips = AnimationClip::from_omf(&omf, &skel).unwrap();
    assert!(clips.len() > 500, "clips: {}", clips.len());
    let walk = clips
        .iter()
        .find(|c| c.name == "norm_walk_rs_0")
        .expect("norm_walk_rs_0 clip");
    assert_eq!(walk.key_len, 27);
    assert!((walk.duration - 0.9).abs() < 1e-5);
    assert_eq!(walk.track_count(), 47);
    assert!(!walk.is_fx);

    // `$editor` holds the editor pose, which matches the bind rotation of the
    // toe bone: a real-data check of the key decoding (conjugation).
    let editor = clips.iter().find(|c| c.name == "$editor").expect("$editor clip");
    let toe_track = editor.track(toe).expect("toe track in $editor");
    let bind_q = skel.bind_local_rotation(toe);
    let key_q = toe_track.rotation_at(0);
    assert!(
        (bind_q * key_q.conjugate()).xyz().length() < 1e-2,
        "toe bind {bind_q:?} vs $editor key {key_q:?}"
    );

    // Sampling the walk: finite matrices, pelvis near hip height, feet moving.
    let mut globals = vec![Mat4::IDENTITY; skel.bone_count()];
    let mut pelvis_ys = Vec::new();
    for frame in 0..walk.key_len {
        let t = frame as f32 / SAMPLE_FPS;
        let pose = sample_clip(&skel, walk, t);
        compute_global_matrices(&skel, &pose, &mut globals);
        assert!(globals.iter().all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
        let p = globals[pelvis].transform_point3(Vec3::ZERO);
        assert!(p.y > 0.6 && p.y < 1.2, "pelvis at frame {frame}: {p:?}");
        pelvis_ys.push(p.y);
    }
    // The walk bobs: the pelvis height changes over the cycle.
    let min = pelvis_ys.iter().cloned().fold(f32::INFINITY, f32::min);
    let max = pelvis_ys.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    assert!(max - min > 0.005, "pelvis height range {min}..{max}");

    let mut skin = vec![Mat4::IDENTITY; skel.bone_count()];
    let pose = sample_clip(&skel, walk, 0.3);
    compute_skin_matrices(&skel, &pose, &mut skin);
    assert!(skin.iter().all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
    // The bind pose of the same skeleton gives identity skin matrices.
    let bind_pose = gwe_anim::LocalPose::bind(&skel);
    compute_skin_matrices(&skel, &bind_pose, &mut skin);
    for m in &skin {
        let d = (*m - Mat4::IDENTITY).to_cols_array();
        assert!(d.iter().all(|v| v.abs() < 1e-4), "{m:?}");
    }
}

#[test]
fn real_disel_generator_embedded_motions() {
    let Some(root) = root() else {
        eprintln!("skip: {DATA_INSTALL} not present");
        return;
    };
    let data = root.read("meshes/physics/decor/disel_generator.ogf").unwrap();
    let ogf = OgfFile::parse(&data).unwrap();
    let skel = Skeleton::from_ogf(&ogf).unwrap();
    assert_eq!(skel.bone_count(), 7);
    assert_eq!(skel.bone_name(0), "link");
    assert_eq!(skel.find_bone("l_rotor"), Some(3));
    assert_eq!(skel.slot_to_bone().len(), 7);
    assert_eq!(skel.slot_to_bone().iter().filter(|s| s.is_some()).count(), 7);
    // Slot order is not the bone order: slot 2 drives `but_belt`.
    assert_eq!(skel.bone_for_slot(2), skel.find_bone("but_belt"));
    let clips = AnimationClip::from_ogf_motions(&ogf, &skel).unwrap();
    let names: Vec<&str> = clips.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["idle", "work", "work_0.5", "work_2x"]);
    let work = clips.iter().find(|c| c.name == "work").unwrap();
    assert_eq!(work.key_len, 100);
    assert!((work.duration - 100.0 / SAMPLE_FPS).abs() < 1e-5);
    assert_eq!(work.track_count(), 7);
    assert!(work.animated_translation_tracks() > 0);
    // Sampling the rotor: skin matrices stay finite over the cycle.
    let mut skin = vec![Mat4::IDENTITY; skel.bone_count()];
    for frame in [0u32, 10, 50, 99] {
        let pose = sample_clip(&skel, work, frame as f32 / SAMPLE_FPS);
        compute_skin_matrices(&skel, &pose, &mut skin);
        assert!(skin.iter().all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
    }
    // The bind pose gives identity skin matrices.
    let bind_pose = gwe_anim::LocalPose::bind(&skel);
    compute_skin_matrices(&skel, &bind_pose, &mut skin);
    for m in &skin {
        let d = (*m - Mat4::IDENTITY).to_cols_array();
        assert!(d.iter().all(|v| v.abs() < 1e-4), "{m:?}");
    }
}

#[test]
fn clip_from_tracks_is_lower_case_named() {
    let clip = AnimationClip::from_tracks(
        "MyClip",
        30,
        vec![Some(BoneTrack::constant(Quat::IDENTITY, Vec3::ZERO))],
    );
    assert_eq!(clip.name, "myclip");
    assert_eq!(clip.key_len, 30);
    assert!((clip.duration - 1.0).abs() < 1e-6);
    assert_eq!(clip.track_count(), 1);
}

// ---------------------------------------------------------------------------
// Sequential threshold (rayon wake-up overhead at small NPC counts)
// ---------------------------------------------------------------------------

#[test]
fn batch_threshold_picks_seq_for_small_counts_and_par_above() {
    use gwe_anim::{uses_parallel_path, PARALLEL_THRESHOLD};
    // Default threshold: the decorative ring / `--sim-render 64` stay seq.
    assert_eq!(PARALLEL_THRESHOLD, 128);
    assert!(!uses_parallel_path(0, PARALLEL_THRESHOLD));
    assert!(!uses_parallel_path(1, PARALLEL_THRESHOLD));
    assert!(!uses_parallel_path(50, PARALLEL_THRESHOLD));
    assert!(!uses_parallel_path(64, PARALLEL_THRESHOLD));
    assert!(!uses_parallel_path(128, PARALLEL_THRESHOLD));
    assert!(uses_parallel_path(129, PARALLEL_THRESHOLD));
    assert!(uses_parallel_path(1000, PARALLEL_THRESHOLD));
    // Configurable threshold.
    assert!(uses_parallel_path(5, 4));
    assert!(!uses_parallel_path(5, 5));
    assert!(!uses_parallel_path(5, usize::MAX));
    assert!(uses_parallel_path(5, 0));
}

#[test]
fn batch_default_matches_seq_on_both_sides_of_the_threshold() {
    let (skel, clip_a, clip_b) = batch_inputs();
    let corpus: Vec<(f32, f32, f32)> = (0..135)
        .map(|i| {
            let f = i as f32;
            (f * 0.031, f * 0.017, (f * 0.29).sin() * 0.5 + 0.5)
        })
        .collect();
    for count in [1usize, 50, 128, 129, 135] {
        let actors: Vec<ActorAnim<'_>> = corpus[..count]
            .iter()
            .map(|&(t, ft, w)| ActorAnim {
                skeleton: &skel,
                clip: &clip_a,
                time: t,
                fade_clip: Some(&clip_b),
                fade_time: ft,
                fade: w,
            })
            .collect();
        let mut seq: Vec<Vec<Mat4>> = vec![Vec::new(); count];
        sample_skinning_batch_seq(&actors, &mut seq);
        // Default entry point: seq at <= 128, rayon above; same matrices.
        let mut default: Vec<Vec<Mat4>> = vec![Vec::new(); count];
        sample_skinning_batch(&actors, &mut default);
        assert_eq!(default, seq, "default batch mismatch at {count} actors");
        // Explicit parallel (threshold 0) and explicit sequential (usize::MAX).
        let mut par: Vec<Vec<Mat4>> = vec![Vec::new(); count];
        gwe_anim::sample_skinning_batch_with_threshold(&actors, &mut par, 0);
        assert_eq!(par, seq, "forced parallel mismatch at {count} actors");
        let mut forced_seq: Vec<Vec<Mat4>> = vec![Vec::new(); count];
        gwe_anim::sample_skinning_batch_with_threshold(&actors, &mut forced_seq, usize::MAX);
        assert_eq!(forced_seq, seq, "forced seq mismatch at {count} actors");
        for out in &seq {
            assert_eq!(out.len(), skel.bone_count());
        }
    }
}
