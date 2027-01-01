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

mod cover;
pub(crate) mod weapon_arms;
mod outfits;
pub(crate) mod preview_weapon;

use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::Instant;

use glam::{Mat4, Vec3};
use gwe_anim::layers::LayerMaskCache;
use gwe_anim::{
    sample_layered_skinning_batch, AnimationClip, AnimLibrary, AnimSignals, AnimState, LayerMask,
    LayerProfile, LayeredAnimator, LayeredPoseView, Skeleton,
};
use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::{
    mt_type, FSlideWindowItem, OgfFile, OgfVertices, OGF_VERTEXFORMAT_FVF_1L,
    OGF_VERTEXFORMAT_FVF_2L, OGF_VERTEXFORMAT_FVF_3L, OGF_VERTEXFORMAT_FVF_4L,
    OGF_VERTEXFORMAT_FVF_NL,
};
use gwe_assets_xray::skeleton::SmParams;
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
/// Index range drawn by one skeletal OGF node (`(first_index, index_count,
/// active_vertices)`), selected and validated through the shared slide-window
/// validator ([`gwe_assets_xray::select_swi_window`]).
///
/// A progressive skeleton model (`MT_SKELETON_GEOMDEF_PM`) stores every LOD
/// level in one index buffer and X-Ray draws only one slide window
/// (`OGF_SWIDATA` / `FSlideWindow`) selected by the LOD
/// (`CSkeletonX_PM::Render` in `Layers/xrRender/FSkinned.cpp`): `offset` is an
/// index offset into the raw buffer, `num_tris` the triangle count of that
/// level and `num_verts` the vertex range the level may reference. `sw[0]`
/// is the full-detail level (`FProgressive::Render` with `LOD = 1`, and
/// `CSkeletonX_PM::AfterLoad`); a rejected window falls through to the next
/// validated one and is reported. `MT_SKELETON_GEOMDEF_ST` and other types
/// draw the whole buffer.
///
/// Emitting every window (the whole index buffer) multiplies the triangle
/// count by the number of stored LOD levels: `stalker_neutral_1.ogf` has
/// 36 124 triangles in its two index buffers against 5 302 in the first
/// windows.
///
/// Window offsets are resolved on the raw index buffer before any triangle is
/// dropped, so an out-of-range index never shifts a later window. A windowed
/// model whose SWI data is missing or has no valid window is refused (`None`
/// with a diagnostic) instead of drawing every LOD level stacked.
pub(crate) fn select_index_window(
    vtype: u8,
    swi: Option<&FSlideWindowItem>,
    raw_indices: &[u8],
    index_count: usize,
    vertex_count: usize,
    report: &mut Vec<String>,
) -> Option<(usize, usize, usize)> {
    let index_count = index_count.min(raw_indices.len() / 2);
    if vtype != mt_type::MT_SKELETON_GEOMDEF_PM {
        return Some((0, index_count / 3 * 3, vertex_count));
    }
    let Some(swi) = swi.filter(|s| !s.sw.is_empty()) else {
        report.push(
            "  swi: MT_SKELETON_GEOMDEF_PM has no slide-window data; skeletal part skipped"
                .to_string(),
        );
        return None;
    };
    let view = gwe_assets_xray::SwiIndexView {
        indices: raw_indices,
        index_count,
        vertex_count,
    };
    match gwe_assets_xray::select_swi_window(&swi.sw, &view) {
        Ok(sel) => {
            for (lod, e) in &sel.rejected {
                report.push(format!("  swi: slide window {lod} rejected: {e}"));
            }
            if sel.lod > 0 {
                report.push(format!(
                    "  swi: slide window 0 is unusable, using LOD window {} ({} tris)",
                    sel.lod,
                    sel.window.index_count / 3
                ));
            }
            Some((
                sel.window.window.offset as usize,
                sel.window.index_count as usize,
                sel.window.vertex_count as usize,
            ))
        }
        Err(rejected) => {
            let reasons = rejected
                .iter()
                .map(|(i, e)| format!("window {i}: {e}"))
                .collect::<Vec<_>>()
                .join("; ");
            report.push(format!(
                "  swi: none of the {} slide windows is valid ({reasons}); skeletal part skipped",
                swi.sw.len()
            ));
            None
        }
    }
}

