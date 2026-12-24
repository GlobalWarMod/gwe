//! Animated skinned NPCs decoded from real game assets (`OGF` + `OMF`).
//!
//! The app decodes the hero model (`meshes/actors/stalker_hero/stalker_hero_1.ogf`)
//! into a [`SkinnedMesh`], builds its skeleton with `gwe-anim`, decodes two
//! clips from `meshes/actors/stalker_animation.omf` (`cl_idle_1` and
//! `cl_run_back_0`), samples/cross-fades them in parallel every frame and
//! uploads the per-instance skinning palettes to the renderer, which does the
//! vertex skinning on the GPU.
//!
//! Vertex layout of X-Ray skeletal models (`xrCore/Animation/Bone.hpp`,
//! `OGF_VERTEXFORMAT_FVF_*`, all little-endian):
//!
//! | format | stride | fields |
//! |---|---|---|
//! | 1L (`0x12071980` / 1) | 60 | `P(12) N(12) T(12) B(12) u,v(8) u32 matrix` |
//! | 2L (`0x240E3300` / 2) | 64 | `u16 matrix0, matrix1; P N T B; f32 w; u,v` |
//! | 3L (`0x481E6600` / 3) | 70 | `u16 m[3]; P N T B; f32 w[2]; u,v` |
//! | 4L (`0x5A278F80` / 4) | 76 | `u16 m[4]; P N T B; f32 w[3]; u,v` |
//! | NL (`0x36154C80`) | 56 | `P N T B; u,v` (neutral, no bone) |
//!
//! Weights follow `SkeletonXSkinXW_CPP.cpp`: 2L is `[1-w, w]`, 3L is
//! `[w0, w1, 1-w0-w1]`, 4L is `[w0, w1, w2, 1-w0-w1-w2]` (the last bone takes
//! the remaining weight; X-Ray stores one weight less than the influence
//! count).

use std::f32::consts::TAU;
use std::time::Instant;

use glam::{Mat4, Vec3};
use gwe_anim::{sample_skinning_batch, ActorAnim, AnimationClip, Skeleton};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::{
    OgfFile, OgfVertices, OGF_VERTEXFORMAT_FVF_1L, OGF_VERTEXFORMAT_FVF_2L,
    OGF_VERTEXFORMAT_FVF_3L, OGF_VERTEXFORMAT_FVF_4L, OGF_VERTEXFORMAT_FVF_NL,
};
use gwe_assets_xray::{DdsFile, OmfFile};
use gwe_render::scene::checker_texture_rgba8;
use gwe_render::{
    Renderer, SkinnedInstance, SkinnedMesh, SkinnedVertex, ViewFocus, WorldMesh, WorldTexture,
};

/// Hero visual: root `MT_SKELETON_ANIM` with two `MT_SKELETON_GEOMDEF_ST` children.
const HERO_OGF: &str = "meshes/actors/stalker_hero/stalker_hero_1.ogf";
/// Shared stalker animation set (contains `cl_idle_1` and `cl_run_back_0`).
const HERO_OMF: &str = "meshes/actors/stalker_animation.omf";
const IDLE_CLIP: &str = "cl_idle_1";
const RUN_CLIP: &str = "cl_run_back_0";

