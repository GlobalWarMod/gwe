//! Loading of the first-person body OGF (plan 48, wave 2C; plan 46 §3.5).
//!
//! The OGF parser, the skinned-vertex decoder and the texture loader are the
//! ones the NPC system and the viewmodel already use (`crate::npc`:
//! `OgfFile::parse`, [`npc::collect_visual`], [`npc::load_ogf_texture`]) — no
//! second OGF parser. On top of the shared decoding this module builds:
//!
//! * the rest-pose skeleton (`gwe-anim`: `Skeleton::from_ogf` +
//!   `LocalPose::bind`) and the skinning palette (`compute_skin_matrices`,
//!   `global * inverse(bind)`; the identity in the rest pose, exactly like the
//!   NPC palettes);
//! * the **filtered** [`SkinnedMesh`] for `HudLayer::Body`: the full character
//!   mesh with the [`BodyMask`] applied once at load (dropped triangles +
//!   compacted vertex buffer, see [`super::mask`]);
//! * the procedural gait rig ([`GaitRig`]: the pelvis / hip / knee / ankle bone
//!   handles of the skeleton);
//! * the albedo texture: the model's own DDS when installed in the asset root,
//!   else the procedural checker fallback (never fails the load).

use std::time::Instant;

use glam::Mat4;
use gwe_anim::{compute_global_matrices, compute_skin_matrices, LocalPose, Skeleton};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::OgfFile;
use gwe_render::scene::checker_texture_rgba8;
use gwe_render::{SkinnedMesh, WorldTexture};

use super::gait::GaitRig;
use super::mask::{filter_mesh, BodyMask, MaskStats};
use crate::npc;

/// Fallback texture edge length when the model's own DDS is not installed.
const FALLBACK_TEXTURE_SIZE: u32 = 64;

/// Number of histogram entries printed in the load report.
const HISTOGRAM_REPORT_LEN: usize = 10;

/// Loaded body model: filtered skinned mesh + texture + skeleton + gait rig.
pub struct BodyModel {
    /// Normalised path relative to `gamedata/meshes`.
    pub path: String,
    /// Virtual asset-root path (`meshes/...`).
    #[allow(dead_code)]
    pub virtual_path: String,
    /// Filtered (compacted) mesh uploaded to `HudLayer::Body`.
    pub mesh: SkinnedMesh,
    /// Rest-pose skeleton (bones + bind pose).
    pub skeleton: Skeleton,
    /// Skinning palette of the current pose (`global * inverse(bind)`).
    pub palette: Vec<Mat4>,
    /// Pre-IK global transforms. Skinning computes the final globals in-place.
    pub(super) globals: Vec<Mat4>,
    /// Albedo texture (model DDS or procedural checker fallback).
    pub texture: WorldTexture,
    /// Human-readable note about the texture source.
    pub texture_note: String,
    /// What the visibility mask did to the mesh (load report, tests).
    pub mask_stats: MaskStats,
    pub cut_caps: bool,
    /// Gait bone handles of the skeleton.
    pub rig: GaitRig,
    /// Load report lines (printed once by the app at start-up).
    pub report: Vec<String>,
}

impl BodyModel {
    /// Loads `rel_path` (validated, relative to `gamedata/meshes`) from the
    /// asset root at `root_path` and applies `mask`.
    ///
    /// Errors are plain messages (missing root, missing file, parse / skeleton
    /// failure, empty geometry, a mask that removed every triangle) — the
    /// caller logs them and disables the body rig; nothing panics.
    #[allow(dead_code)]
    pub fn load(root_path: &str, rel_path: &str, mask: &BodyMask) -> Result<Self, String> {
        let rel = crate::body_app::cli::validate_body_model_path(rel_path)?;
        let root =
            AssetRoot::open(root_path).map_err(|e| format!("asset root '{root_path}': {e}"))?;
        Self::load_in(&root, &rel, mask)
    }

    /// Like [`BodyModel::load`] with an already opened asset root.
    pub fn load_in(root: &AssetRoot, rel_path: &str, mask: &BodyMask) -> Result<Self, String> {
        Self::load_in_with_caps(root, rel_path, mask, false)
    }

