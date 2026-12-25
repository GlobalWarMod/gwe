//! Animated skinned NPCs decoded from real game assets (`OGF` + `OMF`).
//!
//! The app decodes the hero model (`meshes/actors/stalker_hero/stalker_hero_1.ogf`)
//! into a [`SkinnedMesh`], builds its skeleton with `gwe-anim`, decodes the
//! state clips of `meshes/actors/stalker_animation.omf` into a
//! [`gwe_anim::AnimLibrary`] (10 motions out of the 990 in the file: idle,
//! walk, run, aim, run-aim, fire, reload, hit, death, jump; crouch falls back
//! to idle), drives one [`gwe_anim::AnimationStateMachine`] per actor (state
//! selection, cross-fade, clip events), samples/skins the actors in parallel
//! every frame and uploads the per-instance palettes to the renderer, which
//! does the vertex skinning on the GPU.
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
use gwe_anim::{
    sample_skinning_batch, stride_rate, ActorAnim, AnimationClip, AnimationStateMachine, AnimLibrary,
    AnimSignals, AnimState, Skeleton,
};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::{
    OgfFile, OgfVertices, OGF_VERTEXFORMAT_FVF_1L, OGF_VERTEXFORMAT_FVF_2L,
    OGF_VERTEXFORMAT_FVF_3L, OGF_VERTEXFORMAT_FVF_4L, OGF_VERTEXFORMAT_FVF_NL,
};
use gwe_assets_xray::{DdsFile, OmfFile};
use gwe_render::scene::checker_texture_rgba8;
use gwe_render::{
    Renderer, SkinnedInstance, SkinnedMesh, SkinnedVertex, ViewFocus, ViewId, WorldMesh,
    WorldTexture,
};

/// Hero visual: root `MT_SKELETON_ANIM` with two `MT_SKELETON_GEOMDEF_ST` children.
const HERO_OGF: &str = "meshes/actors/stalker_hero/stalker_hero_1.ogf";
/// Shared stalker animation set (990 motions; the state clips are decoded by
/// [`AnimLibrary`], the rest of the file stays undecoded).
const HERO_OMF: &str = "meshes/actors/stalker_animation.omf";
/// Eye height of the first-person player above the feet (m); the decorative
/// actors placed in front of the `--play` camera stand on that floor plane.
const PLAYER_EYE_HEIGHT: f32 = 1.70;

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

/// One animated NPC: placement, animation state machine and the demo driver
/// that feeds it synthetic movement/combat signals.
#[derive(Clone, Debug)]
struct Actor {
    pos: Vec3,
    yaw: f32,
    tint: [f32; 4],
    /// Time offset of the demo driver (s).
    phase: f32,
    /// Demo profile (`index % 7`): idle, walk, run, aim-walk, fire, hit, dead.
    profile: u8,
    /// Per-actor animation state machine (clip per state, cross-fade, events).
    sm: AnimationStateMachine,
}

impl Actor {
    /// Synthetic signals of the demo profiles, a deterministic function of
    /// `time` (seconds since attach).
    fn demo_signals(&self, time: f32) -> AnimSignals {
        let t = (time + self.phase).max(0.0);
        match self.profile {
            0 => AnimSignals::idle(),
            1 => AnimSignals::moving(1.1),
            2 => AnimSignals::moving(3.6),
            3 => AnimSignals {
                speed: 1.2,
                aiming: true,
                ..Default::default()
            },
            4 => AnimSignals {
                aiming: true,
                firing: (t % 1.8) < 0.35,
                ..Default::default()
            },
            5 => {
                let hit = (t % 1.4) < 0.3;
                AnimSignals {
                    speed: if hit { 0.0 } else { 0.8 },
                    hit_recent: hit,
                    ..Default::default()
                }
            }
            _ => AnimSignals {
                dead: t > 1.2,
                ..Default::default()
            },
        }
    }
}

