//! Loading of a HUD weapon OGF into the data the renderer and the aim solver
//! need (plan 48, wave 2B).
//!
//! The parser and the skinned-vertex decoder are the ones the NPC system
//! already uses (`crate::npc`): `OgfFile::parse`, [`npc::collect_visual`],
//! [`npc::decode_skinned_vertices`] and [`npc::load_ogf_texture`] — no second
//! OGF parser. On top of the shared decoding this module builds:
//!
//! * the rest-pose skeleton (`gwe-anim`: `Skeleton::from_ogf` +
//!   `LocalPose::bind`), the global bone matrices (the `BoneTable` the
//!   `gwe-viewmodel` aim solver looks bones up in) and the skinning palette
//!   (`compute_skin_matrices`, `global * inverse(bind)` — identical to the NPC
//!   palettes; in the rest pose it is the identity);
//! * the `SkinnedMesh` for `HudLayer::Weapon`;
//! * the albedo texture: the model's own DDS when installed in the asset root,
//!   else the procedural checker fallback (never fails the load).

use std::time::Instant;

use glam::{Mat4, Vec4};
use gwe_anim::{compute_global_matrices, compute_skin_matrices, LocalPose, Skeleton};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::OgfFile;
use gwe_render::scene::checker_texture_rgba8;
use gwe_render::{SkinnedMesh, WorldTexture};
use gwe_viewmodel::BoneTable;

use super::cli::{model_virtual_path, validate_model_path};
use super::laser::{strip_bone_triangles, DotMeshStats, DEFAULT_DOT_MIN_VOTES};
use crate::npc;

// The X-Ray HUD faces +Z. GWE turns that axis toward camera -Z with a
// half-turn about Y. Reflect the asset's X first so that the combination
// reverses depth while preserving the player's anatomical left and right.
pub(super) const HUD_ASSET_BASIS: Mat4 =
    Mat4::from_cols(Vec4::new(-1.0, 0.0, 0.0, 0.0), Vec4::Y, Vec4::Z, Vec4::W);

/// Converts a native OGF transform between two HUD asset spaces.
pub(super) fn hud_asset_transform(transform: Mat4) -> Mat4 {
    // S * transform * S, with S diagonal. Express as sign changes to keep
    // palette and attachment updates cheap.
    let flip_x = Vec4::new(-1.0, 1.0, 1.0, 1.0);
    Mat4::from_cols(
        transform.x_axis * -flip_x,
        transform.y_axis * flip_x,
        transform.z_axis * flip_x,
        transform.w_axis * flip_x,
    )
}

/// Primary aim bone of a HUD weapon / scope model (`wpn_scope` in X-Ray).
pub const SCOPE_BONE: &str = "wpn_scope";

/// Fallback texture edge length when the model's own DDS is not installed.
const FALLBACK_TEXTURE_SIZE: u32 = 64;

/// Loaded HUD weapon model: skinned mesh + texture + rest-pose skeleton.
pub struct ViewModelModel {
    /// Normalised path relative to `gamedata/meshes`.
    pub path: String,
    /// Virtual asset-root path (`meshes/...`).
    #[allow(dead_code)]
    pub virtual_path: String,
    /// Mesh uploaded to `HudLayer::Weapon`.
    pub mesh: SkinnedMesh,
    /// Rest-pose skeleton (bones + bind pose).
    pub skeleton: Skeleton,
    pub motion_refs: Vec<String>,
    /// Rest-pose global (model-space) bone matrices for the aim solver.
    pub bones: BoneTable,
    /// Rest-pose skinning palette (`global * inverse(bind)`, identity in rest).
    pub palette: Vec<Mat4>,
    /// Scratch buffer of the current-pose global bone matrices (reused by
    /// [`ViewModelModel::apply_pose`], no per-update allocation).
    globals: Vec<Mat4>,
    /// Albedo texture (model DDS or procedural checker fallback).
    pub texture: WorldTexture,
    /// Human-readable note about the texture source.
    pub texture_note: String,
    pub texture_path: Option<String>,
    /// `true` when the model has the [`SCOPE_BONE`] bone.
    pub has_scope_bone: bool,
    /// Laser dot mesh filter result (`--laser`): `None` when the laser is off
    /// (the mesh is uploaded unchanged).
    #[allow(dead_code)]
    pub dot_mesh: Option<DotMeshStats>,
    /// Load report lines (printed once by the app at start-up).
    pub report: Vec<String>,
}