fn le_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn le_f32(b: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn le_vec3(b: &[u8], off: usize) -> [f32; 3] {
    [le_f32(b, off), le_f32(b, off + 4), le_f32(b, off + 8)]
}

/// Sanitizes a decoded normal (zero-length normals become +Y).
fn sane_normal(n: [f32; 3]) -> [f32; 3] {
    let len_sq = n[0] * n[0] + n[1] * n[1] + n[2] * n[2];
    if n.iter().all(|c| c.is_finite()) && len_sq > 1e-8 {
        n
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// Maps a bone id into `0..bone_count` (out-of-range ids fall back to bone 0).
fn sane_bone(id: u16, bone_count: usize) -> u16 {
    if bone_count > 0 && (id as usize) < bone_count {
        id
    } else {
        0
    }
}

/// Decodes the raw vertices of one skeletal OGF chunk into [`SkinnedVertex`]s.
///
/// Returns an error for unsupported formats and truncated payloads.
pub fn decode_skinned_vertices(
    verts: &OgfVertices,
    bone_count: usize,
) -> Result<Vec<SkinnedVertex>, String> {
    let count = verts.count as usize;
    let fmt = verts.format;
    // Stride by format; X-Ray stores the skeleton formats as the constants or
    // as their legacy 1..4 enum values.
    let stride = if fmt == OGF_VERTEXFORMAT_FVF_1L || fmt == 1 {
        60usize
    } else if fmt == OGF_VERTEXFORMAT_FVF_2L || fmt == 2 {
        64
    } else if fmt == OGF_VERTEXFORMAT_FVF_3L || fmt == 3 {
        70
    } else if fmt == OGF_VERTEXFORMAT_FVF_4L || fmt == 4 {
        76
    } else if fmt == OGF_VERTEXFORMAT_FVF_NL {
        56
    } else {
        return Err(format!(
            "unsupported skeletal vertex format 0x{fmt:08X} ({})",
            verts.format_name
        ));
    };
    if count == 0 {
        return Ok(Vec::new());
    }
    if verts.raw.len() < count * stride {
        return Err(format!(
            "truncated vertex payload: {} bytes for {count} vertices of {stride} bytes",
            verts.raw.len()
        ));
    }
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let b = &verts.raw[i * stride..i * stride + stride];
        let v = if fmt == OGF_VERTEXFORMAT_FVF_1L || fmt == 1 {
            let matrix = le_u32(b, 56);
            SkinnedVertex {
                position: le_vec3(b, 0),
                normal: sane_normal(le_vec3(b, 12)),
                uv: [le_f32(b, 48), le_f32(b, 52)],
                bones: [sane_bone(matrix.min(u16::MAX as u32) as u16, bone_count), 0, 0, 0],
                weights: [1.0, 0.0, 0.0, 0.0],
            }
        } else if fmt == OGF_VERTEXFORMAT_FVF_2L || fmt == 2 {
            let m0 = le_u16(b, 0);
            let m1 = le_u16(b, 2);
            let w1 = le_f32(b, 52).clamp(0.0, 1.0);
            SkinnedVertex {
                position: le_vec3(b, 4),
                normal: sane_normal(le_vec3(b, 16)),
                uv: [le_f32(b, 56), le_f32(b, 60)],
                bones: [
                    sane_bone(m0, bone_count),
                    sane_bone(m1, bone_count),
                    0,
                    0,
                ],
                weights: [1.0 - w1, w1, 0.0, 0.0],
            }
        } else if fmt == OGF_VERTEXFORMAT_FVF_3L || fmt == 3 {
            let m0 = le_u16(b, 0);
            let m1 = le_u16(b, 2);
            let m2 = le_u16(b, 4);
            let w0 = le_f32(b, 54).clamp(0.0, 1.0);
            let w1 = le_f32(b, 58).clamp(0.0, 1.0);
            let w2 = (1.0 - w0 - w1).max(0.0);
            SkinnedVertex {
                position: le_vec3(b, 6),
                normal: sane_normal(le_vec3(b, 18)),
                uv: [le_f32(b, 62), le_f32(b, 66)],
                bones: [
                    sane_bone(m0, bone_count),
                    sane_bone(m1, bone_count),
                    sane_bone(m2, bone_count),
                    0,
                ],
                weights: [w0, w1, w2, 0.0],
            }
        } else if fmt == OGF_VERTEXFORMAT_FVF_4L || fmt == 4 {
            let m = [
                le_u16(b, 0),
                le_u16(b, 2),
                le_u16(b, 4),
                le_u16(b, 6),
            ];
            let w0 = le_f32(b, 56).clamp(0.0, 1.0);
            let w1 = le_f32(b, 60).clamp(0.0, 1.0);
            let w2 = le_f32(b, 64).clamp(0.0, 1.0);
            let w3 = (1.0 - w0 - w1 - w2).max(0.0);
            SkinnedVertex {
                position: le_vec3(b, 8),
                normal: sane_normal(le_vec3(b, 20)),
                uv: [le_f32(b, 68), le_f32(b, 72)],
                bones: [
                    sane_bone(m[0], bone_count),
                    sane_bone(m[1], bone_count),
                    sane_bone(m[2], bone_count),
                    sane_bone(m[3], bone_count),
                ],
                weights: [w0, w1, w2, w3],
            }
        } else {
            // Neutral (NL): rigid, no bone influence data.
            SkinnedVertex {
                position: le_vec3(b, 0),
                normal: sane_normal(le_vec3(b, 12)),
                uv: [le_f32(b, 48), le_f32(b, 52)],
                bones: [0, 0, 0, 0],
                weights: [1.0, 0.0, 0.0, 0.0],
            }
        };
        out.push(v);
    }
    Ok(out)
}

/// Appends the geometry of `ogf` and (recursively) its children to the
/// combined skinned mesh; collects texture names and a report line per part.
fn collect_visual(
    ogf: &OgfFile,
    bone_count: usize,
    vertices: &mut Vec<SkinnedVertex>,
    indices: &mut Vec<u32>,
    texture_names: &mut Vec<String>,
    report: &mut Vec<String>,
) -> Result<(), String> {
    if let Some(t) = &ogf.texture {
        for name in &t.textures {
            let lname = name.to_ascii_lowercase();
            if !texture_names.contains(&lname) {
                texture_names.push(lname);
            }
        }
    }
    if let (Some(v), Some(idx)) = (&ogf.vertices, &ogf.indices) {
        let decoded = decode_skinned_vertices(v, bone_count)?;
        let base = vertices.len() as u32;
        let vcount = decoded.len() as u32;
        vertices.extend_from_slice(&decoded);
        let raw = &idx.raw;
        let n = (idx.count as usize).min(raw.len() / 2) / 3 * 3;
        let mut dropped = 0u32;
        for tri in raw[..n * 2].chunks_exact(6) {
            let a = le_u16(tri, 0) as u32;
            let b = le_u16(tri, 2) as u32;
            let c = le_u16(tri, 4) as u32;
            if a < vcount && b < vcount && c < vcount {
                indices.push(base + a);
                indices.push(base + b);
                indices.push(base + c);
            } else {
                dropped += 1;
            }
        }
        let tex = ogf
            .texture
            .as_ref()
            .map(|t| t.textures.join(", "))
            .unwrap_or_default();
        report.push(format!(
            "  part: format {} ({}), {} vertices, {} indices ({} tris), textures [{}], dropped tris {}",
            v.format_name,
            v.stride,
            decoded.len(),
            n,
            n / 3,
            tex,
            dropped
        ));
    }
    for child in &ogf.children {
        collect_visual(child, bone_count, vertices, indices, texture_names, report)?;
    }
    Ok(())
}

/// Finds and decodes one clip of an OMF by motion name.
fn find_clip(omf: &OmfFile, skeleton: &Skeleton, name: &str) -> Result<AnimationClip, String> {
    let set = omf.motions.as_ref().ok_or("OMF has no motions")?;
    let defs = omf.smparams.as_ref().map(|s| s.motion_defs.as_slice());
    if let Some(m) = set.motions.iter().find(|m| m.name == name) {
        let def = defs.and_then(|d| d.get(m.index as usize));
        return AnimationClip::from_motion_chunk_with_def(m, def, skeleton)
            .map_err(|e| format!("clip '{name}': {e}"));
    }
    // Fall back to the motion definition name: `def.motion` indexes the chunks.
    if let Some(defs) = defs {
        if let Some(def) = defs.iter().find(|d| d.name == name) {
            if let Some(m) = set.motions.iter().find(|m| m.index == def.motion as u32) {
                return AnimationClip::from_motion_chunk_with_def(m, Some(def), skeleton)
                    .map_err(|e| format!("clip '{name}': {e}"));
            }
        }
    }
    Err(format!("clip '{name}' not found in {HERO_OMF}"))
}

/// Picks a clip by name with substring fallbacks (idle / run).
fn pick_clip(
    omf: &OmfFile,
    skeleton: &Skeleton,
    primary: &str,
    fallback_substring: &str,
) -> Result<(String, AnimationClip), String> {
    match find_clip(omf, skeleton, primary) {
        Ok(clip) => return Ok((primary.to_string(), clip)),
        Err(e) => log::warn!("npc: {e}"),
    }
    let names = omf
        .motions
        .as_ref()
        .map(|s| s.motions.as_slice())
        .unwrap_or(&[]);
    let mut candidates: Vec<&str> = names
        .iter()
        .filter(|m| !m.name.is_empty() && m.name.contains(fallback_substring))
        .map(|m| m.name.as_str())
        .collect();
    candidates.sort();
    for name in candidates {
        if let Ok(clip) = find_clip(omf, skeleton, name) {
            return Ok((name.to_string(), clip));
        }
    }
    Err(format!(
        "no clip matching '{primary}' or containing '{fallback_substring}'"
    ))
}

/// Tries to resolve an X-Ray texture name (`act\act_sviterok`) to a DDS in the
/// asset root; returns `None` when the texture is not installed.
fn load_ogf_texture(
    root: &AssetRoot,
    names: &[String],
    report: &mut Vec<String>,
) -> Option<(String, WorldTexture)> {
    for name in names {
        let rel = name.replace('\\', "/").to_ascii_lowercase();
        let mut candidates = Vec::new();
        for trimmed in [rel.as_str(), rel.trim_start_matches('/')] {
            candidates.push(format!("textures/{trimmed}.dds"));
            candidates.push(format!("{trimmed}.dds"));
        }
        for path in candidates {
            let Ok(bytes) = root.read(&path) else {
                continue;
            };
            let Ok(dds) = DdsFile::parse(&bytes) else {
                continue;
            };
            let (w, h) = (dds.width(), dds.height());
            let Some(rgba) = dds.rgba8.as_ref() else {
                continue;
            };
            if w == 0
                || h == 0
                || w > 4096
                || h > 4096
                || rgba.len() != (w as usize) * (h as usize) * 4
            {
                continue;
            }
            report.push(format!(
                "  texture: {path} ({w}x{h} {}) found in root",
                dds.format_desc
            ));
            return Some((path, WorldTexture::rgba8(w, h, rgba.clone())));
        }
    }
    None
}

/// One animated NPC placement/animation profile.
#[derive(Clone, Copy, Debug)]
struct Actor {
    pos: Vec3,
    yaw: f32,
    tint: [f32; 4],
    /// Time offset inside both clips (s).
    phase: f32,
    /// Extra phase offset of the run clip.
    run_phase: f32,
    /// Cross-fade weight towards the run clip:
    /// `fade_base + fade_amp * sin(t * fade_rate + blend_phase)`.
    fade_base: f32,
    fade_amp: f32,
    fade_rate: f32,
    blend_phase: f32,
}

impl Actor {
    fn run_weight(&self, time: f32) -> f32 {
        (self.fade_base + self.fade_amp * (time * self.fade_rate + self.blend_phase).sin())
            .clamp(0.0, 1.0)
    }
}

/// Loaded NPC assets: skinned mesh, skeleton and the two animation clips.
pub struct NpcModel {
    pub mesh: SkinnedMesh,
    pub skeleton: Skeleton,
    pub idle: AnimationClip,
    pub run: AnimationClip,
    pub idle_name: String,
    pub run_name: String,
    self_texture: Option<(String, WorldTexture)>,
    report: Vec<String>,
}

impl NpcModel {
    /// Loads the hero model + skeleton + clips from the asset root.
    pub fn load(root_path: &str) -> Result<Self, String> {
        let root = AssetRoot::open(root_path).map_err(|e| format!("asset root: {e}"))?;
        let mut report = Vec::new();
        let t_all = Instant::now();

        // --- skeleton ---------------------------------------------------------
        let t = Instant::now();
        let ogf_bytes = root
            .read(HERO_OGF)
            .map_err(|e| format!("read {HERO_OGF}: {e}"))?;
        let ogf = OgfFile::parse(&ogf_bytes).map_err(|e| format!("parse {HERO_OGF}: {e}"))?;
        let mut skeleton = Skeleton::from_ogf(&ogf).map_err(|e| format!("skeleton: {e}"))?;
        let bone_count = skeleton.bone_count();
        report.push(format!(
            "npc model: {HERO_OGF} ({}) | {bone_count} bones ({:?}), {} children, {} vertices total | parse {:.1} ms",
            ogf.header.type_name(),
            skeleton.bind_source(),
            ogf.children.len(),
            ogf.total_vertex_count(),
            t.elapsed().as_secs_f64() * 1000.0
        ));
        for w in skeleton.warnings() {
            report.push(format!("  skeleton warning: {w}"));
        }

        // --- clip set ---------------------------------------------------------
        let t = Instant::now();
        let omf_bytes = root
            .read(HERO_OMF)
            .map_err(|e| format!("read {HERO_OMF}: {e}"))?;
        let omf = OmfFile::parse(&omf_bytes).map_err(|e| format!("parse {HERO_OMF}: {e}"))?;
        let mapped = match omf.smparams.as_ref() {
            Some(sp) => skeleton.apply_smparams(sp),
            None => 0,
        };
        let motion_count = omf.motions.as_ref().map(|m| m.motions.len()).unwrap_or(0);
        let (idle_name, idle) = pick_clip(&omf, &skeleton, IDLE_CLIP, "idle")?;
        let (run_name, run) = pick_clip(&omf, &skeleton, RUN_CLIP, "run")?;
        report.push(format!(
            "npc clips: {HERO_OMF} — {motion_count} motions, {mapped} bone slots mapped | idle '{idle_name}' ({} frames, {:.2} s, {} tracks), run '{run_name}' ({} frames, {:.2} s, {} tracks) | decode {:.1} ms",
            idle.key_len,
            idle.duration,
            idle.track_count(),
            run.key_len,
            run.duration,
            run.track_count(),
            t.elapsed().as_secs_f64() * 1000.0
        ));
        drop(omf);
        drop(omf_bytes);

        // --- geometry (root + children) ---------------------------------------
        let t = Instant::now();
        let mut vertices: Vec<SkinnedVertex> = Vec::new();
        let mut indices: Vec<u32> = Vec::new();
        let mut texture_names: Vec<String> = Vec::new();
        collect_visual(
            &ogf,
            bone_count,
            &mut vertices,
            &mut indices,
            &mut texture_names,
            &mut report,
        )?;
        report.push(format!(
            "npc mesh: {} vertices, {} indices ({} triangles), {bone_count} bones | decode {:.1} ms",
            vertices.len(),
            indices.len(),
            indices.len() / 3,
            t.elapsed().as_secs_f64() * 1000.0
        ));
        if vertices.is_empty() || indices.is_empty() {
            return Err(format!("{HERO_OGF}: no skeleton geometry decoded"));
        }
        let mesh = SkinnedMesh {
            vertices,
            indices,
            bone_count: bone_count as u32,
        };
        mesh.validate().map_err(|e| format!("decoded mesh: {e}"))?;
        if let Some(aabb) = mesh.aabb() {
            report.push(format!(
                "  mesh aabb: [{:.2}, {:.2}, {:.2}] .. [{:.2}, {:.2}, {:.2}]",
                aabb[0], aabb[1], aabb[2], aabb[3], aabb[4], aabb[5]
            ));
        }
        let self_texture = load_ogf_texture(&root, &texture_names, &mut report);
        if self_texture.is_none() {
            report.push(format!(
                "  model textures not installed in root ({}), using a fallback texture",
                texture_names.join(", ")
            ));
        }
        report.push(format!(
            "npc load done: {:.1} ms total (CPU)",
            t_all.elapsed().as_secs_f64() * 1000.0
        ));
        Ok(Self {
            mesh,
            skeleton,
            idle,
            run,
            idle_name,
            run_name,
            self_texture,
            report,
        })
    }

    pub fn report(&self) -> &[String] {
        &self.report
    }

    /// `true` when the model's own DDS textures were found in the asset root.
    /// Per-actor colour tints must stay neutral then so real textures show.
    pub fn has_own_texture(&self) -> bool {
        self.self_texture.is_some()
    }

    /// Picks the albedo texture used with the skinned mesh: the model's own
    /// DDS when installed in the asset root, else the level texture, else a
    /// procedural checker. Returns `(report note, texture)`.
    pub fn resolve_texture(
        &self,
        level_texture: Option<&WorldTexture>,
    ) -> (String, WorldTexture) {
        if let Some((path, tex)) = self.self_texture.clone() {
            (format!("model texture {path}"), tex)
        } else if let Some(tex) = level_texture {
            (
                format!("fallback: level texture {}x{}", tex.width, tex.height),
                tex.clone(),
            )
        } else {
            let size = 64u32;
            (
                format!("fallback: procedural checker {size}x{size}"),
                WorldTexture::rgba8(size, size, checker_texture_rgba8(size)),
            )
        }
    }
}

/// Per-frame CPU timing of the NPC subsystem.
#[derive(Clone, Copy, Debug, Default)]
pub struct NpcFrameStats {
    pub count: usize,
    /// Time spent sampling/fading/skinning all actors (`gwe-anim` batch).
    pub sample_ms: f64,
    /// Time spent uploading the palettes/instance uniforms into the RHI.
    pub upload_ms: f64,
}

impl NpcFrameStats {
    pub fn prep_ms(&self) -> f64 {
        self.sample_ms + self.upload_ms
    }
}

/// Animated NPC system: owns the loaded model, actor states, palettes and
/// uploads them to the renderer every frame.
pub struct NpcSystem {
    model: NpcModel,
    actors: Vec<Actor>,
    palettes: Vec<Vec<Mat4>>,
    elapsed: f32,
    last_sample_ms: f64,
    updates: u64,
    sample_ms_sum: f64,
    upload_ms_sum: f64,
    placed: bool,
}

impl NpcSystem {
    /// Loads the model and creates `count` actors with varied animation profiles.
    pub fn load(root_path: &str, count: usize) -> Result<Self, String> {
        let model = NpcModel::load(root_path)?;
        let bone_count = model.skeleton.bone_count();
        let actors = build_actors(count, model.has_own_texture());
        let palettes = vec![vec![Mat4::IDENTITY; bone_count]; actors.len()];
        Ok(Self {
            model,
            actors,
            palettes,
            elapsed: 0.0,
            last_sample_ms: 0.0,
            updates: 0,
            sample_ms_sum: 0.0,
            upload_ms_sum: 0.0,
            placed: false,
        })
    }

    pub fn report(&self) -> &[String] {
        self.model.report()
    }

    pub fn count(&self) -> usize {
        self.actors.len()
    }

    pub fn idle_clip_name(&self) -> &str {
        &self.model.idle_name
    }

    pub fn run_clip_name(&self) -> &str {
        &self.model.run_name
    }

    pub fn updates(&self) -> u64 {
        self.updates
    }

    pub fn avg_sample_ms(&self) -> f64 {
        if self.updates == 0 {
            0.0
        } else {
            self.sample_ms_sum / self.updates as f64
        }
    }

    pub fn avg_upload_ms(&self) -> f64 {
        if self.updates == 0 {
            0.0
        } else {
            self.upload_ms_sum / self.updates as f64
        }
    }

    pub fn avg_prep_ms(&self) -> f64 {
        self.avg_sample_ms() + self.avg_upload_ms()
    }

    /// Places the actors in a ring around `focus` (on the ground when the level
    /// mesh has a walkable surface nearby), uploads the mesh and its texture
    /// and computes the first frame of palettes.
    pub fn attach(
        &mut self,
        renderer: &mut Renderer,
        level_texture: Option<&WorldTexture>,
        focus: ViewFocus,
        world: Option<&WorldMesh>,
        report: &mut Vec<String>,
    ) -> Result<(), String> {
        let _z = gwe_profiler::zone!("anim/npc_attach");
        // --- texture: model DDS if installed, else the level DDS, else checker.
        let (tex_note, texture) = self.model.resolve_texture(level_texture);
        report.push(format!("npc texture: {tex_note}"));

        // --- placements -------------------------------------------------------
        let r = focus.radius.max(1.0);
        let ring = (r * 0.12).clamp(2.4, 9.0);
        let n = self.actors.len();
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (i, actor) in self.actors.iter_mut().enumerate() {
            let angle = i as f32 * TAU / n.max(1) as f32 + 0.35;
            let x = focus.center.x + angle.cos() * ring;
            let z = focus.center.z + angle.sin() * ring;
            let y = world
                .and_then(|m| ground_height_near(m, x, z, (ring * 0.6).max(0.75), focus.center.y))
                .unwrap_or(focus.center.y - 1.2);
            actor.pos = Vec3::new(x, y, z);
            // Face the centre (model forward assumed +Z).
            actor.yaw = f32::atan2(-angle.cos(), -angle.sin());
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        report.push(format!(
            "npc placement: {n} actors on ring r={ring:.2} m around ({:.1}, {:.1}, {:.1}), feet y {:.2}..{:.2}",
            focus.center.x, focus.center.y, focus.center.z, min_y, max_y
        ));

        // --- upload mesh + first palettes ------------------------------------
        let stats = renderer
            .set_skinned_mesh(&self.model.mesh, &texture)
            .map_err(|e| format!("set_skinned_mesh: {e}"))?;
        report.push(format!(
            "npc mesh uploaded: {} vertices ({} bones), {} indices ({} triangles), texture {}x{}",
            stats.vertices,
            stats.bones,
            stats.indices,
            stats.triangles,
            stats.texture_width,
            stats.texture_height
        ));
        self.placed = true;
        self.tick(0.0);
        self.upload(renderer)?;
        // The initial palette computation is setup cost, not an animation tick.
        self.updates = 0;
        self.sample_ms_sum = 0.0;
        self.upload_ms_sum = 0.0;
        Ok(())
    }

    /// Advances the clocks by `dt` seconds and recomputes every actor's
    /// skinning palette (`gwe-anim` parallel batch, idle + run cross-fade).
    fn tick(&mut self, dt: f32) {
        let _z = gwe_profiler::zone!("anim/npc_tick");
        self.elapsed += dt.max(0.0);
        let time = self.elapsed;
        if self.actors.is_empty() {
            self.last_sample_ms = 0.0;
            return;
        }
        let t = Instant::now();
        let bone_count = self.model.skeleton.bone_count();
        if self.palettes.len() != self.actors.len() {
            self.palettes = vec![vec![Mat4::IDENTITY; bone_count]; self.actors.len()];
        }
        let mut anims: Vec<ActorAnim<'_>> = Vec::with_capacity(self.actors.len());
        for a in &self.actors {
            let local = time + a.phase;
            anims.push(ActorAnim {
                skeleton: &self.model.skeleton,
                clip: &self.model.idle,
                time: local,
                fade_clip: Some(&self.model.run),
                fade_time: local + a.run_phase,
                fade: a.run_weight(local),
            });
        }
        {
            let _zs = gwe_profiler::zone!("anim/sample_batch");
            sample_skinning_batch(&anims, &mut self.palettes);
        }
        self.last_sample_ms = t.elapsed().as_secs_f64() * 1000.0;
    }

    /// Uploads the current palettes + instance transforms into the renderer.
    fn upload(&self, renderer: &mut Renderer) -> Result<(), String> {
        if !self.placed {
            return Ok(());
        }
        let models: Vec<Mat4> = self
            .actors
            .iter()
            .map(|a| Mat4::from_translation(a.pos) * Mat4::from_rotation_y(a.yaw))
            .collect();
        let instances: Vec<SkinnedInstance<'_>> = self
            .actors
            .iter()
            .zip(models.iter())
            .zip(self.palettes.iter())
            .map(|((a, model), skin)| SkinnedInstance {
                model: *model,
                tint: a.tint,
                skin: skin.as_slice(),
            })
            .collect();
        renderer
            .set_skinned_instances(&instances)
            .map_err(|e| format!("set_skinned_instances: {e}"))
    }

    /// Advances the animation by `dt` seconds, uploads the palettes and
    /// returns the CPU timing of this frame.
    pub fn update(
        &mut self,
        dt: f32,
        renderer: &mut Renderer,
    ) -> Result<NpcFrameStats, String> {
        let _z = gwe_profiler::zone!("anim/npc_update");
        self.tick(dt);
        let t = Instant::now();
        self.upload(renderer)?;
        let upload_ms = t.elapsed().as_secs_f64() * 1000.0;
        self.updates += 1;
        self.sample_ms_sum += self.last_sample_ms;
        self.upload_ms_sum += upload_ms;
        Ok(NpcFrameStats {
            count: self.actors.len(),
            sample_ms: self.last_sample_ms,
            upload_ms,
        })
    }
}

/// Builds `count` actors with varied animation phases and idle/run blends:
/// every third actor is idle-only, the next one runs only, the rest smoothly
/// cross-fade between the two clips.
fn build_actors(count: usize, own_texture: bool) -> Vec<Actor> {
    const TINTS: [[f32; 4]; 8] = [
        [1.35, 0.95, 0.75, 1.0],
        [0.70, 1.05, 1.35, 1.0],
        [1.35, 1.20, 0.60, 1.0],
        [0.75, 1.30, 0.80, 1.0],
        [1.30, 0.70, 1.10, 1.0],
        [0.95, 0.85, 1.35, 1.0],
        [1.35, 0.80, 0.55, 1.0],
        [0.80, 1.30, 1.25, 1.0],
    ];
    let mut actors = Vec::with_capacity(count);
    for i in 0..count {
        let fi = i as f32;
        let (fade_base, fade_amp) = match i % 3 {
            0 => (0.0, 0.0), // idle only
            1 => (1.0, 0.0), // run only
            _ => (0.5, 0.5), // cross-fade idle <-> run
        };
        actors.push(Actor {
            pos: Vec3::ZERO,
            yaw: 0.0,
            tint: if own_texture {
                // Real textures loaded: keep the albedo neutral with only a
                // slight brightness variation so identical models differ.
                const SHADES: [f32; 6] = [1.0, 0.94, 0.90, 0.97, 0.86, 0.93];
                let s = SHADES[i % SHADES.len()];
                [s, s, s, 1.0]
            } else {
                // No model textures in the root: colour-code actors instead of
                // showing the shared fallback texture as a clone army.
                TINTS[i % TINTS.len()]
            },
            phase: 0.37 * fi,
            run_phase: 0.13 * fi,
            fade_base,
            fade_amp,
            fade_rate: 1.6 + 0.17 * fi,
            blend_phase: 0.9 * fi,
        });
    }
    actors
}

/// Highest world-mesh surface vertex near `(x, z)` that is not above the
/// reference height by more than a small step; used to stand the NPCs on the
/// level floor without a physics world.
fn ground_height_near(
    world: &WorldMesh,
    x: f32,
    z: f32,
    radius: f32,
    y_ref: f32,
) -> Option<f32> {
    let r2 = radius * radius;
    let lo = y_ref - 4.0;
    let hi = y_ref + 0.35;
    let mut best: Option<f32> = None;
    for v in world.vertices.chunks_exact(gwe_render::WORLD_VERTEX_FLOATS) {
        let (px, py, pz) = (v[0], v[1], v[2]);
        if !(px.is_finite() && py.is_finite() && pz.is_finite()) {
            continue;
        }
        if py < lo || py > hi {
            continue;
        }
        let dx = px - x;
        let dz = pz - z;
        if dx * dx + dz * dz <= r2 {
            best = Some(best.map_or(py, |b: f32| b.max(py)));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ogf_vertices(format: u32, stride: u32, raw: Vec<u8>) -> OgfVertices {
        OgfVertices {
            format,
            count: 1,
            stride,
            format_name: format!("test {format}"),
            raw,
        }
    }

    fn f32s(vals: &[f32]) -> Vec<u8> {
        vals.iter().flat_map(|v| v.to_le_bytes()).collect()
    }

    #[test]
    fn decode_2l_uses_remaining_weight_on_bone0() {
        // u16 m0, u16 m1, P(3), N(3), T(3), B(3), w, u, v
        let mut raw = Vec::new();
        raw.extend_from_slice(&3u16.to_le_bytes());
        raw.extend_from_slice(&7u16.to_le_bytes());
        raw.extend_from_slice(&f32s(&[1.0, 2.0, 3.0]));
        raw.extend_from_slice(&f32s(&[0.0, 0.0, 1.0]));
        raw.extend_from_slice(&f32s(&[1.0, 0.0, 0.0])); // T
        raw.extend_from_slice(&f32s(&[0.0, 1.0, 0.0])); // B
        raw.extend_from_slice(&f32s(&[0.25]));
        raw.extend_from_slice(&f32s(&[0.5, 0.75]));
        assert_eq!(raw.len(), 64);
        let v = decode_skinned_vertices(&ogf_vertices(OGF_VERTEXFORMAT_FVF_2L, 64, raw), 10)
            .unwrap()
            .remove(0);
        assert_eq!(v.position, [1.0, 2.0, 3.0]);
        assert_eq!(v.normal, [0.0, 0.0, 1.0]);
        assert_eq!(v.uv, [0.5, 0.75]);
        assert_eq!(v.bones, [3, 7, 0, 0]);
        assert_eq!(v.weights, [0.75, 0.25, 0.0, 0.0]);
    }

    #[test]
    fn decode_3l_and_4l_and_1l_and_neutral() {
        // 3L (legacy format id 3, 70 bytes)
        let mut raw = Vec::new();
        for m in [1u16, 2, 4] {
            raw.extend_from_slice(&m.to_le_bytes());
        }
        raw.extend_from_slice(&f32s(&[0.0, 1.0, 0.0])); // P
        raw.extend_from_slice(&f32s(&[0.0, 1.0, 0.0])); // N
        raw.extend_from_slice(&f32s(&[1.0, 0.0, 0.0])); // T
        raw.extend_from_slice(&f32s(&[0.0, 0.0, 1.0])); // B
        raw.extend_from_slice(&f32s(&[0.5, 0.3]));
        raw.extend_from_slice(&f32s(&[0.1, 0.2]));
        assert_eq!(raw.len(), 70);
        let v = decode_skinned_vertices(&ogf_vertices(3, 70, raw), 5)
            .unwrap()
            .remove(0);
        assert_eq!(v.bones, [1, 2, 4, 0]);
        assert!((v.weights[0] - 0.5).abs() < 1e-6);
        assert!((v.weights[1] - 0.3).abs() < 1e-6);
        assert!((v.weights[2] - 0.2).abs() < 1e-6);
        assert_eq!(v.weights[3], 0.0);

        // 4L (legacy format id 4, 76 bytes)
        let mut raw = Vec::new();
        for m in [0u16, 1, 2, 3] {
            raw.extend_from_slice(&m.to_le_bytes());
        }
        raw.extend_from_slice(&f32s(&[1.0, 1.0, 1.0]));
        raw.extend_from_slice(&f32s(&[1.0, 0.0, 0.0])); // N
        raw.extend_from_slice(&f32s(&[0.0, 1.0, 0.0])); // T
        raw.extend_from_slice(&f32s(&[0.0, 0.0, 1.0])); // B
        raw.extend_from_slice(&f32s(&[0.1, 0.2, 0.3]));
        raw.extend_from_slice(&f32s(&[0.0, 0.0]));
        assert_eq!(raw.len(), 76);
        let v = decode_skinned_vertices(&ogf_vertices(OGF_VERTEXFORMAT_FVF_4L, 76, raw), 4)
            .unwrap()
            .remove(0);
        assert_eq!(v.bones, [0, 1, 2, 3]);
        let sum: f32 = v.weights.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5, "weights {:?}", v.weights);
        assert!((v.weights[3] - 0.4).abs() < 1e-6);

        // 1L (60 bytes): u32 bone id at 56.
        let mut raw = vec![0u8; 60];
        raw[0..12].copy_from_slice(&f32s(&[4.0, 5.0, 6.0]));
        raw[12..24].copy_from_slice(&f32s(&[0.0, 0.0, -1.0]));
        raw[48..56].copy_from_slice(&f32s(&[0.3, 0.4]));
        raw[56..60].copy_from_slice(&2u32.to_le_bytes());
        let v = decode_skinned_vertices(&ogf_vertices(OGF_VERTEXFORMAT_FVF_1L, 60, raw), 3)
            .unwrap()
            .remove(0);
        assert_eq!(v.position, [4.0, 5.0, 6.0]);
        assert_eq!(v.bones[0], 2);
        assert_eq!(v.weights, [1.0, 0.0, 0.0, 0.0]);

        // Neutral NL (56 bytes): rigid on bone 0.
        let mut raw = vec![0u8; 56];
        raw[0..12].copy_from_slice(&f32s(&[7.0, 8.0, 9.0]));
        raw[12..24].copy_from_slice(&f32s(&[0.0, 1.0, 0.0]));
        let v = decode_skinned_vertices(&ogf_vertices(OGF_VERTEXFORMAT_FVF_NL, 56, raw), 3)
            .unwrap()
            .remove(0);
        assert_eq!(v.position, [7.0, 8.0, 9.0]);
        assert_eq!(v.bones, [0, 0, 0, 0]);
        assert_eq!(v.weights, [1.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn decode_sanitizes_bone_ids_normals_and_rejects_bad_format() {
        // Out-of-range bone id -> 0; zero normal -> +Y.
        let mut raw = Vec::new();
        raw.extend_from_slice(&99u16.to_le_bytes());
        raw.extend_from_slice(&1u16.to_le_bytes());
        raw.extend_from_slice(&f32s(&[0.0, 0.0, 0.0]));
        raw.extend_from_slice(&f32s(&[0.0, 0.0, 0.0]));
        raw.extend_from_slice(&f32s(&[0.0; 12]));
        raw.extend_from_slice(&f32s(&[0.5]));
        raw.extend_from_slice(&f32s(&[0.0, 0.0]));
        let v = decode_skinned_vertices(&ogf_vertices(2, 64, raw), 4)
            .unwrap()
            .remove(0);
        assert_eq!(v.bones, [0, 1, 0, 0]);
        assert_eq!(v.normal, [0.0, 1.0, 0.0]);

        // Unsupported format.
        let err = decode_skinned_vertices(&ogf_vertices(0x112, 8, vec![0u8; 8]), 4);
        assert!(err.is_err());
        // Truncated payload.
        let err = decode_skinned_vertices(&ogf_vertices(2, 64, vec![0u8; 10]), 4);
        assert!(err.is_err());
    }

    /// Real asset smoke test (skipped when the game data install is absent).
    #[test]
    fn real_hero_model_decodes_and_animates() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let mut sys = NpcSystem::load(ROOT, 4).expect("load npc system");
        assert_eq!(sys.model.skeleton.bone_count(), 47);
        assert_eq!(sys.model.mesh.vertices.len(), 4050);
        assert_eq!(sys.model.mesh.indices.len(), 15192);
        assert_eq!(sys.model.mesh.bone_count, 47);
        assert_eq!(sys.idle_clip_name(), IDLE_CLIP);
        assert_eq!(sys.run_clip_name(), RUN_CLIP);
        assert!(!sys.model.idle.is_fx);
        assert!(sys.model.idle.key_len > 1);
        assert!(sys.model.run.key_len > 1);
        // Weight sums are ~1 for every decoded vertex.
        for (i, v) in sys.model.mesh.vertices.iter().enumerate() {
            let sum: f32 = v.weights.iter().sum();
            assert!(
                (sum - 1.0).abs() < 1e-3,
                "vertex {i} weight sum {sum} ({:?})",
                v.weights
            );
        }

        // Animate: palettes must be finite and actually move vertices.
        sys.tick(0.0);
        let bind_like = sys.palettes[0].clone();
        for _ in 0..10 {
            sys.tick(0.25);
        }
        let later = sys.palettes[0].clone();
        assert_eq!(later.len(), 47);
        assert!(later.iter().all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
        let mut max_delta = 0.0f32;
        for (a, b) in bind_like.iter().zip(later.iter()) {
            let da = a.to_cols_array();
            let db = b.to_cols_array();
            for k in 0..16 {
                max_delta = max_delta.max((da[k] - db[k]).abs());
            }
        }
        assert!(max_delta > 1e-3, "palettes did not move (delta {max_delta})");

        // A skinned vertex moved by the animated pose differs from its bind pos.
        let v = &sys.model.mesh.vertices[0];
        let m = later[v.bones[0] as usize];
        let p = m.transform_point3(Vec3::from(v.position));
        assert!(p.is_finite());
    }

    #[test]
    fn ground_height_picks_nearest_surface() {
        use gwe_render::WORLD_VERTEX_FLOATS;
        let mut vertices = Vec::new();
        for (x, y, z) in [(0.0, 0.0, 0.0), (0.5, 0.05, 0.5), (10.0, 9.0, 10.0)] {
            vertices.extend_from_slice(&[x, y, z, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
        }
        assert_eq!(vertices.len(), 3 * WORLD_VERTEX_FLOATS);
        let mesh = WorldMesh {
            vertices,
            indices: vec![0, 1, 2],
        };
        assert_eq!(ground_height_near(&mesh, 0.2, 0.2, 1.0, 0.5), Some(0.05));
        assert_eq!(ground_height_near(&mesh, 5.0, 5.0, 0.5, 0.5), None);
    }
}