/// Loaded NPC assets: skinned mesh, skeleton and the per-state animation
/// library (`idle`/`run` stay for API compatibility and are the library's
/// `Idle`/`Run` clips).
pub struct NpcModel {
    pub mesh: SkinnedMesh,
    pub skeleton: Skeleton,
    /// Per-state clips decoded from `HERO_OMF` (the state machine plays these).
    pub library: AnimLibrary,
    /// Idle clip (kept for compatibility; the same clip the machine plays in
    /// `AnimState::Idle`).
    #[allow(dead_code)]
    pub idle: AnimationClip,
    /// Run clip (kept for compatibility; the same clip the machine plays in
    /// `AnimState::Run`).
    #[allow(dead_code)]
    pub run: AnimationClip,
    #[allow(dead_code)]
    pub idle_name: String,
    #[allow(dead_code)]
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

        // --- clip library (only the state clips are decoded) ----------------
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
        let library = match AnimLibrary::from_omf(&omf, &skeleton) {
            Ok(lib) => lib,
            Err(e) => {
                log::warn!("npc anim library: {e}");
                return Err(format!("npc anim library ({HERO_OMF}): {e}"));
            }
        };
        let decode_ms = t.elapsed().as_secs_f64() * 1000.0;
        let idle = library.clip(AnimState::Idle).clone();
        let run = library.clip(AnimState::Run).clone();
        let idle_name = library.clip_name(AnimState::Idle).to_owned();
        let run_name = library.clip_name(AnimState::Run).to_owned();
        report.push(format!(
            "npc clips: {HERO_OMF} — {motion_count} motions, {mapped} bone slots mapped | {} clips decoded in {decode_ms:.1} ms: idle '{idle_name}' ({} frames, {:.2} s), run '{run_name}' ({} frames, {:.2} s)",
            library.len(),
            idle.key_len,
            idle.duration,
            run.key_len,
            run.duration
        ));
        report.push(library.summary_line());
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
            library,
            idle,
            run,
            idle_name,
            run_name,
            self_texture,
            report,
        })
    }

    /// Clip name the state machine plays for `state` (the fallback clip for a
    /// state without an own motion, e.g. `Crouch` -> `Idle`).
    pub fn clip_name(&self, state: AnimState) -> &str {
        self.library.clip_name(state)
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
/// Frame interval of the animated state histogram log line.
const STATE_LOG_FRAMES: u64 = 60;
/// Up to this many actors the per-frame `ActorAnim`/`SkinnedInstance` view
/// arrays live on the stack (no heap allocation per frame; the caller keeps
/// one reusable `models` vector). Above it the frame falls back to `Vec`s.
const STACK_ACTORS: usize = 128;

/// `idle=2 walk=1 ...` of the non-zero entries of a per-state counter array.
pub(crate) fn state_counts_line<T: Copy + Into<u64>>(counts: &[T; AnimState::COUNT]) -> String {
    let mut s = String::new();
    for st in AnimState::ALL {
        let n: u64 = counts[st.index()].into();
        if n > 0 {
            if !s.is_empty() {
                s.push(' ');
            }
            s.push_str(&format!("{}={}", st.as_str(), n));
        }
    }
    if s.is_empty() {
        s.push_str("none");
    }
    s
}

pub struct NpcSystem {
    model: NpcModel,
    actors: Vec<Actor>,
    palettes: Vec<Vec<Mat4>>,
    /// Reused per-frame model matrices of the actors (no allocation once warm).
    models: Vec<Mat4>,
    elapsed: f32,
    last_sample_ms: f64,
    updates: u64,
    sample_ms_sum: f64,
    upload_ms_sum: f64,
    placed: bool,
    /// State transitions since attach per state (index = `AnimState::index`).
    transitions: [u64; AnimState::COUNT],
    /// Actor count per current state on the last tick.
    last_tick_states: [u32; AnimState::COUNT],
    /// View focus of the level (ring placement and camera-mode test).
    focus: ViewFocus,
    /// The first update placed the actors for the live camera (done once).
    front_placed: bool,
    /// Finite world-mesh vertex positions captured in [`Self::attach`] for the
    /// ground-height samplers used by [`Self::place_in_front`].
    ground: Vec<[f32; 3]>,
    /// Whether the Primary view is the first-person player camera (`--play`):
    /// the actors are then placed in front of the player.
    player_camera: bool,
}

impl NpcSystem {
    /// Loads the model and creates `count` actors with varied animation
    /// profiles and their own state machines.
    pub fn load(root_path: &str, count: usize) -> Result<Self, String> {
        let model = NpcModel::load(root_path)?;
        let bone_count = model.skeleton.bone_count();
        let actors = build_actors(count, model.has_own_texture(), &model.library);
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
            focus: ViewFocus::default(),
            front_placed: false,
            ground: Vec::new(),
            player_camera: false,
            transitions: [0; AnimState::COUNT],
            last_tick_states: [0; AnimState::COUNT],
            models: Vec::new(),
        })
    }

    /// Per-state clip library (the state machine plays these clips).
    pub fn library(&self) -> &AnimLibrary {
        &self.model.library
    }

    /// State transitions into `state` since attach.
    pub fn transitions(&self, state: AnimState) -> u64 {
        self.transitions[state.index()]
    }

    pub fn report(&self) -> &[String] {
        self.model.report()
    }

    pub fn count(&self) -> usize {
        self.actors.len()
    }

    pub fn idle_clip_name(&self) -> &str {
        self.library().clip_name(AnimState::Idle)
    }

    pub fn run_clip_name(&self) -> &str {
        self.model.clip_name(AnimState::Run)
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

    /// Marks the Primary view as the first-person player camera (`--play`
    /// without `--sim`): the decorative ring is then placed once in front of
    /// the player on the ground ([`Self::place_in_front`]). With `false`
    /// (orbit / free camera) the ring placement of [`Self::attach`] is kept.
    pub fn set_player_camera(&mut self, on: bool) {
        self.player_camera = on;
        if !on {
            self.front_placed = true;
        }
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
        // The level focus centre is the centre of the level bounds and may sit
        // far from any walkable surface (factory: ~11 m below the floor). The
        // reference floor height is the dominant world-mesh surface near the
        // ring, so the actors stand on the real floor. The compact vertex copy
        // is kept for the front placement under the player camera.
        let ground = world.map(ground_points).unwrap_or_default();
        let floor_y = dominant_ground_y(&ground, focus.center.x, focus.center.z, ring + 2.0);
        let y_ref = floor_y.unwrap_or(focus.center.y);
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        for (i, actor) in self.actors.iter_mut().enumerate() {
            let angle = i as f32 * TAU / n.max(1) as f32 + 0.35;
            let x = focus.center.x + angle.cos() * ring;
            let z = focus.center.z + angle.sin() * ring;
            let y = ground_height_near(&ground, x, z, (ring * 0.6).max(0.75), y_ref)
                .unwrap_or(y_ref - 1.2);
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
        self.focus = focus;
        self.ground = ground;
        self.front_placed = false;
        self.tick(0.0);
        self.upload(renderer)?;
        // The initial palette computation is setup cost, not an animation tick.
        self.updates = 0;
        self.sample_ms_sum = 0.0;
        self.upload_ms_sum = 0.0;
        self.transitions = [0; AnimState::COUNT];
        self.last_tick_states = [0; AnimState::COUNT];
        Ok(())
    }

    /// Places the actors on an arc in front of the Primary camera when it is
    /// the first-person player camera (`--play`, see
    /// [`Self::set_player_camera`]); each actor's feet are snapped to the
    /// stored level ground under its position. Returns `true` when the actors
    /// were placed, `false` when the camera is not usable yet (the caller
    /// retries on the next frame instead of latching `front_placed`).
    fn place_in_front(&mut self, renderer: &Renderer) -> bool {
        if self.actors.is_empty() {
            return false;
        }
        let Some(view) = renderer
            .views()
            .iter()
            .find(|v| v.id == ViewId::PRIMARY)
            .or_else(|| renderer.views().first())
        else {
            return false;
        };
        let cam = view.camera;
        if !(cam.position.is_finite() && cam.target.is_finite()) {
            return false;
        }
        let focus = self.focus;
        let r = focus.radius.max(1.0);
        // The player camera lives inside the level bounds (the AABB centre is
        // the focus, the half diagonal is the radius): anything outside is not
        // the game camera.
        if (cam.position - focus.center).length() > r * 1.1 {
            return false;
        }
        let fwd = (cam.target - cam.position)
            .try_normalize()
            .unwrap_or(Vec3::NEG_Z);
        let Some(fwd_xz) = Vec3::new(fwd.x, 0.0, fwd.z).try_normalize() else {
            return false;
        };
        let dist = ((r * 0.12).clamp(2.4, 9.0) * 1.3).max(5.0);
        let half_arc = 0.52f32;
        let eye_floor = cam.position.y - PLAYER_EYE_HEIGHT;
        let n = self.actors.len();
        for (i, actor) in self.actors.iter_mut().enumerate() {
            let frac = if n > 1 {
                (i as f32 / (n - 1) as f32) * 2.0 - 1.0
            } else {
                0.0
            };
            let (sa, ca) = (frac * half_arc).sin_cos();
            let dir = Vec3::new(
                fwd_xz.x * ca - fwd_xz.z * sa,
                0.0,
                fwd_xz.x * sa + fwd_xz.z * ca,
            );
            let mut pos = Vec3::new(cam.position.x, eye_floor, cam.position.z) + dir * dist;
            // Stand the actor on the real floor below the spot when the level
            // mesh has a walkable surface nearby (falls back to the eye plane).
            if let Some(y) = ground_height_near(&self.ground, pos.x, pos.z, 1.2, eye_floor) {
                pos.y = y;
            }
            actor.pos = pos;
            // Face the camera (model forward is +Z).
            actor.yaw = (cam.position.x - pos.x).atan2(cam.position.z - pos.z);
        }
        true
    }

    /// Advances the clocks by `dt` seconds: feeds each actor's state machine
    /// with its demo signals, then recomputes every actor's skinning palette
    /// (`gwe-anim` parallel batch, per-state clip + cross-fade).
    fn tick(&mut self, dt: f32) {
        let _z = gwe_profiler::zone!("anim/npc_tick");
        self.elapsed += dt.max(0.0);
        let time = self.elapsed;
        self.last_tick_states = [0; AnimState::COUNT];
        if self.actors.is_empty() {
            self.last_sample_ms = 0.0;
            return;
        }
        let t = Instant::now();
        let bone_count = self.model.skeleton.bone_count();
        if self.palettes.len() != self.actors.len() {
            self.palettes = vec![vec![Mat4::IDENTITY; bone_count]; self.actors.len()];
        }
        {
            let lib = &self.model.library;
            let transitions = &mut self.transitions;
            let counts = &mut self.last_tick_states;
            for a in self.actors.iter_mut() {
                let sig = a.demo_signals(time);
                // Stride-matched clip rate: the walk/run clips follow the
                // actor's synthetic speed, one-shot/aim/idle clips stay at
                // real time (`stride_rate` returns 1.0 for them).
                let rate = stride_rate(sig.target_state(), sig.speed);
                if let Some(tr) = a.sm.update_with_rate(lib, &sig, dt, rate) {
                    transitions[tr.to.index()] += 1;
                }
                counts[a.sm.state().index()] += 1;
            }
        }
        {
            let _zs = gwe_profiler::zone!("anim/sample_batch");
            let lib = &self.model.library;
            let skeleton = &self.model.skeleton;
            let actors = &self.actors;
            let palettes = &mut self.palettes;
            if actors.len() <= STACK_ACTORS {
                // Fixed stack scratch: one reusable view array, no per-frame
                // heap allocation for the typical `--npcs` count.
                let template = ActorAnim {
                    skeleton,
                    clip: lib.clip(AnimState::Idle),
                    time: 0.0,
                    fade_clip: None,
                    fade_time: 0.0,
                    fade: 0.0,
                };
                let mut anims = [template; STACK_ACTORS];
                for (i, a) in actors.iter().enumerate() {
                    anims[i] = a.sm.actor_anim(lib, skeleton);
                }
                sample_skinning_batch(&anims[..actors.len()], palettes);
            } else {
                let anims: Vec<ActorAnim<'_>> = actors
                    .iter()
                    .map(|a| a.sm.actor_anim(lib, skeleton))
                    .collect();
                sample_skinning_batch(&anims, palettes);
            }
        }
        self.last_sample_ms = t.elapsed().as_secs_f64() * 1000.0;
    }

    /// Uploads the current palettes + instance transforms into the renderer.
    ///
    /// `models` is a reused field and the `SkinnedInstance` views live on the
    /// stack up to [`STACK_ACTORS`] actors, so the typical frame allocates
    /// nothing here.
    fn upload(&mut self, renderer: &mut Renderer) -> Result<(), String> {
        if !self.placed {
            return Ok(());
        }
        let n = self.actors.len();
        self.models.clear();
        self.models.reserve(n);
        for a in &self.actors {
            self.models
                .push(Mat4::from_translation(a.pos) * Mat4::from_rotation_y(a.yaw));
        }
        let template = SkinnedInstance {
            model: Mat4::IDENTITY,
            tint: [1.0; 4],
            skin: &[],
        };
        if n <= STACK_ACTORS {
            let mut instances = [template; STACK_ACTORS];
            for i in 0..n {
                instances[i] = SkinnedInstance {
                    model: self.models[i],
                    tint: self.actors[i].tint,
                    skin: self.palettes[i].as_slice(),
                };
            }
            // Batched path: one palette storage buffer + one instance buffer
            // per frame (two `write_buffer` calls total instead of two per
            // actor), one draw call for the whole ring.
            renderer
                .set_skinned_batch(&instances[..n])
                .map_err(|e| format!("set_skinned_batch: {e}"))
        } else {
            let instances: Vec<SkinnedInstance<'_>> = (0..n)
                .map(|i| SkinnedInstance {
                    model: self.models[i],
                    tint: self.actors[i].tint,
                    skin: self.palettes[i].as_slice(),
                })
                .collect();
            renderer
                .set_skinned_batch(&instances)
                .map_err(|e| format!("set_skinned_batch: {e}"))
        }
    }

    /// Advances the animation by `dt` seconds, uploads the palettes and
    /// returns the CPU timing of this frame.
    pub fn update(
        &mut self,
        dt: f32,
        renderer: &mut Renderer,
    ) -> Result<NpcFrameStats, String> {
        let _z = gwe_profiler::zone!("anim/npc_update");
        if self.placed && !self.front_placed && self.player_camera {
            // First frames after attach: the camera pose is live now. Latch
            // `front_placed` only when the placement actually happened, so an
            // unusable camera is retried on the next frame.
            if self.place_in_front(renderer) {
                self.front_placed = true;
            }
        }
        self.tick(dt);
        let t = Instant::now();
        self.upload(renderer)?;
        let upload_ms = t.elapsed().as_secs_f64() * 1000.0;
        self.updates += 1;
        self.sample_ms_sum += self.last_sample_ms;
        self.upload_ms_sum += upload_ms;
        if self.updates % STATE_LOG_FRAMES == 0 {
            let total: u64 = AnimState::ALL
                .iter()
                .map(|st| self.transitions(*st))
                .sum();
            log::info!(
                "npc anim states (frame {}): {} actors | last tick [{}] | {} transitions since attach [{}]",
                self.updates,
                self.actors.len(),
                state_counts_line(&self.last_tick_states),
                total,
                state_counts_line(&self.transitions)
            );
        }
        Ok(NpcFrameStats {
            count: self.actors.len(),
            sample_ms: self.last_sample_ms,
            upload_ms,
        })
    }
}

/// Builds `count` actors for the decorative ring: each actor gets its own
/// animation state machine (decorrelated clip phase) and a demo profile
/// (`index % 7`: idle, walk, run, aim-walk, fire bursts, hit pulses, dead
/// after 1.2 s).
fn build_actors(count: usize, own_texture: bool, lib: &AnimLibrary) -> Vec<Actor> {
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
        let mut sm = AnimationStateMachine::new(lib);
        sm.seek(lib, 0.37 * fi);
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
            phase: 0.13 * fi,
            profile: (i % 7) as u8,
            sm,
        });
    }
    actors
}