impl ViewModelModel {
    /// Loads `rel_path` (validated, relative to `gamedata/meshes`) from the
    /// asset root at `root_path`; the mesh is kept whole.
    ///
    /// Errors are plain messages (missing root, missing file, parse / skeleton
    /// failure, empty geometry) — the caller logs them and disables the
    /// viewmodel; nothing panics.
    #[allow(dead_code)]
    pub fn load(root_path: &str, rel_path: &str) -> Result<Self, String> {
        Self::load_with_laser_bone(root_path, rel_path, None)
    }

    /// Loads `rel_path` and, when `hide_bone` is given (`--laser`: the
    /// `LaserConfig::dot_bone`, default `dot`), removes the triangles skinned
    /// to that bone from the uploaded mesh (the mesh of the laser dot itself —
    /// the dot is drawn as a world-space glow at the physics hit instead). A
    /// model without that bone or without geometry on it loads unchanged.
    pub fn load_with_laser_bone(
        root_path: &str,
        rel_path: &str,
        hide_bone: Option<&str>,
    ) -> Result<Self, String> {
        let rel = validate_model_path(rel_path)?;
        let vpath = model_virtual_path(&rel);
        let root = AssetRoot::open(root_path).map_err(|e| format!("asset root '{root_path}': {e}"))?;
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
        let skeleton =
            Skeleton::from_ogf(&ogf).map_err(|e| format!("{vpath}: skeleton: {e}"))?;
        let bone_count = skeleton.bone_count();
        let pose = LocalPose::bind(&skeleton);
        let mut globals = vec![Mat4::IDENTITY; bone_count];
        compute_global_matrices(&skeleton, &pose, &mut globals);
        let mut palette = vec![Mat4::IDENTITY; bone_count];
        compute_skin_matrices(&skeleton, &pose, &mut palette);
        for skin in &mut palette {
            *skin = hud_asset_transform(*skin);
        }
        let mut bones = BoneTable::new();
        for (i, bone) in skeleton.bones().iter().enumerate() {
            bones.push(bone.name.clone(), hud_asset_transform(globals[i]));
        }
        let skeleton_ms = t.elapsed().as_secs_f64() * 1000.0;
        report.push(format!(
            "viewmodel model: {vpath} ({}) | {bone_count} bones ({:?}), bind pose rest | parse {parse_ms:.1} ms, skeleton {skeleton_ms:.1} ms",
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
        for vertex in &mut vertices {
            vertex.position[0] = -vertex.position[0];
            vertex.normal[0] = -vertex.normal[0];
        }
        // Reflection reverses winding. Keep the original visible faces in
        // the skinned pass and leave the texture mapping on its own vertices.
        for triangle in indices.chunks_exact_mut(3) {
            triangle.swap(1, 2);
        }
        let mesh = SkinnedMesh {
            vertices,
            indices,
            bone_count: bone_count as u32,
        };
        mesh.validate()
            .map_err(|e| format!("{vpath}: decoded mesh: {e}"))?;
        report.push(format!(
            "viewmodel mesh: {} vertices, {} indices ({} triangles), {bone_count} bones | decode {:.1} ms",
            mesh.vertices.len(),
            mesh.indices.len(),
            mesh.triangle_count(),
            t.elapsed().as_secs_f64() * 1000.0
        ));
        if let Some(aabb) = mesh.aabb() {
            report.push(format!(
                "  mesh aabb: [{:.2}, {:.2}, {:.2}] .. [{:.2}, {:.2}, {:.2}]",
                aabb[0], aabb[1], aabb[2], aabb[3], aabb[4], aabb[5]
            ));
        }
        // --- laser dot mesh (plan 48 §4.1): hide the geometry skinned to the
        // `dot` bone once at load; the dot itself is the world-space glow.
        let (mesh, dot_mesh) = match hide_bone {
            Some(bone) => {
                let bone_names: Vec<&str> =
                    skeleton.bones().iter().map(|b| b.name.as_str()).collect();
                let (filtered, stats) =
                    strip_bone_triangles(mesh, &bone_names, bone, DEFAULT_DOT_MIN_VOTES);
                report.push(format!("  {}", stats.line()));
                if stats.applied {
                    filtered
                        .validate()
                        .map_err(|e| format!("{vpath}: laser dot mesh: {e}"))?;
                }
                match skeleton.find_bone(bone) {
                    Some(i) => {
                        let p = skeleton.bind_global(i).transform_point3(glam::Vec3::ZERO);
                        report.push(format!(
                            "  laser bone '{bone}': bind_global ({:.4}, {:.4}, {:.4})",
                            p.x, p.y, p.z
                        ));
                    }
                    None => report.push(format!(
                        "  no '{bone}' bone: laser dot stays off (fallback)"
                    )),
                }
                (filtered, Some(stats))
            }
            None => (mesh, None),
        };
        let has_scope_bone = skeleton.find_bone(SCOPE_BONE).is_some();
        if has_scope_bone {
            let scope = skeleton
                .find_bone(SCOPE_BONE)
                .map(|i| skeleton.bind_global(i).transform_point3(glam::Vec3::ZERO));
            if let Some(p) = scope {
                report.push(format!(
                    "  aim bone '{SCOPE_BONE}': bind_global ({:.4}, {:.4}, {:.4})",
                    p.x, p.y, p.z
                ));
            }
        } else {
            report.push(format!(
                "  no '{SCOPE_BONE}' bone: aim mode keeps the hip transform (fallback)"
            ));
        }

        // --- texture (own DDS else procedural checker) ----------------------
        let (texture, texture_note, texture_path) = match npc::load_ogf_texture(&root, &texture_names, &mut report)
        {
            Some((path, tex)) => (tex, format!("model texture {path}"), Some(path)),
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
                (tex, note, None)
            }
        };
        report.push(format!("  texture: {texture_note}"));
        report.push(format!(
            "viewmodel load done: {:.1} ms total (CPU)",
            t_all.elapsed().as_secs_f64() * 1000.0
        ));
        Ok(Self {
            path: rel,
            virtual_path: vpath,
            mesh,
            skeleton,
            motion_refs: ogf.motion_refs,
            bones,
            palette,
            globals,
            texture,
            texture_note,
            texture_path,
            has_scope_bone,
            dot_mesh,
            report,
        })
    }

    /// Recomputes the **current-pose** bone table (`bones`) and skinning
    /// palette (`palette`) from `pose` (the local transforms of the skeleton
    /// in this frame).
    ///
    /// This is the pose-update hook the aim solver and the HUD instance read:
    /// the aim offset is always solved from the bone matrices of the current
    /// pose (`model.bones`), never from a stored idle/rest constant, and the
    /// uploaded palette is the current-pose skinning (`global * inverse(bind)`).
    /// Callers bump the pose revision so the [`gwe_viewmodel::AimCache`] key
    /// changes and the offset is re-solved for the new pose.
    ///
    /// Reuses the scratch buffers: steady-state pose updates allocate nothing.
    pub fn apply_pose(&mut self, pose: &LocalPose) -> Result<(), String> {
        self.apply_skin_pose(pose)?;
        for (i, bone) in self.skeleton.bones().iter().enumerate() {
            self.bones.push(&bone.name, hud_asset_transform(self.globals[i]));
        }
        Ok(())
    }

    /// Updates the palette and indexed globals without rebuilding the name table.
    pub(super) fn apply_skin_pose(&mut self, pose: &LocalPose) -> Result<(), String> {
        let n = self.skeleton.bone_count();
        if pose.bones.len() != n {
            return Err(format!(
                "pose has {} bones, the skeleton has {n}",
                pose.bones.len()
            ));
        }
        self.globals.resize(n, Mat4::IDENTITY);
        compute_global_matrices(&self.skeleton, pose, &mut self.globals);
        self.palette.resize(n, Mat4::IDENTITY);
        for (i, (palette, global)) in self.palette.iter_mut().zip(&self.globals).enumerate() {
            *palette = hud_asset_transform(*global * self.skeleton.inv_bind(i));
        }
        Ok(())
    }

    /// Native OGF transform for composing poses and attachments before conversion.
    pub(super) fn global_bone(&self, index: usize) -> Mat4 {
        self.globals[index]
    }
}