    pub fn load_in_with_caps(
        root: &AssetRoot,
        rel_path: &str,
        mask: &BodyMask,
        cut_caps: bool,
    ) -> Result<Self, String> {
        let rel = crate::body_app::cli::validate_body_model_path(rel_path)?;
        let vpath = crate::viewmodel_app::cli::model_virtual_path(&rel);
        let t_all = Instant::now();
        let mut report = Vec::new();

        // --- read + parse ---------------------------------------------------
        let t = Instant::now();
        let bytes = root
            .read(&vpath)
            .map_err(|e| format!("read {vpath}: {e}"))?;
        let ogf = OgfFile::parse(&bytes).map_err(|e| format!("parse {vpath}: {e}"))?;
        let parse_ms = t.elapsed().as_secs_f64() * 1000.0;

        // --- skeleton + rest pose ------------------------------------------
        let t = Instant::now();
        let skeleton = Skeleton::from_ogf(&ogf).map_err(|e| format!("{vpath}: skeleton: {e}"))?;
        let bone_count = skeleton.bone_count();
        let pose = LocalPose::bind(&skeleton);
        let mut globals = vec![Mat4::IDENTITY; bone_count];
        compute_global_matrices(&skeleton, &pose, &mut globals);
        let mut palette = vec![Mat4::IDENTITY; bone_count];
        compute_skin_matrices(&skeleton, &pose, &mut palette);
        let skeleton_ms = t.elapsed().as_secs_f64() * 1000.0;
        report.push(format!(
            "body model: {vpath} ({}) | {bone_count} bones ({:?}), bind pose rest | parse {parse_ms:.1} ms, skeleton {skeleton_ms:.1} ms",
            ogf.header.type_name(),
            skeleton.bind_source()
        ));
        for w in skeleton.warnings() {
            report.push(format!("  skeleton warning: {w}"));
        }

        // --- geometry (root + children, shared NPC decoder) -----------------
        let t = Instant::now();
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        let mut texture_names = Vec::new();
        npc::collect_visual(
            &ogf,
            bone_count,
            &mut vertices,
            &mut indices,
            &mut texture_names,
            &mut report,
        )?;
        if vertices.is_empty() || indices.is_empty() {
            return Err(format!("{vpath}: no skeleton geometry decoded"));
        }
        let full = SkinnedMesh {
            vertices,
            indices,
            bone_count: bone_count as u32,
        };
        full.validate()
            .map_err(|e| format!("{vpath}: decoded mesh: {e}"))?;
        let decode_ms = t.elapsed().as_secs_f64() * 1000.0;
        report.push(format!(
            "body mesh: {} vertices, {} indices ({} triangles), {bone_count} bones | decode {decode_ms:.1} ms",
            full.vertices.len(),
            full.indices.len(),
            full.triangle_count()
        ));
        if let Some(aabb) = full.aabb() {
            report.push(format!(
                "  source aabb: [{:.2}, {:.2}, {:.2}] .. [{:.2}, {:.2}, {:.2}]",
                aabb[0], aabb[1], aabb[2], aabb[3], aabb[4], aabb[5]
            ));
        }

        // --- visibility mask (once, at load) --------------------------------
        let t = Instant::now();
        let bone_names: Vec<&str> = skeleton.bones().iter().map(|b| b.name.as_str()).collect();
        let (mut mesh, mask_stats) = filter_mesh(&full, &bone_names, mask);
        if mask == &BodyMask::lower_body() {
            if cut_caps {
                let caps = super::cut_caps::close_cuts(&full, &mut mesh);
                report.push(format!("  body cut caps: {caps} triangles"));
            }
            // The camera is directly above the capsule origin. Set the hips
            // behind the eyes (+Z is forward), leaving boots and knees fixed.
            // Keep the original belt triangles and atlas coordinates intact.
            for vertex in &mut mesh.vertices {
                let t = ((vertex.position[1] - 0.50) / 0.55).clamp(0.0, 1.0);
                // Continue the jacket below the bottom of the view at steep
                // pitch. The cut across the upper spine stays behind the eyes.
                let torso = ((vertex.position[1] - 1.0) / 0.35).clamp(0.0, 1.0);
                vertex.position[2] -= 0.25 * t + 0.22 * torso;
            }
        }
        if mesh.is_empty() {
            return Err(format!(
                "{vpath}: body mask '{}' removed every triangle ({} bones, missing [{}])",
                mask_stats.preset,
                mask_stats.bones,
                mask_stats.missing_bones.join(", ")
            ));
        }
        mesh.validate()
            .map_err(|e| format!("{vpath}: filtered mesh: {e}"))?;
        let mask_ms = t.elapsed().as_secs_f64() * 1000.0;
        report.push(format!(
            "  {} | mask {mask_ms:.1} ms",
            mask_stats.line()
        ));
        let histogram = mask_stats.histogram();
        if !histogram.is_empty() {
            let parts: Vec<String> = histogram
                .iter()
                .filter(|(_, n)| *n > 0)
                .take(HISTOGRAM_REPORT_LEN)
                .map(|(name, n)| format!("{name} {n}"))
                .collect();
            report.push(format!(
                "  source triangles by dominant bone: {}",
                parts.join(", ")
            ));
        }
        if let Some(aabb) = mesh.aabb() {
            report.push(format!(
                "  body aabb: [{:.2}, {:.2}, {:.2}] .. [{:.2}, {:.2}, {:.2}]",
                aabb[0], aabb[1], aabb[2], aabb[3], aabb[4], aabb[5]
            ));
        }
        // Drop the full (unfiltered) mesh before the texture is decoded: only
        // the filtered geometry stays in memory.
        drop(full);

        // --- gait rig --------------------------------------------------------
        let rig = GaitRig::from_skeleton(&skeleton);
        report.push(format!(
            "  gait rig: {}/7 bones (pelvis {}, thighs {}/{}, calves {}/{}, feet {}/{})",
            rig.resolved(),
            rig.pelvis.is_some(),
            rig.l_thigh.is_some(),
            rig.r_thigh.is_some(),
            rig.l_calf.is_some(),
            rig.r_calf.is_some(),
            rig.l_foot.is_some(),
            rig.r_foot.is_some()
        ));

        // --- texture (own DDS else procedural checker) ----------------------
        let (texture, texture_note) =
            match npc::load_ogf_texture(root, &texture_names, &mut report) {
                Some((path, tex)) => (tex, format!("model texture {path}")),
                None => {
                    let note = format!(
                        "fallback: procedural checker {FALLBACK_TEXTURE_SIZE}x{FALLBACK_TEXTURE_SIZE} (model textures not installed: {})",
                        texture_names.join(", ")
                    );
                    let tex = WorldTexture::rgba8(
                        FALLBACK_TEXTURE_SIZE,
                        FALLBACK_TEXTURE_SIZE,
                        checker_texture_rgba8(FALLBACK_TEXTURE_SIZE),
                    );
                    (tex, note)
                }
            };
        report.push(format!("  texture: {texture_note}"));
        report.push(format!(
            "body load done: {:.1} ms total (CPU)",
            t_all.elapsed().as_secs_f64() * 1000.0
        ));
        Ok(Self {
            path: rel,
            virtual_path: vpath,
            mesh,
            skeleton,
            palette,
            globals,
            texture,
            texture_note,
            mask_stats,
            cut_caps,
            rig,
            report,
        })
    }

