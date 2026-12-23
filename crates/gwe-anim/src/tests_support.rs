//! Helpers shared by the unit tests: build tiny OGF visuals with a skeleton
//! (`OGF_S_BONE_NAMES` + `OGF_S_IKDATA`) in memory.

use gwe_assets_xray::ogf::{chunk_id, mt_type, OgfFile, OGF_FORMAT_VERSION};

/// One chunk: `u32 id`, `u32 size`, payload.
fn chunk(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(8 + payload.len());
    v.extend_from_slice(&id.to_le_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.extend_from_slice(payload);
    v
}

/// Z-terminated name.
fn z(s: &str) -> Vec<u8> {
    let mut v = s.as_bytes().to_vec();
    v.push(0);
    v
}

/// Build an `MT_SKELETON_ANIM` OGF with the given bones: `(name, parent,
/// rest_rotate (radians), rest_translate)`.
pub(crate) fn ogf_with_bones(bones: &[(&str, &str, [f32; 3], [f32; 3])]) -> OgfFile {
    let mut header = Vec::new();
    header.push(OGF_FORMAT_VERSION);
    header.push(mt_type::MT_SKELETON_ANIM);
    header.extend_from_slice(&0u16.to_le_bytes()); // shader id
    for v in [0.0f32, 0.0, 0.0, 1.0, 1.0, 1.0] {
        header.extend_from_slice(&v.to_le_bytes()); // bbox
    }
    for v in [0.0f32, 0.0, 0.0, 1.0] {
        header.extend_from_slice(&v.to_le_bytes()); // bsphere
    }

    let mut names = Vec::new();
    names.extend_from_slice(&(bones.len() as u32).to_le_bytes());
    for (name, parent, _, _) in bones {
        names.extend_from_slice(&z(name));
        names.extend_from_slice(&z(parent));
        // Fobb: 15 floats (rotation identity, translate, halfsize).
        for (i, v) in [
            1.0f32, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.1, 0.1, 0.1,
        ]
        .iter()
        .enumerate()
        {
            let _ = i;
            names.extend_from_slice(&v.to_le_bytes());
        }
    }

    let mut ik = Vec::new();
    for (_, _, rot, tr) in bones {
        ik.extend_from_slice(&1u32.to_le_bytes()); // OGF_IKDATA_VERSION
        ik.extend_from_slice(&z("default_object")); // game material
        ik.extend_from_slice(&[0u8; 112]); // SBoneShape
        ik.extend_from_slice(&0u32.to_le_bytes()); // joint type: jtRigid
        ik.extend_from_slice(&[0u8; 48]); // 3 x SJointLimit
        ik.extend_from_slice(&[0u8; 20]); // spring, damping, flags, break force/torque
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

    let data = [
        chunk(chunk_id::OGF_HEADER, &header),
        chunk(chunk_id::OGF_S_BONE_NAMES, &names),
        chunk(chunk_id::OGF_S_IKDATA, &ik),
    ]
    .concat();
    OgfFile::parse(&data).expect("synthetic OGF")
}
