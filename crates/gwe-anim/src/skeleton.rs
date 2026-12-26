//! Skeleton built from an OGF visual (`OGF_S_BONE_NAMES` + `OGF_S_IKDATA`)
//! and the motion slot map of `S_SMPARAMS`.
//!
//! Mirrors `CKinematics::Load` / `CKinematics::LL_GetBindTransform`
//! (`xrRender/SkeletonCustom.cpp`): the bone hierarchy comes from the parent
//! *names* of `OGF_S_BONE_NAMES`, the local bind transform of each bone comes
//! from its `OGF_S_IKDATA` record (`CBoneData::bind_transform`), the global
//! bind pose is the product down the hierarchy and the inverse bind matrix
//! (`CBoneData::m2b_transform`, `CBoneData::CalculateM2B`) is its inverse.

use std::collections::HashMap;

use glam::{Mat4, Quat, Vec3};
use gwe_assets_xray::ogf::{OgfBoneIk, OgfFile};
use gwe_assets_xray::skeleton::{SmParams, MAX_MOTION_SLOTS};

use crate::error::AnimError;
use crate::pose::Transform;

/// Where the local bind transforms of a [`Skeleton`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindPoseSource {
    /// `OGF_S_IKDATA` records (the normal case for MT skeletons).
    IkData,
    /// No usable `OGF_S_IKDATA`: identity rotations and zero offsets.
    Fallback,
}

/// One bone of a [`Skeleton`].
#[derive(Debug, Clone)]
pub struct SkeletonBone {
    /// Bone name (lower case, as the engine stores it).
    pub name: String,
    /// Parent bone index (`None` for the root bone).
    pub parent: Option<usize>,
    /// Local bind transform (bone space → parent space), column-vector `Mat4`.
    pub bind_local: Mat4,
    /// Rotation part of [`Self::bind_local`] (unit quaternion).
    pub bind_rotation: Quat,
    /// Translation part of [`Self::bind_local`].
    pub bind_translation: Vec3,
}

/// Skeleton of an animated visual: hierarchy, bind pose and motion slots.
#[derive(Debug, Clone)]
pub struct Skeleton {
    bones: Vec<SkeletonBone>,
    bind_global: Vec<Mat4>,
    inv_bind: Vec<Mat4>,
    /// Bone indices ordered parents-first (hierarchy traversal order).
    topo_order: Vec<usize>,
    /// Motion slot → bone index (`S_SMPARAMS`, `rm_bones` in the engine).
    slot_to_bone: Vec<Option<usize>>,
    bind_source: BindPoseSource,
    repaired: bool,
    warnings: Vec<String>,
    /// Stable hash of the bone count and bone names: identifies the skeleton
    /// for the shared animation-mask cache (plan 63/W8). Computed once here.
    fingerprint: u64,
}

/// Convert an `OGF_S_IKDATA` record into the bone's local bind transform.
///
/// `CKinematics::Load` does `bind_transform.setXYZi(rest_rotate);
/// bind_transform.translate_over(rest_translate);`. `Fmatrix::setXYZi(x, y, z)`
/// is `setHPB(-y, -x, -z)` (angles in radians, see `_matrix.h`) and stores the
/// basis vectors in the rows `i, j, k`, while X-Ray transforms vectors as
/// `v * M` (`[x'y'z'1] = [xyz1][M]`). The column-vector `Mat4` equivalent is
/// therefore the transpose: `i, j, k` become the columns and the translation
/// stays the origin.
///
/// Returns `(matrix, rotation, translation)`.
pub fn bind_local_from_ik(ik: &OgfBoneIk) -> (Mat4, Quat, Vec3) {
    let [x, y, z] = ik.rest_rotate;
    // `setXYZi(x, y, z) == setHPB(-y, -x, -z)` (`xrCore/_matrix.h`).
    let (h, p, b) = (-y, -x, -z);
    let (sh, ch) = h.sin_cos();
    let (sp, cp) = p.sin_cos();
    let (sb, cb) = b.sin_cos();
    let cc = ch * cb;
    let cs = ch * sb;
    let sc = sh * cb;
    let ss = sh * sb;
    // `Fmatrix::setHPB` (`utils/xrMiscMath/matrix.cpp`).
    let i = Vec3::new(cc - sp * ss, -cp * sb, sp * cs + sc);
    let j = Vec3::new(sp * sc + cs, cp * cb, ss - sp * cc);
    let k = Vec3::new(-cp * sh, sp, cp * ch);
    let t = Vec3::from_array(ik.rest_translate);
    let m = Mat4::from_cols(i.extend(0.0), j.extend(0.0), k.extend(0.0), t.extend(1.0));
    let (_, rot, trans) = m.to_scale_rotation_translation();
    (m, rot.normalize(), trans)
}