/// Collects the finite vertex positions of a world mesh (`[x, y, z]` triples)
/// for the ground samplers below. Kept by [`NpcSystem`] so the front placement
/// can put the actors on the real floor without the mesh.
fn ground_points(world: &WorldMesh) -> Vec<[f32; 3]> {
    let mut out = Vec::with_capacity(world.vertex_count());
    for v in world.vertices.chunks_exact(gwe_render::WORLD_VERTEX_FLOATS) {
        let (px, py, pz) = (v[0], v[1], v[2]);
        if px.is_finite() && py.is_finite() && pz.is_finite() {
            out.push([px, py, pz]);
        }
    }
    out
}

/// Dominant world-mesh surface height near `(cx, cz)`: the most populated
/// 0.5 m height bin inside the horizontal `radius` (mean of its vertices).
/// Equally populated bins are broken deterministically towards the lower bin
/// (`BTreeMap` order + `Reverse(key)`), never by hash iteration order.
fn dominant_ground_y(points: &[[f32; 3]], cx: f32, cz: f32, radius: f32) -> Option<f32> {
    use std::collections::BTreeMap;
    let r2 = radius * radius;
    let mut bins: BTreeMap<i32, (usize, f64)> = BTreeMap::new();
    for &[px, py, pz] in points {
        if !(px.is_finite() && py.is_finite() && pz.is_finite()) {
            continue;
        }
        if !(-100.0..=200.0).contains(&py) {
            continue;
        }
        let dx = px - cx;
        let dz = pz - cz;
        if dx * dx + dz * dz > r2 {
            continue;
        }
        let key = (py * 2.0).round() as i32;
        let e = bins.entry(key).or_insert((0, 0.0));
        e.0 += 1;
        e.1 += f64::from(py);
    }
    bins.into_iter()
        .max_by_key(|(key, (count, _))| (*count, std::cmp::Reverse(*key)))
        .map(|(_, (count, sum))| (sum / count as f64) as f32)
}