/// Appends the geometry of `ogf` and (recursively) its children to the
/// combined skinned mesh; collects texture names and a report line per part.
///
/// Only the active index window of each part is emitted (see
/// [`select_index_window`]), so body masks and laser filters applied to the
/// resulting mesh work on the drawn LOD only.
pub(crate) fn collect_visual(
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
        let raw = &idx.raw;
        // Usable indices of the raw buffer; slide windows are validated
        // against it before any triangle is dropped.
        let total = (idx.count as usize).min(raw.len() / 2);
        let selected = select_index_window(
            ogf.header.vtype,
            ogf.swi.as_ref(),
            raw,
            total,
            decoded.len(),
            report,
        );
        if let Some((start, count, active)) = selected {
            let base = vertices.len() as u32;
            vertices.extend_from_slice(&decoded);
            // Only the active vertices of the window may be referenced;
            // indices past the window's vertex range are dropped like
            // out-of-range ones.
            let active = active.min(decoded.len()) as u32;
            let mut dropped = 0u32;
            let window = &raw[start * 2..(start + count) * 2];
            for tri in window.chunks_exact(6) {
                let a = le_u16(tri, 0) as u32;
                let b = le_u16(tri, 2) as u32;
                let c = le_u16(tri, 4) as u32;
                if a < active && b < active && c < active {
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
            let window_note = if start == 0 && count == total / 3 * 3 {
                format!("full {}", total / 3 * 3)
            } else {
                format!("{start}..{} of {}", start + count, total / 3 * 3)
            };
            report.push(format!(
                "  part: format {} ({}), {} vertices, {} of {} indices ({} of {} tris, window {}, {} active verts), textures [{}], dropped tris {}",
                v.format_name,
                v.stride,
                decoded.len(),
                count,
                total / 3 * 3,
                count / 3,
                total / 3,
                window_note,
                active,
                tex,
                dropped
            ));
        } else {
            report.push(format!(
                "  part: format {} ({}), {} vertices, geometry skipped (no usable slide window)",
                v.format_name,
                v.stride,
                decoded.len()
            ));
        }
    }
    for child in &ogf.children {
        collect_visual(child, bone_count, vertices, indices, texture_names, report)?;
    }
    Ok(())
}

/// Upper bound (per side) of an OGF model texture (hands, bodies, NPCs):
/// larger DDS files are refused from their header before the file is read or
/// decoded (plan 86 / M2).
pub(crate) const MAX_OGF_TEXTURE_DIM: u32 = 4096;
/// Bytes of a DDS prefix covering the 128-byte header plus the optional
/// 20-byte DX10 extension, enough for [`DdsFile::parse_header`].
const DDS_HEADER_PREFIX: usize = 148;

/// Reads at most the first `n` bytes of `path`.
fn read_file_prefix(path: &std::path::Path, n: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = vec![0u8; n];
    let mut got = 0usize;
    while got < n {
        match file.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(k) => got += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    buf.truncate(got);
    Ok(buf)
}

/// Validates an OGF texture from its bounded DDS header prefix only
/// (`Ok(None)` when the file is not installed). Checks the header and the
/// [`MAX_OGF_TEXTURE_DIM`] budget before the whole file is read, parsed or
/// decoded (plan 86 / M2).
fn ogf_texture_header_dims(root: &AssetRoot, path: &str) -> Result<Option<(u32, u32)>, String> {
    let full = match root.find(path) {
        Ok(full) => full,
        Err(_) => return Ok(None),
    };
    let prefix = read_file_prefix(&full, DDS_HEADER_PREFIX)
        .map_err(|e| format!("{path}: read header: {e}"))?;
    let header = DdsFile::parse_header(&prefix).map_err(|e| format!("{path}: header: {e}"))?;
    let (w, h) = (header.width(), header.height());
    if w == 0 || h == 0 || w > MAX_OGF_TEXTURE_DIM || h > MAX_OGF_TEXTURE_DIM {
        return Err(format!(
            "{path}: {w}x{h} exceeds the {MAX_OGF_TEXTURE_DIM} per-side limit (refused before decode)"
        ));
    }
    Ok(Some((w, h)))
}

/// Tries to resolve an X-Ray texture name (`act\act_sviterok`) to a DDS in the
/// asset root; returns `None` when the texture is not installed.
pub(crate) fn load_ogf_texture(
    root: &AssetRoot,
    names: &[String],
    report: &mut Vec<String>,
) -> Option<(String, WorldTexture)> {
    for name in names {
        // Normalise the name once (backslashes, case, leading slashes and an
        // explicit `.dds` suffix) and keep the candidate list free of
        // duplicates (`textures/x.dds` twice, `x.dds.dds`, ...).
        let rel = name.replace('\\', "/").to_ascii_lowercase();
        let rel = rel.trim_start_matches('/');
        let rel = rel.strip_suffix(".dds").unwrap_or(rel);
        let mut candidates: Vec<String> = Vec::new();
        for candidate in [format!("textures/{rel}.dds"), format!("{rel}.dds")] {
            if !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
        for path in candidates {
            let (w, h) = match ogf_texture_header_dims(root, &path) {
                Ok(Some(dims)) => dims,
                Ok(None) => continue,
                Err(note) => {
                    report.push(format!("  texture: {note}"));
                    continue;
                }
            };
            let Ok(bytes) = root.read(&path) else {
                continue;
            };
            let Ok(dds) = DdsFile::parse(&bytes) else {
                continue;
            };
            if (dds.width(), dds.height()) != (w, h) {
                continue;
            }
            let Some(rgba) = dds.rgba8.as_ref() else {
                continue;
            };
            let need = (w as usize)
                .checked_mul(h as usize)
                .and_then(|pixels| pixels.checked_mul(4));
            if need != Some(rgba.len()) {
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
    sm: LayeredAnimator,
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
    pub(crate) outfits: outfits::Outfits,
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
    /// `S_SMPARAMS` of the same OMF (partitions and motion definitions):
    /// feeds the layered upper-body mask and directional locomotion clips
    /// (plan 57 L3/L5). `None` when the OMF carried no parameters.
    pub sm_params: Option<SmParams>,
    cover: cover::CoverAnimations,
    pub(crate) wounded: Option<AnimationClip>,
}

impl NpcModel {
    /// Loads the hero model + skeleton + clips from the asset root.
    pub fn load(root_path: &str) -> Result<Self, String> {
        Self::load_with_cover(root_path, false)
    }

    fn load_with_cover(root_path: &str, preview: bool) -> Result<Self, String> {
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
        let mut library = match AnimLibrary::from_omf(&omf, &skeleton) {
            Ok(lib) => lib,
            Err(e) => {
                log::warn!("npc anim library: {e}");
                return Err(format!("npc anim library ({HERO_OMF}): {e}"));
            }
        };
        // Directional locomotion cycles (`norm_{walk,run}_{fwd,ls,rs,back}_0`,
        // plan 57/L5): the state machine switches to them by local velocity.
        let directional_loaded = library.load_directions(&omf, &skeleton);
        let sm_params = omf.smparams.clone();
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
        report.push(format!(
            "npc directional clips: {directional_loaded} of 8 cycles decoded from {HERO_OMF}{}",
            if library.has_directions() {
                ""
            } else {
                " (directional gaits unavailable, forward cycles only)"
            }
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
        // Decode during model preparation, never on the first rendered hold.
        let policy = match gwe_configs::zone_tactics::Policy::load(&root, 60) {
            Ok(policy) => policy,
            Err(error) => {
                log::warn!("npc: skipping tactical animations: {error}");
                None
            }
        };
        let cover = if preview || policy.is_some_and(|p| {
            p.mode == gwe_configs::zone_tactics::Mode::Combat && p.temporary_covers
        }) {
            cover::CoverAnimations::load(&root, &ogf.motion_refs, &skeleton)
        } else {
            Default::default()
        };
        let wounded = policy.filter(|p| p.extra_active() && (p.wounds || p.zombied))
            .and_then(|_| cover::load_wounded(&root, &ogf.motion_refs, &skeleton));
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
            outfits: Default::default(),
            report,
            sm_params,
            cover,
            wounded,
        })
    }

    pub(crate) fn cover_clips(
        &self,
        profile: gwe_configs::cover_profiles::CoverProfile,
    ) -> Option<&cover::CoverClips> {
        self.cover.get(profile)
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
    pub(crate) model: NpcModel,
    cover_preview: Option<cover::Preview>,
    preview_weapon: Option<preview_weapon::PreviewWeapon>,
    actors: Vec<Actor>,
    palettes: Vec<Vec<Mat4>>,
    /// Reused per-frame model matrices of the actors (no allocation once warm).
    models: Vec<Mat4>,
    /// Reused captured layered pose views of the actors (plan 57 L3/T1).
    views: Vec<LayeredPoseView>,
    /// Upper-body mask of [`LayerProfile::UPPER_BODY`] over the model OMF;
    /// shared by every actor (plan 63/W8).
    layer_mask: Arc<LayerMask>,
    /// Immutable masks keyed by `(skeleton, OMF, profile)`.
    mask_cache: LayerMaskCache,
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
    /// World-mesh ground index captured in [`Self::attach`]: finite vertex
    /// positions plus upward-facing triangles and their XZ grid, used by the
    /// downward ground raycast and the coarse vertex fallback of
    /// [`Self::place_in_front`].
    ground: GroundMesh,
    /// Whether the Primary view is the first-person player camera (`--play`):
    /// the actors are then placed in front of the player.
    player_camera: bool,
}

impl NpcSystem {
    /// Loads the model and creates `count` actors with varied animation
    /// profiles and their own state machines.
    pub fn load(root_path: &str, count: usize) -> Result<Self, String> {
        let preview = count > 0 && std::env::var("GWE_SMARTCOVER_PREVIEW").as_deref() == Ok("1");
        let mut model = if preview {
            NpcModel::load_with_cover(root_path, true)?
        } else {
            NpcModel::load(root_path)?
        };
        let cover_preview = preview
            .then(|| cover::Preview::new(&model.cover, &model.skeleton))
            .transpose()?;
        let preview_weapon = if preview {
            let root = AssetRoot::open(root_path).map_err(|e| format!("asset root: {e}"))?;
            let weapon = preview_weapon::PreviewWeapon::load(&root, &model.skeleton)
                .map_err(|e| format!("SmartCover preview weapon: {e}"))?;
            model.mesh.bone_count = weapon.mesh.bone_count;
            Some(weapon)
        } else {
            None
        };
        let bone_count = model.mesh.bone_count as usize;
        let layer_profile = LayerProfile::UPPER_BODY;
        // Plan 63/G4: the actor count is validated against the skinned batch
        // storage limits (44 620 poses for a 47-bone mesh) before any actor or
        // palette buffer is allocated. A request past the limit is refused
        // before the scene starts instead of failing inside the RHI.
        if count > 0 {
            crate::sim_view::check_skinned_batch_need(count, bone_count)
                .map_err(|e| format!("--npcs {count} rejected: {e}"))?;
        }
        let mut mask_cache = LayerMaskCache::new();
        let layer_mask =
            mask_cache.get_or_build(&model.skeleton, model.sm_params.as_ref(), layer_profile);
        let actors = build_actors(
            count,
            model.has_own_texture(),
            &model.library,
            layer_profile,
            &layer_mask,
        );
        // Per-slot palettes are grown lazily in `tick` to the actual actor
        // count instead of reserving per user input up front (plan 63/G4).
        let palettes = Vec::new();
        Ok(Self {
            model,
            cover_preview,
            preview_weapon,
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
            ground: GroundMesh::default(),
            player_camera: false,
            transitions: [0; AnimState::COUNT],
            last_tick_states: [0; AnimState::COUNT],
            models: Vec::new(),
            views: Vec::new(),
            layer_mask,
            mask_cache,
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

    /// World positions (feet) of the decorative actors, for the grass
    /// trample field (`crate::details::DetailsSystem::add_actor_trampler`).
    pub fn actor_positions(&self) -> impl Iterator<Item = Vec3> + '_ {
        self.actors.iter().map(|a| a.pos)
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
        cancel: &crate::startup::Cancel,
    ) -> Result<(), String> {
        let _z = gwe_profiler::zone!("anim/npc_attach");
        cancel.check()?;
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
        // ring, so the actors stand on the real floor. The compact ground
        // index (finite vertices + upward-facing triangles with an XZ grid)
        // is kept for the exact downward raycast of the ring and front
        // placement under the player camera.
        let t_ground = Instant::now();
        let ground = match world {
            Some(mesh) => ground_mesh(mesh, cancel)?,
            None => GroundMesh::default(),
        };
        let ground_ms = t_ground.elapsed().as_secs_f64() * 1000.0;
        if world.is_some() {
            report.push(format!(
                "npc ground index: {} tris ({} upward kept), {} points, grid {}x{}, built in {:.1} ms",
                ground.world_tris,
                ground.tris.len(),
                ground.points.len(),
                ground.cols,
                ground.rows,
                ground_ms
            ));
        }
        let floor_y = dominant_ground_y(&ground.points, focus.center.x, focus.center.z, ring + 2.0);
        let y_ref = floor_y.unwrap_or(focus.center.y);
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
        let mut ray_hits = 0usize;
        for (i, actor) in self.actors.iter_mut().enumerate() {
            cancel.check()?;
            let angle = i as f32 * TAU / n.max(1) as f32 + 0.35;
            let x = focus.center.x + angle.cos() * ring;
            let z = focus.center.z + angle.sin() * ring;
            // Exact vertical downward raycast at the actor's (x, z); the
            // coarse vertex sampler only rescues rays that miss the level
            // triangles (out-of-level / inside a building).
            let ray = ground_raycast_y(&ground, x, z, y_ref);
            if ray.is_some() {
                ray_hits += 1;
            }
            let y = ray
                .or_else(|| ground_height_near(&ground.points, x, z, (ring * 0.6).max(0.75), y_ref))
                .unwrap_or(y_ref - 1.2);
            actor.pos = Vec3::new(x, y, z);
            // Face the centre (model forward assumed +Z).
            actor.yaw = f32::atan2(-angle.cos(), -angle.sin());
            min_y = min_y.min(y);
            max_y = max_y.max(y);
        }
        report.push(format!(
            "npc placement: {n} actors on ring r={ring:.2} m around ({:.1}, {:.1}, {:.1}), feet y {:.2}..{:.2} (raycast hits {ray_hits}/{n})",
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
        self.model.outfits.attach(renderer, report, cancel, 1)?;
        if let Some(weapon) = &self.preview_weapon {
            renderer
                .add_skinned_part(
                    preview_weapon::MASK,
                    &weapon.mesh,
                    &weapon.texture,
                    gwe_render::SkinnedMaterial::opaque(),
                )
                .map_err(|e| format!("SmartCover preview weapon upload: {e}"))?;
            report.push(format!(
                "npc SmartCover preview weapon: {} ({} triangles, actor 0)",
                weapon.path,
                weapon.mesh.indices.len() / 3
            ));
        }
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
    /// the first-person player camera (`--play`). If the exact ray misses,
    /// try nearby supported positions before estimating a height from vertices.
    /// Returns `true` when the actors were placed, `false`
    /// when the camera is not usable yet (the caller retries on the next
    /// frame instead of latching `front_placed`).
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
        let dist = if self.cover_preview.is_some() {
            3.2
        } else {
            ((r * 0.12).clamp(2.4, 9.0) * 1.3).max(5.0)
        };
        let half_arc = 0.52f32;
        let eye_floor = cam.position.y - PLAYER_EYE_HEIGHT;
        let n = self.actors.len();
        let origin = Vec3::new(cam.position.x, eye_floor, cam.position.z);
        // Keep each actor within its own angular slot when searching.
        let half_slot = if n > 1 { 0.9 * half_arc / (n - 1) as f32 } else { half_arc };
        let mut relocated = 0usize;
        let mut ray_hits = 0usize;
        let mut min_y = f32::INFINITY;
        let mut max_y = f32::NEG_INFINITY;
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
            let mut pos = origin + dir * dist;
            if let Some(y) = ground_raycast_y(&self.ground, pos.x, pos.z, eye_floor) {
                pos.y = y;
                ray_hits += 1;
            } else if let Some(p) = nearby_front_ground(&self.ground, origin, dir, dist, half_slot) {
                pos = p;
                relocated += 1;
                ray_hits += 1;
            } else if let Some(y) = ground_height_near(&self.ground.points, pos.x, pos.z, 1.2, eye_floor) {
                pos.y = y;
            }
            min_y = min_y.min(pos.y);
            max_y = max_y.max(pos.y);
            actor.pos = pos;
            // Face the camera (model forward is +Z).
            actor.yaw = (cam.position.x - pos.x).atan2(cam.position.z - pos.z);
            if self.cover_preview.is_some() && i == 0 {
                if let Some(angle) = std::env::var("GWE_SMARTCOVER_YAW").ok()
                    .and_then(|v| v.parse::<f32>().ok()).filter(|v| v.is_finite())
                {
                    actor.yaw += angle.to_radians();
                }
            }
        }
        log::info!(
            "npc front placement: {n} actors at up to {dist:.2} m in front of the player, feet y {:.2}..{:.2} (spread {:.2} m), ground ray hits {ray_hits}/{n}, relocated {relocated}, fallback misses {}",
            min_y,
            max_y,
            max_y - min_y,
            n - ray_hits
        );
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
        // Plan 63/G4: grow the per-slot palettes lazily to the actual actor
        // count (bounded by `load`'s validation) instead of recreating them.
        if self.palettes.len() < self.actors.len() {
            let template = vec![Mat4::IDENTITY; bone_count];
            self.palettes
                .resize_with(self.actors.len(), || template.clone());
        }
        self.palettes.truncate(self.actors.len());
        for p in &mut self.palettes {
            if p.len() != bone_count {
                p.resize(bone_count, Mat4::IDENTITY);
            }
        }
        {
            let lib = &self.model.library;
            let transitions = &mut self.transitions;
            let counts = &mut self.last_tick_states;
            for a in self.actors.iter_mut() {
                let sig = a.demo_signals(time);
                // Layered playback (plan 57 L3): the demo has no world path,
                // the synthetic speed times `dt` is the achieved path of the
                // step; the base walk/run cycle follows it while one-shot and
                // aim clips advance in real time.
                let delta_path = if sig.speed.is_finite() {
                    sig.speed.max(0.0) * dt.max(0.0)
                } else {
                    0.0
                };
                if let Some(tr) = a.sm.update_with_step(lib, &sig, dt, delta_path) {
                    transitions[tr.to.index()] += 1;
                }
                counts[a.sm.state().index()] += 1;
            }
        }
        {
            let _zs = gwe_profiler::zone!("anim/sample_batch");
            let lib = &self.model.library;
            let skeleton = &self.model.skeleton;
            let mask = self.layer_mask.weights();
            let actors = &self.actors;
            let views = &mut self.views;
            let palettes = &mut self.palettes;
            views.clear();
            views.reserve(actors.len());
            for a in actors.iter() {
                views.push(a.sm.capture_view(lib));
            }
            sample_layered_skinning_batch(lib, skeleton, mask, views, palettes);
        }
        if self.front_placed {
            if let Some(preview) = &mut self.cover_preview {
                preview.sample(
                    dt,
                    &self.model.cover,
                    &self.model.skeleton,
                    &mut self.palettes[0],
                );
            }
        }
        if let (Some(weapon), Some(preview)) = (&self.preview_weapon, &self.cover_preview) {
            let transform = weapon.transform(
                &self.model.skeleton,
                &self.palettes[0],
                preview.reloading(&self.model.cover),
            );
            self.palettes[0].push(transform);
            for palette in &mut self.palettes[1..] {
                palette.push(Mat4::IDENTITY);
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
        self.model.outfits.select((0..n).map(|i| i as u64));
        if self.front_placed && self.preview_weapon.is_some() {
            self.model.outfits.selection[0].1 |= preview_weapon::MASK;
        }
        if n <= STACK_ACTORS {
            let mut instances = [template; STACK_ACTORS];
            for i in 0..n {
                instances[i] = SkinnedInstance {
                    model: self.models[i],
                    tint: self.actors[i].tint,
                    skin: self.palettes[i].as_slice(),
                };
            }
            // Bodies and equipment reference a single contiguous palette upload.
            renderer
                .set_skinned_population(&instances[..n], &self.model.outfits.selection)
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
                .set_skinned_population(&instances, &self.model.outfits.selection)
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
        if self.placed && !self.front_placed && (self.player_camera || self.cover_preview.is_some()) {
            // First frames after attach: the camera pose is live now. Latch
            // `front_placed` only when the placement actually happened, so an
            // unusable camera is retried on the next frame.
            if self.place_in_front(renderer) {
                self.front_placed = true;
            }
        }
        // Plan 63/G4: validate the batch need of the actual actor count before
        // sampling poses; on refusal publish an empty batch generation.
        let bones = self.model.mesh.bone_count as usize;
        if let Err(e) = crate::sim_view::check_skinned_batch_need(self.actors.len(), bones) {
            if self.placed {
                let _ = renderer.set_skinned_batch(&[]);
            }
            self.palettes.clear();
            self.last_sample_ms = 0.0;
            let msg = format!(
                "npc batch of {} actors ({bones} bones) rejected before sampling: {e}",
                self.actors.len()
            );
            log::warn!("{msg}; published an empty generation");
            return Err(msg);
        }
        self.tick(dt);
        let t = Instant::now();
        self.upload(renderer)?;
        let upload_ms = t.elapsed().as_secs_f64() * 1000.0;
        if self.placed && self.front_placed {
            if let Some(preview) = &mut self.cover_preview {
                let bones = self.model.skeleton.bone_count();
                preview.log_uploaded(&self.model.cover, &self.palettes[0][..bones]);
            }
        }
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
/// after 1.2 s). All actors share the immutable upper-body mask of the model
/// (plan 63/W8).
fn build_actors(
    count: usize,
    own_texture: bool,
    lib: &AnimLibrary,
    profile: LayerProfile,
    mask: &Arc<LayerMask>,
) -> Vec<Actor> {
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
        let mut sm = gwe_anim::LayeredAnimator::with_mask(lib, profile, Arc::clone(mask));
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
    let lo = y_ref - GROUND_BAND_BELOW_M;
    let hi = y_ref + GROUND_BAND_ABOVE_M;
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
/// Acceptance band of the ground samplers around the reference height (m):
/// a surface may be at most this far above the reference (a small step) and
/// at most this far below it; anything else belongs to a roof/another floor.
const GROUND_BAND_ABOVE_M: f32 = 0.35;
const GROUND_BAND_BELOW_M: f32 = 4.0;
/// XZ spatial grid cell size of the ground triangle raycast (m).
const GROUND_GRID_CELL_M: f32 = 4.0;
/// Minimum normalized world normal `y` of a triangle that can be walked on /
/// hit by the downward ground ray (steeper faces and undersides are ignored).
const GROUND_MIN_NORMAL_Y: f32 = 0.3;
/// Triangles overlapping more grid cells than this are kept in an always
/// tested list instead of being bucketed per cell.
const GROUND_GRID_MAX_CELLS_PER_TRI: usize = 256;
/// Cap of the XZ grid cell count; larger levels skip the grid and scan the
/// upward-facing triangles linearly.
const GROUND_GRID_MAX_CELLS: usize = 1 << 20;

/// Compact ground index built from a [`WorldMesh`]: the finite vertex
/// positions, the upward-facing triangles (indices into those points) and an
/// XZ spatial grid so a vertical downward ray only visits a handful of
/// triangles.
#[derive(Default)]
struct GroundMesh {
    /// Finite world-mesh vertex positions (`[x, y, z]`), also the input of
    /// the coarse vertex fallback sampler.
    points: Vec<[f32; 3]>,
    /// Upward-facing finite triangles (indices into `points`).
    tris: Vec<[u32; 3]>,
    /// Source triangle count of the world mesh.
    world_tris: usize,
    /// Grid origin (minimum XZ of the kept triangles).
    min_x: f32,
    min_z: f32,
    cols: usize,
    rows: usize,
    /// Per-cell triangle indices (`rows * cols` buckets, row-major); empty
    /// when the grid is skipped (huge bounds).
    cells: Vec<Vec<u32>>,
    /// Triangles spanning too many cells (always tested).
    large: Vec<u32>,
}

/// Builds the ground index of a world mesh: finite vertex positions, the
/// upward-facing triangles (`normalized n.y > GROUND_MIN_NORMAL_Y`) and their
/// XZ grid. Degenerate/non-finite triangles are dropped.
fn ground_mesh(world: &WorldMesh, cancel: &crate::startup::Cancel) -> Result<GroundMesh, String> {
    cancel.check()?;
    // Compact finite points and build their original-index mapping together.
    // Avoid reading the entire world vertex buffer twice on large levels.
    let mut points = Vec::with_capacity(world.vertex_count());
    let mut remap = Vec::with_capacity(world.vertex_count());
    for (i, v) in world.vertices.chunks_exact(gwe_render::WORLD_VERTEX_FLOATS).enumerate() {
        if i % 4096 == 0 {
            cancel.check()?;
        }
        if v[0].is_finite() && v[1].is_finite() && v[2].is_finite() {
            remap.push(points.len() as u32);
            points.push([v[0], v[1], v[2]]);
        } else {
            remap.push(u32::MAX);
        }
    }
    let world_tris = world.triangle_count();
    let mut mesh = GroundMesh {
        points,
        world_tris,
        ..Default::default()
    };
    let mut tris: Vec<[u32; 3]> = Vec::new();
    let (mut min_x, mut max_x) = (f32::INFINITY, f32::NEG_INFINITY);
    let (mut min_z, mut max_z) = (f32::INFINITY, f32::NEG_INFINITY);
    for (i, tri) in world.indices.chunks_exact(3).enumerate() {
        if i % 4096 == 0 {
            cancel.check()?;
        }
        let a = remap.get(tri[0] as usize).copied().unwrap_or(u32::MAX);
        let b = remap.get(tri[1] as usize).copied().unwrap_or(u32::MAX);
        let c = remap.get(tri[2] as usize).copied().unwrap_or(u32::MAX);
        if a == u32::MAX || b == u32::MAX || c == u32::MAX {
            continue;
        }
        let (pa, pb, pc) = (
            mesh.points[a as usize],
            mesh.points[b as usize],
            mesh.points[c as usize],
        );
        let e1 = Vec3::new(pb[0] - pa[0], pb[1] - pa[1], pb[2] - pa[2]);
        let e2 = Vec3::new(pc[0] - pa[0], pc[1] - pa[1], pc[2] - pa[2]);
        let n = e1.cross(e2);
        let len = n.length();
        if !(len.is_finite() && len > 1e-12) {
            continue;
        }
        if !(n.y / len > GROUND_MIN_NORMAL_Y) {
            continue;
        }
        tris.push([a, b, c]);
        for p in [pa, pb, pc] {
            min_x = min_x.min(p[0]);
            max_x = max_x.max(p[0]);
            min_z = min_z.min(p[2]);
            max_z = max_z.max(p[2]);
        }
    }
    drop(remap);
    mesh.tris = tris;
    if mesh.tris.is_empty() {
        return Ok(mesh);
    }
    // XZ grid over the kept triangle bounds.
    let cols_f = ((max_x - min_x) / GROUND_GRID_CELL_M).ceil().max(1.0);
    let rows_f = ((max_z - min_z) / GROUND_GRID_CELL_M).ceil().max(1.0);
    if !(cols_f.is_finite() && rows_f.is_finite())
        || cols_f * rows_f > GROUND_GRID_MAX_CELLS as f32
    {
        // Pathological bounds: skip the grid, rays scan `tris` linearly.
        return Ok(mesh);
    }
    let cols = (cols_f as usize).max(1);
    let rows = (rows_f as usize).max(1);
    let mut cells: Vec<Vec<u32>> = vec![Vec::new(); cols * rows];
    let mut large: Vec<u32> = Vec::new();
    let cell = |v: f32, origin: f32, n: usize| -> usize {
        (((v - origin) / GROUND_GRID_CELL_M).floor().max(0.0) as usize).min(n - 1)
    };
    for (ti, &[a, b, c]) in mesh.tris.iter().enumerate() {
        if ti % 1024 == 0 {
            cancel.check()?;
        }
        let (pa, pb, pc) = (
            mesh.points[a as usize],
            mesh.points[b as usize],
            mesh.points[c as usize],
        );
        let (tx0, tx1) = (pa[0].min(pb[0]).min(pc[0]), pa[0].max(pb[0]).max(pc[0]));
        let (tz0, tz1) = (pa[2].min(pb[2]).min(pc[2]), pa[2].max(pb[2]).max(pc[2]));
        let (c0, c1) = (cell(tx0, min_x, cols), cell(tx1, min_x, cols));
        let (r0, r1) = (cell(tz0, min_z, rows), cell(tz1, min_z, rows));
        let span = (c1 - c0 + 1) * (r1 - r0 + 1);
        if span > GROUND_GRID_MAX_CELLS_PER_TRI {
            large.push(ti as u32);
            continue;
        }
        for r in r0..=r1 {
            let row = r * cols;
            for col in c0..=c1 {
                cells[row + col].push(ti as u32);
            }
        }
    }
    mesh.min_x = min_x;
    mesh.min_z = min_z;
    mesh.cols = cols;
    mesh.rows = rows;
    mesh.cells = cells;
    mesh.large = large;
    Ok(mesh)
}

/// Tests one ground triangle against the vertical ray at `(x, z)`: the ray
/// hits the triangle when its XZ projection contains the point; the surface
/// height is the barycentric interpolated `y`, accepted inside `[lo, hi]`.
fn consider_ground_tri(
    points: &[[f32; 3]],
    tri: [u32; 3],
    x: f32,
    z: f32,
    lo: f32,
    hi: f32,
    best: &mut Option<f32>,
) {
    let (Some(&a), Some(&b), Some(&c)) = (
        points.get(tri[0] as usize),
        points.get(tri[1] as usize),
        points.get(tri[2] as usize),
    ) else {
        return;
    };
    let denom = (b[2] - c[2]) * (a[0] - c[0]) + (c[0] - b[0]) * (a[2] - c[2]);
    if !(denom.abs() > 1e-12) {
        return;
    }
    let w0 = ((b[2] - c[2]) * (x - c[0]) + (c[0] - b[0]) * (z - c[2])) / denom;
    let w1 = ((c[2] - a[2]) * (x - c[0]) + (a[0] - c[0]) * (z - c[2])) / denom;
    let w2 = 1.0 - w0 - w1;
    const EDGE_EPS: f32 = 1e-4;
    if w0 < -EDGE_EPS || w1 < -EDGE_EPS || w2 < -EDGE_EPS {
        return;
    }
    let y = w0 * a[1] + w1 * b[1] + w2 * c[1];
    if !y.is_finite() || y < lo || y > hi {
        return;
    }
    if best.map_or(true, |b0| y > b0) {
        *best = Some(y);
    }
}

/// Exact vertical downward ground raycast at `(x, z)`: the highest hit of an
/// upward-facing world triangle inside `[y_ref - 4.0, y_ref + 0.35]`. Uses
/// the XZ grid when present (falls back to a linear scan over the kept
/// triangles when the grid was skipped). Pure: no allocation, no globals.
fn ground_raycast_y(mesh: &GroundMesh, x: f32, z: f32, y_ref: f32) -> Option<f32> {
    if mesh.tris.is_empty() || !(x.is_finite() && z.is_finite() && y_ref.is_finite()) {
        return None;
    }
    let lo = y_ref - GROUND_BAND_BELOW_M;
    let hi = y_ref + GROUND_BAND_ABOVE_M;
    let mut best: Option<f32> = None;
    if mesh.cells.is_empty() || mesh.cols == 0 || mesh.rows == 0 {
        for &tri in &mesh.tris {
            consider_ground_tri(&mesh.points, tri, x, z, lo, hi, &mut best);
        }
        return best;
    }
    let cx = ((x - mesh.min_x) / GROUND_GRID_CELL_M).floor();
    let cz = ((z - mesh.min_z) / GROUND_GRID_CELL_M).floor();
    if !(cx.is_finite() && cz.is_finite()) || cx < 0.0 || cz < 0.0 {
        return None;
    }
    let col = (cx as usize).min(mesh.cols - 1);
    let row = (cz as usize).min(mesh.rows - 1);
    for &ti in &mesh.cells[row * mesh.cols + col] {
        if let Some(&tri) = mesh.tris.get(ti as usize) {
            consider_ground_tri(&mesh.points, tri, x, z, lo, hi, &mut best);
        }
    }
    for &ti in &mesh.large {
        if let Some(&tri) = mesh.tris.get(ti as usize) {
            consider_ground_tri(&mesh.points, tri, x, z, lo, hi, &mut best);
        }
    }
    best
}

/// A facade can hide empty space even when its vertices are near floor
/// height. Search only at initial placement, and only on indexed meshes:
/// additional full-mesh scans would be too expensive on large levels.
fn nearby_front_ground(
    mesh: &GroundMesh,
    origin: Vec3,
    dir: Vec3,
    distance: f32,
    half_slot: f32,
) -> Option<Vec3> {
    if mesh.cells.is_empty() {
        return None;
    }
    let target = origin + dir * distance;
    let mut best = None;
    let mut best_d2 = f32::INFINITY;
    // Sample inward from the original arc, leaving the camera unobstructed.
    // The centre of the first row was already tested by the caller.
    for row in 0..=10 {
        let r = distance - (distance - 1.6) * (row as f32 * 0.1);
        if (distance - r).powi(2) >= best_d2 {
            break;
        }
        for column in [0, 1, -1, 2, -2, 3, -3, 4, -4] {
            if row == 0 && column == 0 {
                continue;
            }
            let (s, c) = (half_slot * (column as f32 * 0.25)).sin_cos();
            let offset = dir * (r * c) + Vec3::new(-dir.z, 0.0, dir.x) * (r * s);
            let p = origin + offset;
            let d2 = p.distance_squared(target);
            if d2 >= best_d2 {
                continue;
            }
            let Some(y) = ground_raycast_y(mesh, p.x, p.z, origin.y) else { continue };
            // Avoid a narrow sill or the very edge of a missing floor.
            if [(0.2, 0.0), (-0.2, 0.0), (0.0, 0.2), (0.0, -0.2)].iter().all(|&(dx, dz)| {
                ground_raycast_y(mesh, p.x + dx, p.z + dz, origin.y)
                    .is_some_and(|h| (h - y).abs() <= 0.18)
            }) {
                best = Some(Vec3::new(p.x, y, p.z));
                best_d2 = d2;
            }
        }
    }
    best
}

/// Brute-force reference of [`ground_raycast_y`] over every kept triangle
/// (test oracle for the grid).
#[cfg(test)]
fn ground_raycast_y_brute(mesh: &GroundMesh, x: f32, z: f32, y_ref: f32) -> Option<f32> {
    if mesh.tris.is_empty() || !(x.is_finite() && z.is_finite() && y_ref.is_finite()) {
        return None;
    }
    let lo = y_ref - GROUND_BAND_BELOW_M;
    let hi = y_ref + GROUND_BAND_ABOVE_M;
    let mut best: Option<f32> = None;
    for &tri in &mesh.tris {
        consider_ground_tri(&mesh.points, tri, x, z, lo, hi, &mut best);
    }
    best
}
#[cfg(test)]
mod tests {
    use super::*;
    use gwe_assets_xray::ogf::FSlideWindow;

    #[test]
    #[ignore = "requires installed NPC assets at GWE_ROOT"]
    fn installed_wounded_hold_places_the_head_and_pelvis_near_the_ground() {
        let root = AssetRoot::open(&std::env::var("GWE_ROOT").unwrap()).unwrap();
        let ogf = OgfFile::parse(&root.read(HERO_OGF).unwrap()).unwrap();
        let skeleton = Skeleton::from_ogf(&ogf).unwrap();
        let clip = cover::load_wounded(&root, &ogf.motion_refs, &skeleton).unwrap();
        assert_eq!(clip.name, "wounded_3_idle_0");
        let mut pose = gwe_anim::LocalPose::new();
        gwe_anim::sample_clip_into(&skeleton, &clip, 0.0, clip.wrap(), &mut pose);
        let mut bones = vec![Mat4::IDENTITY; skeleton.bone_count()];
        gwe_anim::compute_global_matrices(&skeleton, &pose, &mut bones);
        let position = |name| bones[skeleton.find_bone(name).unwrap()].w_axis.truncate();
        let head = position("bip01_head");
        let pelvis = position("bip01_pelvis");
        assert!(head.y.abs() < 0.35 && pelvis.y.abs() < 0.35);
        assert!((head - pelvis).length() > 0.45);
    }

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

    // --- R1: skeletal LOD window selection --------------------------------

    /// Synthetic skeletal OGF node: `verts` neutral (NL) vertices, `indices`
    /// as a 16-bit triangle list and slide windows `(offset, num_tris,
    /// num_verts)` (`OGF_SWIDATA`).
    fn skinned_node(vtype: u8, verts: usize, indices: &[u16], sw: &[(u32, u16, u16)]) -> OgfFile {
        let mut node = OgfFile::default();
        node.header.vtype = vtype;
        node.vertices = Some(OgfVertices {
            format: OGF_VERTEXFORMAT_FVF_NL,
            count: verts as u32,
            stride: 56,
            format_name: "test NL".to_string(),
            raw: vec![0u8; verts * 56],
        });
        node.indices = Some(gwe_assets_xray::ogf::OgfIndices {
            count: indices.len() as u32,
            raw: indices.iter().flat_map(|i| i.to_le_bytes()).collect(),
        });
        if !sw.is_empty() {
            node.swi = Some(FSlideWindowItem {
                reserved: [0; 4],
                sw: sw
                    .iter()
                    .map(|&(offset, num_tris, num_verts)| FSlideWindow {
                        offset,
                        num_tris,
                        num_verts,
                    })
                    .collect(),
            });
        }
        node
    }

    fn collect_node(node: &OgfFile) -> (Vec<SkinnedVertex>, Vec<u32>, Vec<String>) {
        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        let mut textures = Vec::new();
        let mut report = Vec::new();
        collect_visual(node, 1, &mut vertices, &mut indices, &mut textures, &mut report)
            .expect("collect_visual");
        (vertices, indices, report)
    }

    #[test]
    fn lod_window_emits_one_level_of_each_progressive_child() {
        // Two progressive (`MT_SKELETON_GEOMDEF_PM`) children, each storing
        // two LOD levels in one index buffer with `sw[0]` (the full-detail
        // level) last, like the real `stalker_neutral_1.ogf` sections.
        let mut root = OgfFile::default();
        root.header.vtype = mt_type::MT_SKELETON_GEOMDEF_PM;
        // Child A: 5 vertices; LOD1 (`sw[1]`) = 2 tris over vertices 0..3,
        // LOD0 (`sw[0]`) = 3 tris over vertices 0..5.
        let mut a = skinned_node(
            mt_type::MT_SKELETON_GEOMDEF_PM,
            5,
            &[0, 1, 2, 0, 2, 3, /* LOD0: */ 0, 1, 4, 1, 2, 4, 2, 3, 4],
            &[(6, 3, 5), (0, 2, 4)],
        );
        // Child B: 3 vertices; LOD1 = 1 tri, LOD0 = 2 tris.
        let b = skinned_node(
            mt_type::MT_SKELETON_GEOMDEF_PM,
            3,
            &[0, 1, 2, /* LOD0: */ 0, 1, 2, 0, 2, 1],
            &[(3, 2, 3), (0, 1, 3)],
        );
        a.children.push(b);
        root.children.push(a);

        let (vertices, indices, report) = collect_node(&root);
        assert_eq!(vertices.len(), 8, "both children's vertex buffers are kept");
        // Only `sw[0]` of each child: 3 + 2 = 5 triangles (all levels: 8).
        assert_eq!(
            indices,
            vec![0, 1, 4, 1, 2, 4, 2, 3, 4, 5, 6, 7, 5, 7, 6],
            "windowed indices of child A then child B (offset by 5)"
        );
        assert_eq!(indices.len() / 3, 5);
        assert!(indices.iter().all(|&i| (i as usize) < vertices.len()));
        let mesh = SkinnedMesh {
            vertices,
            indices,
            bone_count: 1,
        };
        mesh.validate().expect("windowed mesh is valid");
        assert!(
            report.iter().any(|l| l.contains("window 6..15 of 15")),
            "{report:?}"
        );
        assert!(
            report.iter().any(|l| l.contains("window 3..9 of 9")),
            "{report:?}"
        );
    }
    #[test]
    fn window_index_at_vertex_limit_is_refused() {
        // 4 vertices, one window of 2 triangles declaring only 3 vertices:
        // the triangle touching vertex 3 makes the window invalid (it reads
        // past the window's vertex bound), so the part is not drawn whole.
        let node = skinned_node(
            mt_type::MT_SKELETON_GEOMDEF_PM,
            4,
            &[0, 1, 2, 0, 2, 3],
            &[(0, 2, 3)],
        );
        let (vertices, indices, report) = collect_node(&node);
        assert!(vertices.is_empty());
        assert!(indices.is_empty(), "no whole-buffer fallback");
        assert!(
            report
                .iter()
                .any(|l| l.contains("none of the 1 slide windows is valid")),
            "{report:?}"
        );
        assert!(
            report
                .iter()
                .any(|l| l.contains("index 3 is not below its 3 vertices")),
            "{report:?}"
        );
        // A valid second window is used instead (only its triangle 0..3).
        let node = skinned_node(
            mt_type::MT_SKELETON_GEOMDEF_PM,
            4,
            &[0, 1, 2, 0, 2, 3],
            &[(0, 2, 3), (0, 1, 3)],
        );
        let (_, indices, report) = collect_node(&node);
        assert_eq!(indices, vec![0, 1, 2]);
        assert!(
            report.iter().any(|l| l.contains("using LOD window 1")),
            "{report:?}"
        );
        assert!(
            report.iter().any(|l| l.contains("slide window 0 rejected")),
            "{report:?}"
        );
    }

    #[test]
    fn invalid_windows_are_skipped_and_never_fall_back_to_the_full_buffer() {
        // Window 0 overflows the index buffer, window 1 is valid: window 1 is
        // used (never the whole buffer).
        let node = skinned_node(
            mt_type::MT_SKELETON_GEOMDEF_PM,
            4,
            &[0, 1, 2, 0, 2, 3],
            &[(6, 2, 4), (3, 1, 4)],
        );
        let (_, indices, report) = collect_node(&node);
        assert_eq!(indices, vec![0, 2, 3]);
        assert!(
            report.iter().any(|l| l.contains("using LOD window 1")),
            "{report:?}"
        );

        // Every window broken: past the buffer, zero triangles, more
        // vertices than the buffer holds, and a window that would overflow
        // `offset + 3 * num_tris`. The part is refused, never drawn whole.
        let node = skinned_node(
            mt_type::MT_SKELETON_GEOMDEF_PM,
            4,
            &[0, 1, 2, 0, 2, 3],
            &[
                (6, 2, 4),
                (0, 0, 4),
                (0, 1, 9),
                (u32::MAX, u16::MAX, u16::MAX),
            ],
        );
        let (vertices, indices, report) = collect_node(&node);
        assert!(vertices.is_empty());
        assert!(indices.is_empty(), "no full-buffer fallback");
        assert!(
            report
                .iter()
                .any(|l| l.contains("none of the 4 slide windows is valid")),
            "{report:?}"
        );
        assert!(
            report.iter().any(|l| l.contains("skeletal part skipped")),
            "{report:?}"
        );

        // A static skeleton type (`MT_SKELETON_GEOMDEF_ST`) ignores the slide
        // windows and draws the whole buffer (the static loader rule is not
        // copied blindly).
        let node = skinned_node(
            mt_type::MT_SKELETON_GEOMDEF_ST,
            4,
            &[0, 1, 2, 0, 2, 3],
            &[(3, 1, 4)],
        );
        let (_, indices, _) = collect_node(&node);
        assert_eq!(indices, vec![0, 1, 2, 0, 2, 3]);

        // A PM node without SWI data is refused with a diagnostic instead of
        // drawing every stored LOD level stacked.
        let node = skinned_node(mt_type::MT_SKELETON_GEOMDEF_PM, 4, &[0, 1, 2, 0, 2, 3], &[]);
        let (vertices, indices, report) = collect_node(&node);
        assert!(vertices.is_empty());
        assert!(indices.is_empty());
        assert!(
            report.iter().any(|l| l.contains("no slide-window data")),
            "{report:?}"
        );
        // Non-PM types without SWI data keep the whole buffer (e.g. the
        // `MT_SKELETON_ANIM` root of `stalker_hero_1.ogf`).
        let node = skinned_node(mt_type::MT_SKELETON_ANIM, 4, &[0, 1, 2, 0, 2, 3], &[]);
        let (_, indices, _) = collect_node(&node);
        assert_eq!(indices, vec![0, 1, 2, 0, 2, 3]);
    }

    /// R1 on the real suit: `stalker_neutral_1.ogf` stores several LOD levels
    /// in each of its two index buffers; only the first slide window (the
    /// full-detail level) is emitted — 36 124 triangles before, 5 302 after.
    #[test]
    fn real_suit_uses_the_first_lod_window() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        let path = format!("{ROOT}/gamedata/meshes/actors/stalker_neutral/stalker_neutral_1.ogf");
        if !std::path::Path::new(&path).exists() {
            eprintln!("skip: {path} is not present");
            return;
        }
        let bytes = std::fs::read(&path).expect("read suit");
        let ogf = OgfFile::parse(&bytes).expect("parse suit");
        let skeleton = Skeleton::from_ogf(&ogf).expect("skeleton");
        let bone_count = skeleton.bone_count();
        assert_eq!(bone_count, 47);

        fn all_indices(node: &OgfFile) -> usize {
            let own = node
                .indices
                .as_ref()
                .map(|i| (i.count as usize).min(i.raw.len() / 2) / 3 * 3)
                .unwrap_or(0);
            own + node.children.iter().map(all_indices).sum::<usize>()
        }
        assert_eq!(
            all_indices(&ogf) / 3,
            36_124,
            "all LOD levels of both sections (the pre-R1 triangle count)"
        );

        let mut vertices = Vec::new();
        let mut indices = Vec::new();
        let mut textures = Vec::new();
        let mut report = Vec::new();
        collect_visual(
            &ogf,
            bone_count,
            &mut vertices,
            &mut indices,
            &mut textures,
            &mut report,
        )
        .expect("collect suit");
        assert_eq!(vertices.len(), 3_924 + 780);
        assert_eq!(indices.len() / 3, 5_302, "first LOD window of both sections");
        assert_eq!(indices.len() / 3, 4_450 + 852);
        let mesh = SkinnedMesh {
            vertices,
            indices,
            bone_count: bone_count as u32,
        };
        mesh.validate().expect("windowed suit mesh is valid");
        assert!(
            report
                .iter()
                .any(|l| l.contains("window 79146..92496 of 92496")),
            "{report:?}"
        );
        assert!(
            report
                .iter()
                .any(|l| l.contains("window 13320..15876 of 15876")),
            "{report:?}"
        );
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
        // The library decodes the ten state clips plus the six extra
        // directional locomotion cycles (`norm_{walk,run}_{ls,rs,back}_0`;
        // `fwd` is shared with Walk/Run, plan 57 L5) out of the 990 motions,
        // and crouch falls back to the idle clip.
        let lib = sys.model.library.clone();
        assert_eq!(lib.len(), 16, "{}", lib.summary_line());
        assert_eq!(lib.motions_total(), 990);
        assert!(lib.is_fallback(AnimState::Crouch));
        assert_eq!(sys.model.clip_name(AnimState::Crouch), "norm_idle_0");
        assert!(lib.summary_line().starts_with("npc anim: 16 clips"));
        assert!(lib.has_directions());
        for gait in gwe_anim::LocomotionGait::ALL {
            for dir in gwe_anim::LocomotionDirection::ALL {
                let clip = lib
                    .directional_clip(gait, dir)
                    .unwrap_or_else(|| panic!("missing directional cycle {gait:?}/{dir:?}"));
                assert!(clip.key_len > 1, "{} has {} keys", clip.name, clip.key_len);
                assert!(
                    clip.events
                        .iter()
                        .any(|e| e.name.to_ascii_lowercase().contains("foot")),
                    "{} has no foot marks",
                    clip.name
                );
            }
        }
        assert_eq!(sys.model.sm_params.as_ref().map(|_| ()), Some(()));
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
            ground_mesh(&mesh).points,
            vec![[0.0, 0.0, 0.0], [0.5, 0.05, 0.5], [10.0, 9.0, 10.0]]
        );
    }

    // --- ground raycast tests ---------------------------------------------

    fn ground_mesh(world: &WorldMesh) -> GroundMesh {
        super::ground_mesh(world, &crate::startup::Cancel::default()).unwrap()
    }

    #[test]
    fn cancelled_ground_index_does_not_publish_and_retry_remaps_finite_vertices() {
        let mut world = world_from_tris(&flat_quad(-1., 1., -1., 1., 2.));
        world.vertices[0] = f32::NAN;
        let cancel = crate::startup::Cancel::default();
        cancel.cancel();
        assert_eq!(super::ground_mesh(&world, &cancel).err().unwrap(), "load cancelled");
        let index = ground_mesh(&world);
        assert_eq!(index.points.len(), 5);
        assert_eq!(index.tris, [[2, 3, 4]]);
        assert_eq!(ground_raycast_y(&index, 0.5, 0.5, 2.), Some(2.));
    }

    fn world_from_tris(tris: &[[[f32; 3]; 3]]) -> WorldMesh {
        use gwe_render::WORLD_VERTEX_FLOATS;
        let mut vertices = Vec::with_capacity(tris.len() * 3 * WORLD_VERTEX_FLOATS);
        let mut indices = Vec::with_capacity(tris.len() * 3);
        for t in tris {
            for p in t {
                vertices.extend_from_slice(&[p[0], p[1], p[2], 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0]);
                indices.push(indices.len() as u32);
            }
        }
        WorldMesh { vertices, indices }
    }

    /// Upward-facing quad (two triangles) at height `y`.
    fn flat_quad(x0: f32, x1: f32, z0: f32, z1: f32, y: f32) -> [[[f32; 3]; 3]; 2] {
        [
            [[x0, y, z0], [x0, y, z1], [x1, y, z0]],
            [[x1, y, z0], [x0, y, z1], [x1, y, z1]],
        ]
    }

    #[test]
    fn front_placement_moves_inward_to_supported_floor_instead_of_a_sill() {
        let mut tris = flat_quad(-0.02, 0.02, 7.0, 7.4, 0.0).to_vec();
        tris.extend(flat_quad(-2.0, 2.0, 1.0, 5.9, -0.5));
        let gm = ground_mesh(&world_from_tris(&tris));
        let p = nearby_front_ground(&gm, Vec3::ZERO, Vec3::Z, 8.0, 0.52).unwrap();
        assert_eq!(p.x, 0.0);
        assert!(p.z > 5.0 && p.z < 5.7);
        assert!((p.y + 0.5).abs() < 1e-5);
    }

    #[test]
    fn front_placement_respects_neighbours_and_never_uses_a_roof() {
        let mut tris = flat_quad(-5.0, 5.0, 1.0, 10.0, 4.0).to_vec();
        tris.extend(flat_quad(2.0, 4.0, 6.0, 9.0, 0.0));
        let gm = ground_mesh(&world_from_tris(&tris));
        let find = |angle| nearby_front_ground(&gm, Vec3::ZERO, Vec3::Z, 8.0, angle);
        assert!(find(0.1).is_none());
        let p = find(0.52).unwrap();
        assert!(p.x >= 2.2 && p.x <= 3.8 && p.y.abs() < 1e-5);
        assert_eq!(find(0.52), Some(p));
    }

    #[test]
    fn front_placement_avoids_extra_linear_scans_without_a_grid() {
        let mut gm = ground_mesh(&world_from_tris(&flat_quad(-2.0, 2.0, 1.0, 5.9, 0.0)));
        gm.cells.clear();
        assert!(nearby_front_ground(&gm, Vec3::ZERO, Vec3::Z, 8.0, 0.52).is_none());
    }

    #[test]
    fn ground_raycast_ignores_nearby_prop_vertices() {
        let mut tris: Vec<[[f32; 3]; 3]> = flat_quad(-5.0, 5.0, -5.0, 5.0, 0.0).to_vec();
        // Nearby prop tops: a crate at +0.3 m (inside the old sampler band)
        // 0.54 m from the query point and another at +1.0 m, neither covering
        // the actor's (x, z).
        tris.extend(flat_quad(0.5, 0.9, -0.2, 0.2, 0.3));
        tris.extend(flat_quad(0.4, 0.8, 0.5, 0.9, 1.0));
        let gm = ground_mesh(&world_from_tris(&tris));
        // Regression: the coarse vertex sampler (the old placement) lifts the
        // actor to the crate top 0.3 m above the floor.
        let old = ground_height_near(&gm.points, 0.0, 0.0, 1.2, 0.0);
        assert_eq!(old, Some(0.3), "old sampler should see the nearby prop top");
        // The exact downward raycast at (x, z) lands on the real floor.
        let y = ground_raycast_y(&gm, 0.0, 0.0, 0.0).expect("floor hit");
        assert!(y.abs() < 1e-5, "actor lifted by a nearby prop: y={y}");
    }

    #[test]
    fn ground_raycast_hits_step_and_ramp_top() {
        let mut tris: Vec<[[f32; 3]; 3]> = flat_quad(-5.0, 5.0, -5.0, 5.0, 0.0).to_vec();
        // A 0.25 m step top over x in [0, 1], z in [-1, 1].
        tris.extend(flat_quad(0.0, 1.0, -1.0, 1.0, 0.25));
        // A ramp rising 0.1 m per metre in +x from x = 2 to 4.
        tris.push([[2.0, 0.0, -1.0], [2.0, 0.0, 1.0], [4.0, 0.2, -1.0]]);
        tris.push([[4.0, 0.2, -1.0], [2.0, 0.0, 1.0], [4.0, 0.2, 1.0]]);
        let gm = ground_mesh(&world_from_tris(&tris));
        let y = ground_raycast_y(&gm, 0.5, 0.0, 0.0).expect("step");
        assert!((y - 0.25).abs() < 1e-5, "step top: {y}");
        let y = ground_raycast_y(&gm, 3.0, 0.0, 0.0).expect("ramp");
        assert!((y - 0.1).abs() < 1e-4, "ramp surface: {y}");
        let y = ground_raycast_y(&gm, -2.0, 0.0, 0.0).expect("floor");
        assert!(y.abs() < 1e-5, "plain floor: {y}");
    }

    #[test]
    fn ground_raycast_ignores_walls_steep_faces_and_undersides() {
        // Only non-walkable faces: a vertical wall, a downward-facing
        // underside and a steep face (normal (1, 0.2, 0), ny ~ 0.196 < 0.3).
        let mut tris: Vec<[[f32; 3]; 3]> = vec![
            [[0.0, 0.0, -1.0], [0.0, 1.0, -1.0], [0.0, 0.0, 1.0]],
            [[0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.2, -1.0, 0.0]],
        ];
        tris.extend(flat_quad(0.0, 2.0, 0.0, 2.0, 1.0).map(|t| [t[2], t[1], t[0]]));
        let gm = ground_mesh(&world_from_tris(&tris));
        assert!(
            gm.tris.is_empty(),
            "no upward-facing triangles kept: {}",
            gm.tris.len()
        );
        assert_eq!(ground_raycast_y(&gm, 0.5, 0.5, 0.0), None);
        assert_eq!(ground_raycast_y(&gm, 0.05, 0.2, 0.0), None);

        // Ceiling underside and a vertical wall above a real floor: the ray
        // must land on the floor, not on the wall or the ceiling.
        let mut tris2: Vec<[[f32; 3]; 3]> = flat_quad(-2.0, 2.0, -2.0, 2.0, 0.0).to_vec();
        tris2.extend(flat_quad(-2.0, 2.0, -2.0, 2.0, 1.0).map(|t| [t[2], t[1], t[0]]));
        tris2.push([[0.0, 0.0, -2.0], [0.0, 2.0, -2.0], [0.0, 0.0, 2.0]]);
        let gm2 = ground_mesh(&world_from_tris(&tris2));
        let y = ground_raycast_y(&gm2, 0.5, 0.5, 0.0).expect("floor under the ceiling");
        assert!(y.abs() < 1e-5, "ceiling/underside must be ignored: {y}");
    }

    #[test]
    fn ground_raycast_misses_without_a_triangle_in_the_band() {
        let tris = flat_quad(-5.0, 5.0, -5.0, 5.0, 0.0);
        let gm = ground_mesh(&world_from_tris(&tris));
        assert_eq!(ground_raycast_y(&gm, 0.0, 0.0, 0.0).map(|y| y.round()), Some(0.0));
        // Out of the acceptance band: the floor is 10 m below / above.
        assert_eq!(ground_raycast_y(&gm, 0.0, 0.0, 10.0), None);
        assert_eq!(ground_raycast_y(&gm, 0.0, 0.0, -10.0), None);
        // Outside the level bounds.
        assert_eq!(ground_raycast_y(&gm, 20.0, 0.0, 0.0), None);
        assert_eq!(ground_raycast_y(&gm, 0.0, -20.0, 0.0), None);
        // NaN inputs and an empty world.
        assert_eq!(ground_raycast_y(&gm, f32::NAN, 0.0, 0.0), None);
        assert_eq!(ground_raycast_y(&gm, 0.0, 0.0, f32::NAN), None);
        assert_eq!(ground_raycast_y(&GroundMesh::default(), 0.0, 0.0, 0.0), None);
    }

    fn lcg_unit(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*state >> 40) as f32) / (1u32 << 24) as f32
    }

    #[test]
    fn ground_raycast_grid_agrees_with_brute_force_on_random_triangles() {
        let mut seed = 0x5EED_1234u64;
        let mut tris: Vec<[[f32; 3]; 3]> = Vec::new();
        for _ in 0..3000 {
            let cx = -45.0 + 90.0 * lcg_unit(&mut seed);
            let cz = -45.0 + 90.0 * lcg_unit(&mut seed);
            let mut v = [[0.0f32; 3]; 3];
            for p in &mut v {
                p[0] = cx + (lcg_unit(&mut seed) - 0.5) * 5.0;
                p[1] = (lcg_unit(&mut seed) - 0.2) * 3.0;
                p[2] = cz + (lcg_unit(&mut seed) - 0.5) * 5.0;
            }
            let cross2 = (v[1][0] - v[0][0]) * (v[2][2] - v[0][2])
                - (v[2][0] - v[0][0]) * (v[1][2] - v[0][2]);
            if cross2.abs() < 1e-4 {
                continue; // degenerate XZ projection
            }
            if cross2 > 0.0 {
                v.swap(1, 2); // make the world normal point up (+Y)
            }
            tris.push(v);
        }
        let gm = ground_mesh(&world_from_tris(&tris));
        assert!(!gm.tris.is_empty());
        assert!(!gm.cells.is_empty(), "grid should be built for 90 m bounds");
        let mut hits = 0usize;
        for _ in 0..4000 {
            let x = -52.0 + 104.0 * lcg_unit(&mut seed);
            let z = -52.0 + 104.0 * lcg_unit(&mut seed);
            let y_ref = -2.0 + 6.0 * lcg_unit(&mut seed);
            let gridded = ground_raycast_y(&gm, x, z, y_ref);
            let brute = ground_raycast_y_brute(&gm, x, z, y_ref);
            assert_eq!(
                gridded.is_some(),
                brute.is_some(),
                "hit/miss mismatch at ({x}, {z}) y_ref {y_ref}: {gridded:?} vs {brute:?}"
            );
            if let (Some(a), Some(b)) = (gridded, brute) {
                hits += 1;
                assert!(
                    (a - b).abs() < 1e-4,
                    "height mismatch at ({x}, {z}) y_ref {y_ref}: {a} vs {b}"
                );
            }
        }
        assert!(hits > 100, "too few random ground hits: {hits}");
    }

    // ---- plan 63/G4 + W8: npc limit checked before actors/palettes, shared mask ----

    #[test]
    fn g4_npc_system_rejects_over_limit_and_shares_one_mask() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let limit = crate::sim_view::max_skinned_batch_instances(47);
        // 1 -> limit+1 -> 0 -> 1 (all after model load, before actor/palette
        // allocation).
        let sys = NpcSystem::load(ROOT, 1).expect("load 1");
        assert_eq!(sys.palettes.len(), 0, "palettes grow lazily in tick");
        assert_eq!(sys.actors.len(), 1);
        assert_eq!(sys.mask_cache.builds(), 1, "one shared mask");
        let left_lookups = sys.mask_cache.name_lookups();
        let err = match NpcSystem::load(ROOT, limit + 1) {
            Ok(_) => panic!("limit+1 must be rejected before allocation"),
            Err(e) => e,
        };
        assert!(err.contains("rejected"), "{err}");
        let zero = NpcSystem::load(ROOT, 0).expect("load 0");
        assert_eq!(zero.actors.len(), 0);
        assert_eq!(zero.palettes.len(), 0);
        let many = NpcSystem::load(ROOT, 8).expect("load 8 again");
        assert_eq!(many.mask_cache.builds(), 1, "one mask for all actors");
        assert_eq!(many.mask_cache.len(), 1);
        assert_eq!(
            many.mask_cache.name_lookups(),
            left_lookups,
            "name lookups independent of actor count"
        );
        let shared = many.layer_mask.clone();
        for a in &many.actors {
            assert!(
                Arc::ptr_eq(a.sm.mask_shared(), &shared),
                "decorative actors share the model mask"
            );
        }
        let mut many = many;
        many.tick(0.0);
        assert_eq!(many.palettes.len(), 8, "lazily allocated to actual actors");
        assert!(many.palettes.iter().all(|p| p.len() == 47));
        assert!(NpcSystem::load(ROOT, usize::MAX).is_err());
    }

    // --- plan 86 / M2: OGF texture budget checked from the DDS header ------

    /// Minimal legacy DXT1 DDS (`width` x `height`, `payload` block bytes).
    fn dxt1_dds(width: u32, height: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(128 + payload.len());
        v.extend_from_slice(b"DDS ");
        v.extend_from_slice(&124u32.to_le_bytes());
        v.extend_from_slice(&0x1007u32.to_le_bytes());
        v.extend_from_slice(&height.to_le_bytes());
        v.extend_from_slice(&width.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes()); // pitch
        v.extend_from_slice(&0u32.to_le_bytes()); // depth
        v.extend_from_slice(&1u32.to_le_bytes()); // mip count
        v.extend_from_slice(&[0u8; 44]); // reserved
        v.extend_from_slice(&32u32.to_le_bytes()); // DDS_PIXELFORMAT size
        v.extend_from_slice(&0x4u32.to_le_bytes()); // DDPF_FOURCC
        v.extend_from_slice(b"DXT1");
        v.extend_from_slice(&[0u8; 20]); // bit count + masks
        v.extend_from_slice(&0x1000u32.to_le_bytes()); // caps
        v.extend_from_slice(&[0u8; 16]); // caps2..reserved2
        assert_eq!(v.len(), 128);
        v.extend_from_slice(payload);
        v
    }

    #[test]
    fn oversized_model_texture_is_refused_from_header_before_full_parse() {
        let dir = std::env::temp_dir().join(format!("gwe-npc-dds-limit-{}", std::process::id()));
        let textures = dir.join("textures");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&textures).expect("temp textures");
        // 8192x1 DXT1: only the header is on disk, so a full parse or decode
        // would fail on the missing payload; the header check refuses it by
        // dimensions first.
        std::fs::write(textures.join("huge.dds"), dxt1_dds(8192, 1, &[])).expect("write huge");
        // 4x4 DXT1 with one block still loads.
        std::fs::write(textures.join("ok.dds"), dxt1_dds(4, 4, &[0u8; 8])).expect("write ok");
        let root = AssetRoot::open(&dir).expect("temp asset root");

        let mut report = Vec::new();
        assert!(load_ogf_texture(&root, &["huge".to_string()], &mut report).is_none());
        assert!(
            report
                .iter()
                .any(|l| l.contains("8192x1") && l.contains("4096")),
            "report: {report:?}"
        );

        // A leading slash and an explicit `.dds` suffix resolve to the same
        // single candidate and load once.
        let mut report = Vec::new();
        let (path, tex) = load_ogf_texture(&root, &["/ok.dds".to_string()], &mut report)
            .expect("valid 4x4 texture loads");
        assert_eq!(path, "textures/ok.dds");
        assert_eq!((tex.width, tex.height), (4, 4));
        assert_eq!(
            report.iter().filter(|l| l.contains("found in root")).count(),
            1,
            "report: {report:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