/// Finds the first parent cycle deterministically.
///
/// Walks the parent chain of every bone in file order; returns
/// `Some((closing, repeated))` where `closing`'s parent is `repeated` and
/// `repeated` is already on the same chain (so `repeated` is an ancestor of
/// `closing`). `None` when the parent links form a forest.
fn find_parent_cycle(parents: &[Option<usize>]) -> Option<(usize, usize)> {
    // 0 = unvisited, 1 = on the current chain, 2 = finished (acyclic).
    let mut state = vec![0u8; parents.len()];
    for start in 0..parents.len() {
        if state[start] != 0 {
            continue;
        }
        let mut chain = Vec::new();
        let mut cur = Some(start);
        while let Some(i) = cur {
            match state[i] {
                0 => {
                    state[i] = 1;
                    chain.push(i);
                    cur = parents[i];
                }
                1 => {
                    let closing = *chain.last().expect("chain holds at least i");
                    return Some((closing, i));
                }
                _ => break,
            }
        }
        for i in chain {
            state[i] = 2;
        }
    }
    None
}

/// FNV-1a hash of the bone count and the lower-case bone names in file order
/// (skeleton identity for the shared mask cache, plan 63/W8).
fn skeleton_fingerprint(bones: &[SkeletonBone]) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(FNV_PRIME);
        }
    };
    mix(&(bones.len() as u64).to_le_bytes());
    for b in bones {
        mix(b.name.as_bytes());
        mix(&[0]);
    }
    h
}

impl Skeleton {
    /// Build a skeleton from a parsed OGF visual.
    ///
    /// The bones are `OgfFile::bones` (`OGF_S_BONE_NAMES`); the bind pose is
    /// taken from `OgfFile::ikdata` (`OGF_S_IKDATA`) when it has one record per
    /// bone, otherwise the bind pose falls back to identity transforms and a
    /// warning is recorded. When the OGF carries `S_SMPARAMS` (embedded
    /// motions) its motion slots are mapped right away.
    ///
    /// A parent cycle is rejected with [`AnimError::BoneCycle`]: a cyclic
    /// hierarchy cannot be evaluated without depending on stale matrices (use
    /// [`Self::from_ogf_repaired`] in inspection tools that must show the
    /// model anyway). A duplicate bone name and an unknown parent name are
    /// non-fatal warnings (the first bone of that name wins and an unknown
    /// parent becomes a root); independent roots are valid.
    pub fn from_ogf(ogf: &OgfFile) -> Result<Self, AnimError> {
        Self::build(ogf, false)
    }

    /// [`Self::from_ogf`] for resource inspection tools: a parent cycle is
    /// broken deterministically instead of rejected.
    ///
    /// Every cycle is cut at its lowest-index bone (that bone becomes a root),
    /// a warning records the cut and [`Self::is_repaired`] is `true`. Gameplay
    /// models must keep using the strict [`Self::from_ogf`].
    pub fn from_ogf_repaired(ogf: &OgfFile) -> Result<Self, AnimError> {
        Self::build(ogf, true)
    }