    /// Rest-pose pose of the model skeleton (base of the procedural gait).
    pub fn bind_pose(&self) -> LocalPose {
        LocalPose::bind(&self.skeleton)
    }

    /// Recomputes the skinning palette ([`BodyModel::palette`]) from `pose`
    /// (the local transforms of the skeleton this frame).
    ///
    /// Reuses the scratch buffers: steady-state pose updates allocate nothing.
    /// The palette is the current-pose `global * inverse(bind)`, so the kept
    /// part of the mesh deforms with the animated hips/knees/ankles.
    pub fn apply_pose(&mut self, pose: &LocalPose) -> Result<(), String> {
        let n = self.skeleton.bone_count();
        if pose.bones.len() != n {
            return Err(format!(
                "pose has {} bones, the skeleton has {n}",
                pose.bones.len()
            ));
        }
        self.palette.resize(n, Mat4::IDENTITY);
        compute_skin_matrices(&self.skeleton, pose, &mut self.palette);
        Ok(())
    }

    /// `true` when the current palette is the rest pose (identity matrices).
    #[cfg(test)]
    pub fn palette_is_identity(&self) -> bool {
        let identity = Mat4::IDENTITY.to_cols_array();
        self.palette.iter().all(|m| {
            m.to_cols_array()
                .iter()
                .zip(identity.iter())
                .all(|(a, b)| (a - b).abs() < 1.0e-5)
        })
    }
}