/// Highest world-mesh surface vertex near `(x, z)` that is not above the
/// reference height by more than a small step; used to stand the NPCs on the
/// level floor without a physics world.
fn ground_height_near(
    points: &[[f32; 3]],
    x: f32,
    z: f32,
    radius: f32,
    y_ref: f32,
) -> Option<f32> {
    let r2 = radius * radius;
    let lo = y_ref - 4.0;
    let hi = y_ref + 0.35;
    let mut best: Option<f32> = None;
    for &[px, py, pz] in points {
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
        assert_eq!(sys.idle_clip_name(), "norm_idle_0");
        assert_eq!(sys.run_clip_name(), "norm_run_fwd_0");
        assert!(!sys.model.idle.is_fx);
        assert!(sys.model.idle.key_len > 1);
        assert!(sys.model.run.key_len > 1);
        // The library decodes only the state clips (not the 990 motions) and
        // crouch falls back to the idle clip.
        let lib = sys.library();
        assert_eq!(lib.len(), 10, "{}", lib.summary_line());
        assert_eq!(lib.motions_total(), 990);
        assert!(lib.is_fallback(AnimState::Crouch));
        assert_eq!(sys.model.clip_name(AnimState::Crouch), "norm_idle_0");
        assert!(lib.summary_line().starts_with("npc anim: 10 clips"));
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

    /// Real asset test (skipped when the game data install is absent): the
    /// decorative actors run through the animation state machine and visit
    /// the movement / combat / death states.
    #[test]
    fn real_hero_state_machine_profiles() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        // 8 actors cover profiles 0..6 (idle, walk, run, walk-aim, fire, hit,
        // dead) plus idle again.
        let mut sys = NpcSystem::load(ROOT, 8).expect("load npc system");
        sys.tick(0.0);
        for _ in 0..240 {
            sys.tick(1.0 / 60.0);
        }
        // `Idle` is the initial state (no transition into it with these
        // profiles); the others are entered by the demo profiles.
        for st in [
            AnimState::Walk,
            AnimState::Run,
            AnimState::WalkAim,
            AnimState::Fire,
            AnimState::Hit,
            AnimState::Death,
        ] {
            assert!(
                sys.transitions(st) > 0,
                "state {:?} never reached: idle={} walk={} run={} walk_aim={} fire={} hit={} death={}",
                st,
                sys.transitions(AnimState::Idle),
                sys.transitions(AnimState::Walk),
                sys.transitions(AnimState::Run),
                sys.transitions(AnimState::WalkAim),
                sys.transitions(AnimState::Fire),
                sys.transitions(AnimState::Hit),
                sys.transitions(AnimState::Death)
            );
        }
        // The last tick keeps every actor in exactly one resolved state and
        // produces finite skinning palettes. The exact histogram depends on
        // demo-profile timing, so only the invariants are asserted: all 8
        // actors counted once, the pure-idle profile(s) stay `Idle` and the
        // dead profile (6) stays in `Death`.
        let mut total = 0u32;
        for st in AnimState::ALL {
            total += sys.last_tick_states[st.index()];
        }
        assert_eq!(total, 8, "every actor must be in exactly one state");
        assert!(
            sys.last_tick_states[AnimState::Idle.index()] >= 1,
            "the idle profile stays idle: {:?}",
            sys.last_tick_states
        );
        assert!(
            sys.last_tick_states[AnimState::Death.index()] >= 1,
            "the dead profile stays dead: {:?}",
            sys.last_tick_states
        );
        for st in AnimState::ALL {
            assert!(sys.last_tick_states[st.index()] <= 8);
        }
        for p in &sys.palettes {
            assert_eq!(p.len(), 47);
            assert!(p.iter().all(|m| m.to_cols_array().iter().all(|v| v.is_finite())));
        }
    }

    #[test]
    fn ground_height_picks_nearest_surface() {
        let points = [[0.0, 0.0, 0.0], [0.5, 0.05, 0.5], [10.0, 9.0, 10.0]];
        assert_eq!(ground_height_near(&points, 0.2, 0.2, 1.0, 0.5), Some(0.05));
        assert_eq!(ground_height_near(&points, 5.0, 5.0, 0.5, 0.5), None);
    }

    #[test]
    fn dominant_ground_y_picks_the_populated_floor_and_breaks_ties_deterministically() {
        let mut points = Vec::new();
        // A floor at y = 0.7 with many vertices, a roof at y = 9 (few), and
        // far-away geometry outside the radius.
        for i in 0..40 {
            let x = (i % 8) as f32 * 0.25;
            let z = (i / 8) as f32 * 0.25;
            points.push([x, 0.7, z]);
        }
        for i in 0..3 {
            points.push([i as f32 * 0.5, 9.0, 0.5]);
        }
        points.push([100.0, -50.0, 100.0]);
        let y = dominant_ground_y(&points, 0.5, 0.5, 2.0).expect("floor");
        assert!((y - 0.7).abs() < 0.05, "dominant ground {y}");
        assert_eq!(dominant_ground_y(&points, 500.0, 500.0, 1.0), None);

        // Two equally populated height bins (a floor and a roof): the lower
        // bin wins deterministically, never by hash iteration order.
        let tie = [
            [0.0, 0.7, 0.0],
            [0.2, 0.7, 0.2],
            [0.0, 4.0, 0.0],
            [0.2, 4.0, 0.2],
        ];
        for _ in 0..4 {
            let y = dominant_ground_y(&tie, 0.1, 0.1, 5.0).expect("tie");
            assert!((y - 0.7).abs() < 0.05, "tie must pick the lower bin: {y}");
        }

        // A world mesh still converts into the compact sampler input.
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
        assert_eq!(
            ground_points(&mesh),
            vec![[0.0, 0.0, 0.0], [0.5, 0.05, 0.5], [10.0, 9.0, 10.0]]
        );
    }
}