    fn build(ogf: &OgfFile, repair_cycles: bool) -> Result<Self, AnimError> {
        if ogf.bones.is_empty() {
            return Err(AnimError::NoBones);
        }
        let count = ogf.bones.len();
        let mut warnings = Vec::new();

        // Bone name -> index (first occurrence wins, names are unique).
        let mut by_name: HashMap<String, usize> = HashMap::with_capacity(count);
        for (i, b) in ogf.bones.iter().enumerate() {
            let name = b.name.to_ascii_lowercase();
            match by_name.get(&name) {
                Some(&first) => warnings.push(format!(
                    "bone '{}' (#{i}) repeats the name of bone #{first} (parent lookups use #{first})",
                    b.name
                )),
                None => {
                    by_name.insert(name, i);
                }
            }
        }

        // Parents come from the parent names of `OGF_S_BONE_NAMES`.
        let mut parents: Vec<Option<usize>> = Vec::with_capacity(count);
        for b in ogf.bones.iter() {
            let parent_name = b.parent.trim().to_ascii_lowercase();
            let parent = if parent_name.is_empty() {
                None
            } else {
                match by_name.get(&parent_name).copied() {
                    Some(p) => Some(p),
                    None => {
                        warnings.push(format!(
                            "bone '{}' names unknown parent '{}' (treated as a root)",
                            b.name, b.parent
                        ));
                        None
                    }
                }
            };
            parents.push(parent);
        }

        // Cycles are rejected for gameplay models; tools may break them
        // deterministically (the lowest-index bone of the cycle becomes a root).
        let mut repaired = false;
        while let Some((closing, repeated)) = find_parent_cycle(&parents) {
            if !repair_cycles {
                return Err(AnimError::BoneCycle {
                    bone: ogf.bones[closing].name.to_ascii_lowercase(),
                    parent: ogf.bones[repeated].name.to_ascii_lowercase(),
                });
            }
            // Walk the chain from `repeated` to collect the cycle and cut its
            // lowest-index bone deterministically.
            let mut cycle = vec![repeated];
            let mut cur = parents[repeated];
            while let Some(i) = cur {
                if cycle.contains(&i) {
                    break;
                }
                cycle.push(i);
                cur = parents[i];
            }
            // The link `closing -> repeated` is the edge that entered the
            // cycle; cutting the lowest-index bone of the cycle always breaks it.
            let entry = cycle.iter().copied().min().unwrap_or(repeated);
            let parent = parents[entry].unwrap_or(entry);
            warnings.push(format!(
                "bone hierarchy has a cycle; parent link '{}' -> '{}' removed (bone '{}' becomes a root)",
                ogf.bones[entry].name, ogf.bones[parent].name, ogf.bones[entry].name
            ));
            parents[entry] = None;
            repaired = true;
        }

        // Local bind transforms from the IK data, identity when it is missing.
        let (bind_source, locals) = if ogf.ikdata.len() == count {
            let locals: Vec<Transform> = ogf
                .ikdata
                .iter()
                .map(|ik| {
                    let (m, rot, trans) = bind_local_from_ik(ik);
                    let _ = m;
                    Transform {
                        rotation: rot,
                        translation: trans,
                    }
                })
                .collect();
            (BindPoseSource::IkData, locals)
        } else {
            if !ogf.ikdata.is_empty() {
                warnings.push(format!(
                    "OGF_S_IKDATA has {} records for {} bones (ignored, identity bind pose used)",
                    ogf.ikdata.len(),
                    count
                ));
            }
            (BindPoseSource::Fallback, vec![Transform::IDENTITY; count])
        };

        let mut bones = Vec::with_capacity(count);
        for i in 0..count {
            let name = ogf.bones[i].name.to_ascii_lowercase();
            let local = locals[i];
            bones.push(SkeletonBone {
                name,
                parent: parents[i],
                bind_local: local.to_mat4(),
                bind_rotation: local.rotation,
                bind_translation: local.translation,
            });
        }

        // Parents-first traversal order of the hierarchy (acyclic forest now,
        // so every bone is reached from a root and parents precede children).
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); count];
        let mut roots = Vec::new();
        for (i, p) in parents.iter().enumerate() {
            match p {
                Some(p) => children[*p].push(i),
                None => roots.push(i),
            }
        }
        let mut topo_order = Vec::with_capacity(count);
        let mut seen = vec![false; count];
        let mut stack: Vec<usize> = roots.iter().rev().copied().collect();
        while let Some(i) = stack.pop() {
            if seen[i] {
                continue;
            }
            seen[i] = true;
            topo_order.push(i);
            for &c in children[i].iter().rev() {
                stack.push(c);
            }
        }
        if topo_order.len() < count {
            // Defensive: `find_parent_cycle` returned `None` so this should be
            // unreachable; report the first unvisited bone instead of silently
            // evaluating it against stale matrices.
            let mut i = 0;
            while i < count && seen[i] {
                i += 1;
            }
            let (bone, parent) = parents
                .get(i)
                .copied()
                .flatten()
                .map_or((i, i), |p| (i, p));
            return Err(AnimError::BoneCycle {
                bone: ogf.bones[bone].name.to_ascii_lowercase(),
                parent: ogf.bones[parent].name.to_ascii_lowercase(),
            });
        }

        // Global bind pose and inverse bind matrices.
        let mut bind_global = vec![Mat4::IDENTITY; count];
        let mut inv_bind = vec![Mat4::IDENTITY; count];
        for &i in &topo_order {
            let local = bones[i].bind_local;
            let global = match parents[i] {
                Some(p) => bind_global[p] * local,
                None => local,
            };
            bind_global[i] = global;
            inv_bind[i] = global.inverse();
        }

        let fingerprint = skeleton_fingerprint(&bones);
        let mut skeleton = Skeleton {
            bones,
            bind_global,
            inv_bind,
            topo_order,
            slot_to_bone: Vec::new(),
            bind_source,
            repaired,
            warnings,
            fingerprint,
        };
        if let Some(sm) = &ogf.smparams {
            skeleton.apply_smparams(sm);
        }
        Ok(skeleton)
    }

    /// Map the motion slots of `S_SMPARAMS` onto the bones of this skeleton.
    ///
    /// `S_SMPARAMS` lists `(bone name, m_idx)` pairs; the engine builds
    /// `rm_bones[m_idx] = bone_id` (`motions_value::load`). The slot array is
    /// resized to `SmParams::slot_count`. Returns the number of mapped slots.
    pub fn apply_smparams(&mut self, sm: &SmParams) -> usize {
        let map = self.smparams_slot_map(sm);
        let mapped = map.iter().filter(|s| s.is_some()).count();
        self.slot_to_bone = map;
        mapped
    }

    /// The slot → bone map `S_SMPARAMS` produces for this skeleton, without
    /// storing it.
    ///
    /// Sparse slot maps are allowed: a bone may use any slot index below
    /// `min(sm.slot_count, MAX_MOTION_SLOTS)`. Higher slots are ignored (their
    /// motion channels stay unmapped), and the dense map never grows past the
    /// parser's [`MAX_MOTION_SLOTS`] limit even if `SmParams` was built by
    /// hand.
    pub fn smparams_slot_map(&self, sm: &SmParams) -> Vec<Option<usize>> {
        let cap = sm.slot_count.min(MAX_MOTION_SLOTS);
        let mut map = vec![None; cap];
        for part in &sm.parts {
            for b in &part.bones {
                let slot = b.slot as usize;
                if slot >= map.len() {
                    continue;
                }
                if let Some(id) = self.find_bone(&b.name) {
                    map[slot] = Some(id);
                }
            }
        }
        map
    }

    /// Number of bones.
    pub fn bone_count(&self) -> usize {
        self.bones.len()
    }

    /// All bones in file order.
    pub fn bones(&self) -> &[SkeletonBone] {
        &self.bones
    }

    /// Bone `index` (clamped lookup; `None` when out of range).
    pub fn bone(&self, index: usize) -> Option<&SkeletonBone> {
        self.bones.get(index)
    }

    /// Bone name; an empty string when `index` is out of range.
    pub fn bone_name(&self, index: usize) -> &str {
        self.bones.get(index).map_or("", |b| b.name.as_str())
    }

    /// Parent index of bone `index` (`None` for roots and out-of-range).
    pub fn parent(&self, index: usize) -> Option<usize> {
        self.bones.get(index).and_then(|b| b.parent)
    }

    /// Local bind transform of bone `index`.
    pub fn bind_local(&self, index: usize) -> Mat4 {
        self.bones.get(index).map_or(Mat4::IDENTITY, |b| b.bind_local)
    }

    /// Local bind rotation of bone `index`.
    pub fn bind_local_rotation(&self, index: usize) -> Quat {
        self.bones.get(index).map_or(Quat::IDENTITY, |b| b.bind_rotation)
    }

    /// Local bind translation of bone `index`.
    pub fn bind_local_translation(&self, index: usize) -> Vec3 {
        self.bones
            .get(index)
            .map_or(Vec3::ZERO, |b| b.bind_translation)
    }

    /// Global bind transform of bone `index` (the rest pose in model space).
    pub fn bind_global(&self, index: usize) -> Mat4 {
        self.bind_global
            .get(index)
            .copied()
            .unwrap_or(Mat4::IDENTITY)
    }

    /// Inverse bind matrix of bone `index` (model space → bone space).
    pub fn inv_bind(&self, index: usize) -> Mat4 {
        self.inv_bind
            .get(index)
            .copied()
            .unwrap_or(Mat4::IDENTITY)
    }

    /// Bone indices ordered parents-first.
    pub fn topo_order(&self) -> &[usize] {
        &self.topo_order
    }

    /// Index of the root bone (the first bone without a parent).
    pub fn root(&self) -> Option<usize> {
        self.bones.iter().position(|b| b.parent.is_none())
    }

    /// Motion slot → bone index (`S_SMPARAMS`); empty when no `S_SMPARAMS` was
    /// applied.
    pub fn slot_to_bone(&self) -> &[Option<usize>] {
        &self.slot_to_bone
    }

    /// Bone driven by motion slot `slot`, if the map is known.
    pub fn bone_for_slot(&self, slot: usize) -> Option<usize> {
        self.slot_to_bone.get(slot).copied().flatten()
    }

    /// Find a bone by name (case insensitive), first occurrence wins.
    ///
    /// Compares ASCII-case-insensitively without allocating temporary strings
    /// (plan 63/W8: the previous lower-case round trip built a `String` per
    /// lookup and per candidate bone).
    pub fn find_bone(&self, name: &str) -> Option<usize> {
        self.bones
            .iter()
            .position(|b| b.name.eq_ignore_ascii_case(name))
    }

    /// Stable fingerprint of the bone count and bone names (key of the shared
    /// animation-mask cache, plan 63/W8). Two skeletons with the same ordered
    /// bone names hash to the same value.
    pub fn fingerprint(&self) -> u64 {
        self.fingerprint
    }

    /// Where the bind pose came from.
    pub fn bind_source(&self) -> BindPoseSource {
        self.bind_source
    }

    /// `true` when the hierarchy was loaded with [`Self::from_ogf_repaired`]
    /// and at least one parent cycle was broken (the model is not a faithful
    /// rig and must not be animated in gameplay).
    pub fn is_repaired(&self) -> bool {
        self.repaired
    }

    /// Non-fatal diagnostics collected while building the skeleton.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rotation difference in radians (avoids `Quat::angle_between`, which
    /// turns NaN for rounding-level dot products above 1).
    fn quat_angle(a: Quat, b: Quat) -> f32 {
        let v = (a * b.conjugate()).xyz().length().min(1.0);
        2.0 * v.asin()
    }

    #[test]
    fn bind_local_uses_setxyzi_angles() {
        // `bip01_l_toe0` of `stalker_hero_1.ogf`: rest rotate (0, -1.5708, 0)
        // radians -> `setHPB(+pi/2, 0, 0)` -> a -90 degree turn about Y.
        let ik = OgfBoneIk {
            rest_rotate: [0.0, -1.570_796_3, 0.0],
            rest_translate: [0.133, 0.0, 0.158],
            ..Default::default()
        };
        let (m, rot, trans) = bind_local_from_ik(&ik);
        let x = m.transform_vector3(Vec3::X);
        let z = m.transform_vector3(Vec3::Z);
        assert!((x - Vec3::Z).length() < 1e-5, "x -> {x:?}");
        assert!((z + Vec3::X).length() < 1e-5, "z -> {z:?}");
        assert!((trans - Vec3::new(0.133, 0.0, 0.158)).length() < 1e-6);
        // Same rotation as a quaternion, negative Y rotation by 90 degrees.
        let q = Quat::from_rotation_y(-std::f32::consts::FRAC_PI_2);
        assert!(quat_angle(rot, q) < 1e-4, "rot = {rot:?}");
    }

    #[test]
    fn parent_cycle_is_rejected_by_default() {
        let ogf = crate::tests_support::ogf_with_bones(&[
            ("a", "b", [0.0; 3], [0.0; 3]),
            ("b", "a", [0.0; 3], [0.0, 1.0, 0.0]),
            ("root", "", [0.0; 3], [0.0; 3]),
            ("child", "root", [0.0; 3], [1.0, 0.0, 0.0]),
        ]);
        match Skeleton::from_ogf(&ogf) {
            Err(AnimError::BoneCycle { bone, parent }) => {
                assert_eq!(bone, "b");
                assert_eq!(parent, "a");
            }
            other => panic!("cycle must be rejected, got {other:?}"),
        }
    }

    #[test]
    fn repaired_cycle_breaks_deterministically_and_orders_parents_first() {
        let ogf = crate::tests_support::ogf_with_bones(&[
            ("a", "b", [0.0; 3], [0.0; 3]),
            ("b", "a", [0.0; 3], [0.0, 1.0, 0.0]),
            ("root", "", [0.0; 3], [0.0; 3]),
            ("child", "root", [0.0; 3], [1.0, 0.0, 0.0]),
        ]);
        let skel = Skeleton::from_ogf_repaired(&ogf).expect("repaired skeleton");
        assert!(skel.is_repaired());
        assert!(
            skel.warnings().iter().any(|w| w.contains("cycle")),
            "warnings: {:?}",
            skel.warnings()
        );
        // The lowest-index bone of the cycle (`a`) became a root.
        assert_eq!(skel.parent(0), None);
        assert_eq!(skel.parent(1), Some(0));
        assert_eq!(skel.parent(2), None);
        assert_eq!(skel.parent(3), Some(2));
        // Parents always precede children in the traversal order.
        let mut pos = vec![usize::MAX; skel.bone_count()];
        for (p, &b) in skel.topo_order().iter().enumerate() {
            pos[b] = p;
        }
        for (i, b) in skel.bones().iter().enumerate() {
            if let Some(parent) = b.parent {
                assert!(
                    pos[parent] < pos[i],
                    "parent {parent} after child {i} in {:?}",
                    skel.topo_order()
                );
            }
        }
        // A strict load of the same OGF stays an error (no silent repair).
        assert!(Skeleton::from_ogf(&ogf).is_err());
    }

    #[test]
    fn duplicate_names_unknown_parent_and_roots_are_diagnosed_separately() {
        let ogf = crate::tests_support::ogf_with_bones(&[
            ("root", "", [0.0; 3], [0.0; 3]),
            ("dup", "root", [0.0; 3], [0.0, 1.0, 0.0]),
            ("dup", "root", [0.0; 3], [0.0, 2.0, 0.0]),
            ("orphan", "missing", [0.0; 3], [0.0; 3]),
            ("other_root", "", [0.0; 3], [0.0; 3]),
        ]);
        let skel = Skeleton::from_ogf(&ogf).expect("warnings, not errors");
        assert!(!skel.is_repaired());
        let warnings = skel.warnings();
        assert!(
            warnings.iter().filter(|w| w.contains("repeats the name")).count() == 1,
            "{warnings:?}"
        );
        assert!(
            warnings.iter().filter(|w| w.contains("unknown parent")).count() == 1,
            "{warnings:?}"
        );
        assert_eq!(skel.parent(3), None, "unknown parent becomes a root");
        assert_eq!(skel.parent(4), None, "independent root stays a root");
        // First occurrence of the duplicated name wins.
        assert_eq!(skel.parent(2), Some(0));
        assert_eq!(skel.bone_name(1), "dup");
    }

    #[test]
    fn hand_built_huge_slot_count_does_not_allocate_a_huge_map() {
        use gwe_assets_xray::skeleton::{SmBone, SmParams, SmPart};
        let ogf = crate::tests_support::ogf_with_bones(&[
            ("root", "", [0.0; 3], [0.0; 3]),
            ("mid", "root", [0.0; 3], [0.0, 1.0, 0.0]),
        ]);
        let mut skel = Skeleton::from_ogf(&ogf).expect("skeleton");
        let sm = SmParams {
            version: 4,
            parts: vec![SmPart {
                name: "default".to_owned(),
                bones: vec![
                    SmBone {
                        name: "root".to_owned(),
                        slot: 0,
                    },
                    SmBone {
                        name: "mid".to_owned(),
                        slot: 1,
                    },
                    // Beyond the parser limit: ignored, never sizes the map.
                    SmBone {
                        name: "mid".to_owned(),
                        slot: u32::MAX,
                    },
                ],
            }],
            motion_defs: Vec::new(),
            slot_count: usize::MAX,
        };
        let mapped = skel.apply_smparams(&sm);
        assert_eq!(mapped, 2);
        assert_eq!(skel.slot_to_bone().len(), gwe_assets_xray::skeleton::MAX_MOTION_SLOTS);
        assert_eq!(skel.bone_for_slot(0), Some(0));
        assert_eq!(skel.bone_for_slot(1), Some(1));
        assert_eq!(skel.bone_for_slot(gwe_assets_xray::skeleton::MAX_MOTION_SLOTS), None);
    }

    #[test]
    fn global_matrices_do_not_depend_on_buffer_contents() {
        let ogf = crate::tests_support::ogf_with_bones(&[
            ("root", "", [0.0; 3], [0.0; 3]),
            ("mid", "root", [0.0; 3], [0.0, 1.0, 0.0]),
            ("tip", "mid", [0.0; 3], [0.0, 1.0, 0.0]),
        ]);
        let skel = Skeleton::from_ogf(&ogf).expect("skeleton");
        let pose = crate::pose::LocalPose::bind(&skel);
        let mut a = vec![Mat4::from_translation(Vec3::new(7.0, -3.0, 2.0)); skel.bone_count()];
        let mut b = vec![Mat4::from_translation(Vec3::new(-9.0, 4.0, 0.5)); skel.bone_count()];
        crate::pose::compute_global_matrices(&skel, &pose, &mut a);
        crate::pose::compute_global_matrices(&skel, &pose, &mut b);
        assert_eq!(a, b);
    }
}
