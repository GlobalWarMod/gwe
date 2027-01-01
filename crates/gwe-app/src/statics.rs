//! Static level objects spawned from `level.spawn` and the debug collider
//! overlay (`--draw-colliders`).
//!
//! # Static spawn objects
//!
//! X-Ray levels place static models through the spawn: every spawn object
//! names a configuration section (`SpawnObject::section`), the section's
//! `visual = <path>` key points at a `.ogf` model under `meshes/` and the spawn
//! packet carries the world `position` and the Euler `angle` (radians,
//! `x = pitch, y = yaw, z = bank` — `CGameObject::net_Spawn` does
//! `XFORM.setXYZ(o_Angle)` which is `Fmatrix::setHPB(o_Angle.y, o_Angle.x,
//! o_Angle.z)`, see `xrGame/level_preview_model.h`).
//!
//! The geometry is converted into the world vertex layout
//! (`pos(3) uv(2) normal(3) lm_uv(2)`), appended to the level's merged vertex /
//! index buffers and grouped into one material batch per (base texture, blend
//! mode); each placed part gets a culling record (`VisualBounds` +
//! `VisualDrawRef`) so the world culler treats static objects like level
//! visuals. Sections without a `visual` (zones, smart terrains, graph points)
//! are skipped. Textures resolve through `textures/<name>.dds` with the same
//! DDS / BC mip-chain path as the level materials; unresolved textures fall
//! back to a neutral grey stub.
//!
//! # Colliders (`--draw-colliders`)
//!
//! The `level.cform` trimesh (`CformMesh`) is invisible in the game. For
//! debugging the overlay turns its unique edges within `DEFAULT_COLLIDER_RADIUS`
//! of the focus centre (where `--play` spawns the player) into thin additive
//! quads offset slightly to both sides of the collider surface (depth tested
//! against the scene, never drawn in the shadow pass because the additive
//! batch is transparent). The number of edges is capped by
//! `COLLIDER_EDGE_BUDGET`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use glam::{Mat4, Vec3};

use gwe_alife::spawn::SpawnFile;
use gwe_assets::{decode_text, AssetRoot, LtxDocument};
use gwe_assets_xray::ogf::{
    mt_type, vertex_format_info, OgfFile, OgfVertices, VertexFormatInfo,
};
use gwe_assets_xray::{
    BoundsSource, CformMesh, DdsFormatClass, LevelBounds, MaterialResolver, VisualBounds,
};
use gwe_render::{
    MaterialBatch, WorldBlendMode, WorldBumpEncoding, WorldMesh, WorldTexture, WORLD_NO_TEXTURE,
    WORLD_VERTEX_FLOATS,
};

use crate::level::VisualDrawRef;

/// Radius (m) around the focus centre the collider overlay covers.
pub const DEFAULT_COLLIDER_RADIUS: f32 = 25.0;
/// Maximum number of unique collider edges drawn by the overlay.
pub const COLLIDER_EDGE_BUDGET: usize = 20_000;
/// Half width (m) of one collider line quad.
pub const COLLIDER_LINE_WIDTH: f32 = 0.02;
/// Offset (m) of the quads to both sides of the collider surface (depth test).
pub const COLLIDER_DEPTH_OFFSET: f32 = 0.02;
/// RGBA colour of the collider lines (`rgb(0.1, 1.0, 0.3)`).
pub const COLLIDER_COLOR: [u8; 4] = [26, 255, 76, 255];
/// Upper bound of placed spawn objects (protects against broken spawns).
pub const MAX_STATIC_OBJECTS: usize = 50_000;

/// Options of the static geometry pass (`level::LoadOptions`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StaticOptions {
    /// Load and draw the spawn objects (`--no-statics` turns it off).
    pub statics: bool,
    pub prop_doors: bool,
    pub probe_box: Option<u32>,
    pub probe_boxes: bool,
    /// Append the `level.cform` debug overlay (`--draw-colliders`).
    pub draw_colliders: bool,
    /// PBR-lite THM bump / specular conversion of the static materials
    /// (`--no-pbr` turns it off; default on).
    pub pbr: bool,
}

impl Default for StaticOptions {
    fn default() -> Self {
        Self {
            statics: true,
            prop_doors: false,
            probe_box: None,
            probe_boxes: false,
            draw_colliders: false,
            pbr: true,
        }
    }
}

/// Statistics and timings of the static geometry pass.
#[derive(Clone, Debug, Default)]
pub struct StaticStats {
    pub spawn: Option<SpawnFile>,
    pub spawn_objects: usize,
    pub with_visual: usize,
    /// Distinct OGF models successfully decoded.
    pub models_resolved: usize,
    /// Distinct OGF models that failed to load/decode.
    pub models_failed: usize,
    /// Spawn objects placed into the world buffers.
    pub objects_placed: usize,
    /// Spawn objects skipped (no visual, failed model, limits).
    pub objects_skipped: usize,
    pub textures_loaded: usize,
    pub textures_missing: usize,
    pub vertices: usize,
    pub indices: usize,
    pub triangles: usize,
    pub batches: usize,
    pub visuals: usize,
    /// `(spawn_id, visual id)` of every placed static visual (spawn order
    /// per part): lets gameplay map `level.spawn` objects to cull records.
    pub spawn_visuals: Vec<(u32, u32)>,
    pub(crate) door_boxes: HashMap<u32, [f32; 6]>,
    pub collider_edges: usize,
    pub collider_triangles: usize,
    pub collider_vertices: usize,
    pub load_ms: f64,
}

/// `Fmatrix::setHPB(h, p, b)` (`xrMiscMath/matrix.cpp`) as a column-vector
/// `Mat4`: the local `i`/`j`/`k` axes are the columns of the rotation, the
/// translation goes into the last column. X-Ray transforms row vectors
/// (`v * M`), which is the transpose of this matrix.
pub fn hpb_matrix(position: [f32; 3], angle: [f32; 3]) -> Mat4 {
    let (h, p, b) = (angle[1], angle[0], angle[2]);
    let (sh, ch) = h.sin_cos();
    let (sp, cp) = p.sin_cos();
    let (sb, cb) = b.sin_cos();
    let cc = ch * cb;
    let cs = ch * sb;
    let sc = sh * cb;
    let ss = sh * sb;
    let i = Vec3::new(cc - sp * ss, -cp * sb, sp * cs + sc);
    let j = Vec3::new(sp * sc + cs, cp * cb, ss - sp * cc);
    let k = Vec3::new(-cp * sh, sp, cp * ch);
    let c = Vec3::from_array(position);
    Mat4::from_cols(i.extend(0.0), j.extend(0.0), k.extend(0.0), c.extend(1.0))
}

/// Clean one LTX value: trim whitespace and surrounding double quotes.
fn clean_ltx_value(raw: &str) -> String {
    let v = raw.trim();
    let v = v.trim_matches('"').trim();
    v.to_owned()
}

/// Virtual path (`meshes/<path>.ogf`) of a config `visual` value.
pub fn visual_virtual_path(visual: &str) -> Option<String> {
    let v = clean_ltx_value(visual);
    if v.is_empty() {
        return None;
    }
    let mut p = v.replace('\\', "/").to_ascii_lowercase();
    while let Some(rest) = p.strip_prefix('/') {
        p = rest.to_owned();
    }
    if p.is_empty() {
        return None;
    }
    if p.ends_with(".ogf") || p.ends_with(".ogm") {
        if p.ends_with(".ogm") {
            return None;
        }
    } else {
        p.push_str(".ogf");
    }
    Some(format!("meshes/{p}"))
}

/// Normalise an OGF texture name (lowercase, forward slashes, no extension).
fn normalize_texture_name(raw: &str) -> String {
    let v = clean_ltx_value(raw).replace('\\', "/").to_ascii_lowercase();
    let v = v.trim_start_matches('/');
    let v = v.strip_suffix(".dds").unwrap_or(v);
    v.to_owned()
}

/// Virtual path (`textures/<name>.dds`) of a normalised texture name.
pub fn texture_virtual_path(name: &str) -> String {
    format!("textures/{name}.dds")
}

/// Blend mode implied by an OGF `OGF_TEXTURE` shader name
/// (`models\model_aref` -> alpha test, `models\window` -> alpha blend).
pub fn blend_of_ogf_shader(shader: &str) -> WorldBlendMode {
    let n = shader.trim().replace('/', "\\").to_ascii_lowercase();
    let last = n.rsplit('\\').next().unwrap_or(n.as_str());
    if last.contains("aref") || last.contains("atoc") {
        WorldBlendMode::AlphaTest
    } else if last == "window" || last.contains("glass") || last.contains("trans") {
        WorldBlendMode::AlphaBlend
    } else if last == "add" || last.contains("xadd") || last.contains("glow") {
        WorldBlendMode::Additive
    } else {
        WorldBlendMode::Opaque
    }
}

/// Normalised finite float or `fallback`.
fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

/// Valid unit-ish normal; zero/garbage normals become `+Y`.
fn sane_normal(n: [f32; 3]) -> [f32; 3] {
    let len_sq = n[0] * n[0] + n[1] * n[1] + n[2] * n[2];
    if n.iter().all(|c| c.is_finite()) && len_sq > 1e-8 {
        n
    } else {
        [0.0, 1.0, 0.0]
    }
}

/// Section name -> resolved `visual` value, indexed from `configs/**/*.ltx`.
struct SectionIndex {
    visuals: HashMap<String, String>,
    files_scanned: usize,
    files_parsed: usize,
    ms: f64,
}

fn collect_ltx_files(dir: &Path, root: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let p = e.path();
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir {
            collect_ltx_files(&p, root, out);
        } else if p
            .extension()
            .and_then(|s| s.to_str())
            .map_or(false, |s| s.eq_ignore_ascii_case("ltx"))
        {
            if let Ok(rel) = p.strip_prefix(root) {
                out.push((rel.to_string_lossy().replace('\\', "/"), p));
            }
        }
    }
}

/// Scans `configs/**/*.ltx` for the wanted section names and resolves each
/// section's `visual` key (with `#include` and `[section]:base` inheritance,
/// as `gwe_assets::LtxDocument` does for the engine).
fn resolve_section_visuals(root: &AssetRoot, wanted: &HashSet<String>) -> SectionIndex {
    let t = Instant::now();
    let mut index = SectionIndex {
        visuals: HashMap::new(),
        files_scanned: 0,
        files_parsed: 0,
        ms: 0.0,
    };
    if wanted.is_empty() {
        index.ms = t.elapsed().as_secs_f64() * 1000.0;
        return index;
    }
    let configs = root.root_path().join("configs");
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_ltx_files(&configs, root.root_path(), &mut files);
    index.files_scanned = files.len();
    // Fast pass: only files that contain a wanted section header are
    // candidates; each candidate remembers the wanted sections it defines so
    // sections already resolved are not parsed again (hundreds of smart
    // terrain configs all define `[smart_terrain]`).
    let mut candidates: Vec<(String, String, Vec<String>)> = Vec::new();
    for (rel, path) in &files {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        // Byte-level header scan: no text decode for the ~3000 config files,
        // only the few candidate files are decoded and parsed below.
        let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let mut hits: Vec<String> = Vec::new();
        for raw_line in body.split(|&b| b == b'\n') {
            let mut line = raw_line;
            while let Some((&b, rest)) = line.split_first() {
                if b == b' ' || b == b'\t' || b == b'\r' {
                    line = rest;
                } else {
                    break;
                }
            }
            if line.first() != Some(&b'[') {
                continue;
            }
            let Some(close) = line.iter().position(|&b| b == b']') else {
                continue;
            };
            let name_bytes = &line[1..close];
            let mut s = 0usize;
            let mut e = name_bytes.len();
            while s < e && (name_bytes[s] as char).is_ascii_whitespace() {
                s += 1;
            }
            while e > s && (name_bytes[e - 1] as char).is_ascii_whitespace() {
                e -= 1;
            }
            if s >= e {
                continue;
            }
            let name = String::from_utf8_lossy(&name_bytes[s..e]).to_ascii_lowercase();
            if wanted.contains(&name) && !hits.contains(&name) {
                hits.push(name);
            }
        }
        if !hits.is_empty() {
            candidates.push((rel.clone(), decode_text(&bytes), hits));
        }
    }
    let mut done: HashSet<String> = HashSet::new();
    for (rel, text, hits) in &candidates {
        if hits.iter().all(|h| done.contains(h)) {
            continue;
        }
        let base_dir = rel.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let doc = LtxDocument::parse_with_root(text, root, base_dir);
        index.files_parsed += 1;
        for sec in doc.sections() {
            if !wanted.contains(&sec.name) {
                continue;
            }
            if index.visuals.contains_key(&sec.name) {
                continue;
            }
            if let Some(v) = sec.get("visual") {
                let v = clean_ltx_value(v);
                if !v.is_empty() {
                    index.visuals.insert(sec.name.clone(), v);
                    done.insert(sec.name.clone());
                }
            }
        }
        // Sections without a `visual` here stay unresolved so a later file
        // that merges the same section name (X-Ray merges sections across
        // config files) can still supply it.
        let _ = hits;
    }
    index.ms = t.elapsed().as_secs_f64() * 1000.0;
    index
}

/// Layout of a static OGF vertex: resolved by the shared descriptor in
/// `gwe_assets_xray::ogf` so the parser and the decoder agree on stride and
/// field offsets.
fn static_vertex_layout(verts: &OgfVertices) -> Result<VertexFormatInfo, String> {
    vertex_format_info(verts.format).map_err(|reason| format!("{reason} [{}]", verts.format_name))
}

/// Decodes an OGF vertex buffer into `pos(3) normal(3) uv(2)` floats per
/// vertex (8 floats, local model space).
///
/// The declared format and the payload length are validated before the first
/// field read: truncated or unknown payloads are a diagnostic error, never an
/// out-of-bounds panic.
fn decode_static_vertices(verts: &OgfVertices) -> Result<Vec<f32>, String> {
    let layout = static_vertex_layout(verts)?;
    let count = verts.count as usize;
    if count == 0 {
        return Ok(Vec::new());
    }
    let stride = layout.stride;
    let need = count.checked_mul(stride).ok_or_else(|| {
        format!(
            "vertex count {count} * stride {stride} overflows ({})",
            verts.format_name
        )
    })?;
    if verts.raw.len() < need {
        return Err(format!(
            "truncated vertex payload: {} bytes for {count} vertices of {stride} bytes ({}, format 0x{:08X})",
            verts.raw.len(),
            verts.format_name,
            verts.format
        ));
    }
    if layout.pos + 12 > stride {
        return Err(format!(
            "vertex format 0x{:08X} position offset {} does not fit stride {stride} ({})",
            verts.format, layout.pos, verts.format_name
        ));
    }
    let cap = count
        .checked_mul(8)
        .ok_or_else(|| format!("vertex count {count} * 8 overflows"))?;
    let mut out = Vec::with_capacity(cap);
    for i in 0..count {
        let b = &verts.raw[i * stride..i * stride + stride];
        let f = |off: usize| -> f32 {
            match b.get(off..off + 4) {
                Some(s) => f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
                None => 0.0,
            }
        };
        let pos = [f(layout.pos), f(layout.pos + 4), f(layout.pos + 8)];
        let n = match layout.nrm {
            Some(o) if o + 12 <= stride => sane_normal([f(o), f(o + 4), f(o + 8)]),
            _ => [0.0, 1.0, 0.0],
        };
        let uv = match layout.uv {
            Some(o) if o + 8 <= stride => [finite_or(f(o), 0.0), finite_or(f(o + 4), 0.0)],
            _ => [0.0, 0.0],
        };
        out.extend_from_slice(&[
            finite_or(pos[0], 0.0),
            finite_or(pos[1], 0.0),
            finite_or(pos[2], 0.0),
            n[0],
            n[1],
            n[2],
            uv[0],
            uv[1],
        ]);
    }
    Ok(out)
}

/// Decodes a 16-bit index window `[start, start + count)` of `raw` into
/// triangle indices; triangles referencing a vertex `>= vertex_limit` are
/// dropped. The window was validated on the raw buffer before any triangle
/// was removed, so its offset is never shifted by earlier drops.
fn decode_static_indices_window(
    raw: &[u8],
    start: usize,
    count: usize,
    vertex_limit: usize,
) -> (Vec<u32>, u32) {
    let avail = raw.len() / 2;
    let start = start.min(avail);
    let count = count.min(avail - start) / 3 * 3;
    let vc = vertex_limit as u32;
    let mut out = Vec::with_capacity(count);
    let mut dropped = 0u32;
    if vc == 0 {
        return (out, (count / 3) as u32);
    }
    for tri in raw[start * 2..(start + count) * 2].chunks_exact(6) {
        let a = u16::from_le_bytes([tri[0], tri[1]]) as u32;
        let b = u16::from_le_bytes([tri[2], tri[3]]) as u32;
        let c = u16::from_le_bytes([tri[4], tri[5]]) as u32;
        if a < vc && b < vc && c < vc {
            out.push(a);
            out.push(b);
            out.push(c);
        } else {
            dropped += 1;
        }
    }
    (out, dropped)
}

/// Whether a static OGF node type selects its geometry through slide windows
/// (`OGF_SWIDATA`): `MT_PROGRESSIVE` (same rule as the level path) and
/// `MT_SKELETON_GEOMDEF_PM` children that end up in static models (explicit
/// policy, matching the npc loader). Every other type draws its whole index
/// buffer.
fn static_node_uses_swi(vtype: u8) -> bool {
    matches!(
        vtype,
        mt_type::MT_PROGRESSIVE | mt_type::MT_SKELETON_GEOMDEF_PM
    )
}

/// One texture/blend group of a decoded OGF model.
#[derive(Clone, Debug)]
struct ModelPart {
    /// Normalised raw texture name (`prop/prop_box_3`), empty = stub.
    texture: String,
    blend: WorldBlendMode,
    /// `pos(3) normal(3) uv(2)` floats per vertex, model space.
    verts: Vec<f32>,
    indices: Vec<u32>,
}

/// A decoded static OGF model (all inline geometry of the visual and its
/// children, model space, bind pose).
#[derive(Clone, Debug, Default)]
struct StaticModel {
    parts: Vec<ModelPart>,
    aabb: Option<([f32; 3], [f32; 3])>,
    door_box: Option<(Mat4, Vec3)>,
    vtype: u8,
    vertices: u32,
    triangles: u32,
    dropped_triangles: u32,
    warnings: Vec<String>,
}

mod geometry_cache;

fn door_box(ogf: &OgfFile, bytes: &[u8]) -> Option<(Mat4, Vec3)> {
    use gwe_assets_xray::ogf::{self, BonePrimitive};
    if !ogf.ikdata.iter().any(|bone| bone.joint_type == 2) {
        return None;
    }
    let raw = gwe_assets_xray::chunk::chunk_data(bytes, ogf::chunk_id::OGF_S_IKDATA, "door")
        .ok()??;
    let shapes = ogf::bone_primitives(raw, ogf.bones.len()).ok()?;
    let mut solid = shapes.iter().enumerate().filter(|(_, (shape, flags))| {
        *flags == 0 && *shape != BonePrimitive::None
    });
    let (index, (shape, _)) = solid.next()?;
    let BonePrimitive::Box { basis, center, half } = *shape else {
        return None;
    };
    if solid.next().is_some() || !shape.valid() || ogf.ikdata[index].joint_type != 2 {
        return None;
    }
    let skeleton = gwe_anim::Skeleton::from_ogf(ogf).ok()?;
    if skeleton.bind_source() != gwe_anim::BindPoseSource::IkData {
        return None;
    }
    let [x, y, z] = basis.map(|axis| Vec3::from_array(axis).extend(0.));
    let transform = skeleton.bind_global(index)
        * Mat4::from_cols(x, y, z, Vec3::from_array(center).extend(1.));
    Some((transform, Vec3::from_array(half)))
}

fn collect_ogf_parts(
    node: &OgfFile,
    inherited: Option<&(String, WorldBlendMode)>,
    model: &mut StaticModel,
    amin: &mut [f32; 3],
    amax: &mut [f32; 3],
) {
    for w in &node.warnings {
        model.warnings.push(format!("{}: {w}", node.header.type_name()));
    }
    let own_tex = node.texture.as_ref().map(|t| {
        let name = t
            .textures
            .first()
            .map(|s| normalize_texture_name(s))
            .unwrap_or_default();
        (name, blend_of_ogf_shader(&t.shader))
    });
    let tex = own_tex.as_ref().or(inherited).cloned();
    if let (Some(v), Some(idx)) = (&node.vertices, &node.indices) {
        match decode_static_vertices(v) {
            Ok(verts) => {
                let vcount = verts.len() / 8;
                let node_vtype = node.header.vtype;
                // Usable indices of the raw buffer: the slide window is
                // validated against it before any triangle is dropped, so its
                // offset is never shifted by earlier drops.
                let raw_count = (idx.raw.len() / 2).min(idx.count as usize);
                let window = if static_node_uses_swi(node_vtype) {
                    match node.swi.as_ref().filter(|s| !s.sw.is_empty()) {
                        None => {
                            model.warnings.push(format!(
                                "{}: slide-window data is missing; geometry skipped",
                                node.header.type_name()
                            ));
                            None
                        }
                        Some(swi) => {
                            let view = gwe_assets_xray::SwiIndexView {
                                indices: &idx.raw,
                                index_count: raw_count,
                                vertex_count: vcount,
                            };
                            match gwe_assets_xray::select_swi_window(&swi.sw, &view) {
                                Ok(sel) => {
                                    for (lod, e) in &sel.rejected {
                                        model.warnings.push(format!(
                                            "{}: slide window {lod} rejected: {e}",
                                            node.header.type_name()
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
                                    model.warnings.push(format!(
                                        "{}: no valid slide window ({reasons}); geometry skipped",
                                        node.header.type_name()
                                    ));
                                    None
                                }
                            }
                        }
                    }
                } else {
                    // Windowless node type (ordinary static / skeleton ST):
                    // the whole index buffer is the active range.
                    Some((0, raw_count, vcount))
                };
                if let Some((start, count, vlimit)) = window {
                    let (indices, dropped) =
                        decode_static_indices_window(&idx.raw, start, count, vlimit);
                    model.dropped_triangles += dropped;
                    if vcount > 0 && !indices.is_empty() {
                        let (tex_name, blend) = match &tex {
                            Some((n, b)) => (n.clone(), *b),
                            None => (String::new(), WorldBlendMode::Opaque),
                        };
                        for i in 0..vcount {
                            let p = &verts[i * 8..i * 8 + 8];
                            for c in 0..3 {
                                amin[c] = amin[c].min(p[c]);
                                amax[c] = amax[c].max(p[c]);
                            }
                        }
                        let part = match model
                            .parts
                            .iter_mut()
                            .position(|p| p.texture == tex_name && p.blend == blend)
                        {
                            Some(pi) => &mut model.parts[pi],
                            None => {
                                model.parts.push(ModelPart {
                                    texture: tex_name,
                                    blend,
                                    verts: Vec::new(),
                                    indices: Vec::new(),
                                });
                                model.parts.last_mut().unwrap()
                            }
                        };
                        let base = (part.verts.len() / 8) as u32;
                        part.verts.extend_from_slice(&verts);
                        part.indices.extend(indices.iter().map(|&i| base + i));
                        model.vertices += vcount as u32;
                        model.triangles += indices.len() as u32 / 3;
                    }
                }
            }
            Err(e) => model
                .warnings
                .push(format!("{}: {e}", node.header.type_name())),
        }
    } else if node.vertices.is_some() || node.indices.is_some() {
        model
            .warnings
            .push("node has only half of the vertex/index buffers".to_string());
    }
    for child in &node.children {
        collect_ogf_parts(child, tex.as_ref(), model, amin, amax);
    }
}

/// Decodes the static mesh of a parsed OGF (`OgfFile`) into model space.
fn decode_ogf_model(ogf: &OgfFile) -> Result<StaticModel, String> {
    let mut model = StaticModel {
        vtype: ogf.header.vtype,
        ..Default::default()
    };
    let mut amin = [f32::INFINITY; 3];
    let mut amax = [f32::NEG_INFINITY; 3];
    collect_ogf_parts(ogf, None, &mut model, &mut amin, &mut amax);
    if model.parts.is_empty() {
        return Err(format!(
            "no static geometry decoded ({} warnings{})",
            model.warnings.len(),
            model
                .warnings
                .first()
                .map(|w| format!(": {w}"))
                .unwrap_or_default()
        ));
    }
    let hmin = ogf.header.bbox_min;
    let hmax = ogf.header.bbox_max;
    let header_ok = hmin.iter().chain(hmax.iter()).all(|v| v.is_finite())
        && hmin[0] <= hmax[0]
        && hmin[1] <= hmax[1]
        && hmin[2] <= hmax[2]
        && (hmax[0] - hmin[0]).abs() + (hmax[1] - hmin[1]).abs() + (hmax[2] - hmin[2]).abs() > 0.0;
    model.aabb = if header_ok {
        Some((hmin, hmax))
    } else if model.vertices > 0
        && amin.iter().chain(amax.iter()).all(|v| v.is_finite())
        && amin[0] <= amax[0]
        && amin[1] <= amax[1]
        && amin[2] <= amax[2]
    {
        Some((amin, amax))
    } else {
        None
    };
    Ok(model)
}

/// World-space AABB of a model-space box transformed by `mat`.
fn transform_aabb(mat: &Mat4, lo: [f32; 3], hi: [f32; 3]) -> [f32; 6] {
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for ix in 0..2 {
        for iy in 0..2 {
            for iz in 0..2 {
                let p = mat.transform_point3(Vec3::new(
                    if ix == 0 { lo[0] } else { hi[0] },
                    if iy == 0 { lo[1] } else { hi[1] },
                    if iz == 0 { lo[2] } else { hi[2] },
                ));
                min[0] = min[0].min(p.x);
                min[1] = min[1].min(p.y);
                min[2] = min[2].min(p.z);
                max[0] = max[0].max(p.x);
                max[1] = max[1].max(p.y);
                max[2] = max[2].max(p.z);
            }
        }
    }
    [min[0], min[1], min[2], max[0], max[1], max[2]]
}

/// Loaded static textures: raw OGF texture name -> index in `textures`
/// (`None` = missing/failed, resolved to the shared grey stub).
struct TextureCache {
    cancel: crate::startup::Cancel,
    bias: u32,
    map: HashMap<String, Option<u32>>,
    /// PBR-lite material parameters of each static texture (from its THM;
    /// default = no bump / no specular).
    pbr: HashMap<String, StaticPbr>,
    stub: Option<u32>,
    loaded: usize,
    missing: usize,
}

/// PBR-lite parameters of one static texture: THM bump map slot + encoding
/// and the specular weight / gloss exponent.
#[derive(Clone, Copy, Debug)]
struct StaticPbr {
    bump: u32,
    bump_strength: f32,
    bump_encoding: WorldBumpEncoding,
    specular: f32,
    gloss: f32,
}

impl Default for StaticPbr {
    fn default() -> Self {
        Self {
            bump: WORLD_NO_TEXTURE,
            bump_strength: 0.0,
            bump_encoding: WorldBumpEncoding::Rgb,
            specular: 0.0,
            gloss: 8.0,
        }
    }
}

impl TextureCache {
    fn new() -> Self {
        Self {
            cancel: Default::default(),
            bias: 0,
            map: HashMap::new(),
            pbr: HashMap::new(),
            stub: None,
            loaded: 0,
            missing: 0,
        }
    }

    fn stub_index(&mut self, textures: &mut Vec<WorldTexture>) -> u32 {
        if let Some(i) = self.stub {
            return i;
        }
        let i = textures.len() as u32;
        textures.push(WorldTexture::rgba8(2, 2, vec![190u8; 2 * 2 * 4]));
        self.stub = Some(i);
        i
    }

    fn resolve(&mut self, root: &AssetRoot, raw_name: &str, textures: &mut Vec<WorldTexture>) -> u32 {
        if raw_name.is_empty() {
            return self.stub_index(textures);
        }
        if let Some(&cached) = self.map.get(raw_name) {
            return match cached {
                Some(i) => i,
                None => self.stub_index(textures),
            };
        }
        let path = texture_virtual_path(raw_name);
        let res = match crate::level::load_static_texture(root, &path, &self.cancel, self.bias) {
            Ok(tex) => {
                let i = textures.len() as u32;
                textures.push(tex);
                self.loaded += 1;
                Some(i)
            }
            Err(_) => {
                self.missing += 1;
                None
            }
        };
        self.map.insert(raw_name.to_owned(), res);
        match res {
            Some(i) => i,
            None => self.stub_index(textures),
        }
    }

    /// Resolves the THM PBR-lite parameters of one static texture (`pbr ==
    /// false` = `--no-pbr`): the bump / normal map DDS is loaded into
    /// `textures` through the same cache. Cached per texture name.
    fn pbr_of(
        &mut self,
        root: &AssetRoot,
        level_name: &str,
        raw_name: &str,
        pbr: bool,
        textures: &mut Vec<WorldTexture>,
    ) -> StaticPbr {
        if !pbr || raw_name.is_empty() {
            return StaticPbr::default();
        }
        if let Some(&cached) = self.pbr.get(raw_name) {
            return cached;
        }
        let mut out = StaticPbr::default();
        let resolver = MaterialResolver::new(root);
        if let Some(thm) = resolver.resolve(raw_name, level_name).thm {
            let w = thm.material_weight.unwrap_or(0.0);
            if w.is_finite() && w > 0.01 {
                out.specular = w.clamp(0.0, 1.0);
                out.gloss = match thm.material.unwrap_or(0) {
                    0 => 8.0,
                    1 => 24.0,
                    2 => 96.0,
                    _ => 32.0,
                };
            }
            let mode_used = matches!(thm.bump_mode, Some(2) | Some(3));
            let name = thm
                .bump_name
                .as_deref()
                .map(str::trim)
                .filter(|s| mode_used && !s.is_empty())
                .or_else(|| {
                    thm.ext_normal_map_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                });
            if let Some(bname) = name {
                let br = resolver.resolve(bname, level_name);
                let enc = match br.dds.as_ref().map(|d| d.format_class) {
                    Some(DdsFormatClass::Bc2) | Some(DdsFormatClass::Bc3) => {
                        Some(WorldBumpEncoding::Alpha)
                    }
                    Some(DdsFormatClass::Bc5) => Some(WorldBumpEncoding::TwoChannel),
                    Some(DdsFormatClass::Bc4) => None,
                    _ => Some(WorldBumpEncoding::Rgb),
                };
                if br.exists {
                    if let (Some(_path), Some(enc)) = (&br.texture_path, enc) {
                        let norm = normalize_texture_name(bname);
                        if !norm.is_empty() {
                            if let Some(&cached) = self.map.get(&norm) {
                                if let Some(i) = cached {
                                    out.bump = i;
                                    out.bump_strength = 1.0;
                                    out.bump_encoding = enc;
                                }
                            } else {
                                let resolved = self.resolve(root, &norm, textures);
                                if resolved != self.stub.unwrap_or(u32::MAX) {
                                    out.bump = resolved;
                                    out.bump_strength = 1.0;
                                    out.bump_encoding = enc;
                                } else {
                                    // A failed decode leaves the slot off, not
                                    // the grey base stub.
                                    out.bump = WORLD_NO_TEXTURE;
                                }
                            }
                        }
                    }
                }
            }
        }
        self.pbr.insert(raw_name.to_owned(), out);
        out
    }
}

/// A part instance whose indices were appended to a material bucket: turned
/// into a `VisualBounds` + `VisualDrawRef` once the buckets become batches.
struct PendingVisual {
    blend: WorldBlendMode,
    texture: String,
    start: u32,
    count: u32,
    aabb: [f32; 6],
    vtype: u8,
    /// Owning `level.spawn` object (for the `spawn_id -> visual` map).
    spawn_id: u32,
}

/// Appends visual bounds + draw record for one visual id if the level has a
/// visual draw map (`cull_map`), or nothing (full-batch fallback).
#[allow(clippy::too_many_arguments)]
fn push_visual(
    cull_map: bool,
    bounds: &mut LevelBounds,
    draws: &mut Vec<VisualDrawRef>,
    batch: u16,
    index_start: u32,
    index_count: u32,
    aabb: [f32; 6],
    vtype: u8,
    source: BoundsSource,
) -> bool {
    if !cull_map || index_count == 0 {
        return false;
    }
    let vid = bounds.visuals.len() as u32;
    let min = [aabb[0], aabb[1], aabb[2]];
    let max = [aabb[3], aabb[4], aabb[5]];
    let center = [
        (min[0] + max[0]) * 0.5,
        (min[1] + max[1]) * 0.5,
        (min[2] + max[2]) * 0.5,
    ];
    let radius = 0.5
        * ((max[0] - min[0]).powi(2) + (max[1] - min[1]).powi(2) + (max[2] - min[2]).powi(2))
            .sqrt();
    bounds.visuals.push(VisualBounds {
        visual: vid,
        vtype,
        shader_id: 0,
        min,
        max,
        center,
        radius,
        sector: None,
        batch: None,
        index_count,
        source,
    });
    draws.push(VisualDrawRef {
        visual: vid,
        batch,
        index_start,
        index_count,
    });
    true
}

fn prop_visual(packet: &[u8]) -> Option<String> {
    for prefix in [br"dynamics\door\".as_slice(), br"dynamics\equipment_cache\".as_slice()] {
        if let Some(start) = packet.windows(prefix.len()).position(|v| v == prefix) {
            let tail = &packet[start + prefix.len()..];
            let end = tail.iter().position(|&b| b == 0)?;
            if (1..=128).contains(&end) && tail[..end].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
                return Some(String::from_utf8_lossy(&packet[start..start + prefix.len() + end]).replace('\\', "/"));
            }
        }
    }
    None
}

#[test]
fn prop_visual_prefers_named_assets_without_traversal() {
    assert_eq!(prop_visual(b"\0dynamics\\equipment_cache\\equipment_box_02_case\0").as_deref(),
        Some("dynamics/equipment_cache/equipment_box_02_case"));
    assert_eq!(prop_visual(b"dynamics\\door\\left_1\0").as_deref(), Some("dynamics/door/left_1"));
    assert_eq!(prop_visual(b"dynamics\\door\\..\\bad\0"), None);
    assert_eq!(prop_visual(b"dynamics\\door\\truncated"), None);
}

/// Appends the spawn static objects of `level_name` to the level buffers.
#[allow(clippy::too_many_arguments)]
fn append_spawn_statics(
    root: &AssetRoot,
    registry: &gwe_items::ItemRegistry,
    cancel: &crate::startup::Cancel,
    bias: u32,
    level_name: &str,
    underground: bool,
    mesh: &mut WorldMesh,
    textures: &mut Vec<WorldTexture>,
    batches: &mut Vec<MaterialBatch>,
    bounds: &mut LevelBounds,
    draws: &mut Vec<VisualDrawRef>,
    cull_map: bool,
    pbr: bool,
    prop_doors: bool,
    probe_box: Option<u32>,
    probe_boxes: bool,
    stats: &mut StaticStats,
    report: &mut Vec<String>,
) -> Result<(), String> {
    let spawn_path = format!("levels/{level_name}/level.spawn");
    let spawn_bytes = match cancel.read(root, &spawn_path) {
        Ok(b) => b,
        Err(e) => {
            report.push(format!(
                "statics: {spawn_path} not readable ({e}) — no spawn objects"
            ));
            return Ok(());
        }
    };
    let spawn = SpawnFile::parse_level_spawn(&spawn_bytes)
        .map_err(|e| format!("{spawn_path}: {e}"))?;
    // A section can point to an invisible interaction box. Prefer the
    // individual spawn visual for the movable model and its collider.
    let mut prop_models = HashMap::new();
    if prop_doors {
        let chunks = gwe_assets_xray::chunk::read_chunks_bounded(&spawn_bytes, 1_000_000)
            .map_err(|e| e.to_string())?;
        for ch in chunks.into_iter().filter(|ch| !ch.compressed) {
            if let Some(model) = prop_visual(&spawn_bytes[ch.offset..ch.end()]) {
                prop_models.insert(ch.id, model);
            }
        }
    }
    drop(spawn_bytes);
    let spawn = stats.spawn.insert(spawn);
    stats.spawn_objects = spawn.objects.len();
    let t_all = Instant::now();

    // --- config sections -> `visual` -------------------------------------
    let wanted: HashSet<String> = spawn
        .objects
        .iter()
        .map(|o| o.section.to_ascii_lowercase())
        .collect();
    let index = if let Some(db) = registry.configs().filter(|db| !db.is_empty()) {
        let time = Instant::now();
        let mut visuals = HashMap::new();
        for section in &wanted {
            if let Some(name) = db.value(section, "visual").filter(|v| !v.is_empty()) {
                visuals.insert(section.clone(), name.to_owned());
            }
        }
        SectionIndex {
            visuals, files_scanned: db.stats().files_scanned, files_parsed: db.stats().files_parsed,
            ms: time.elapsed().as_secs_f64() * 1000.,
        }
    } else {
        // Standalone diagnostics may supply loose files without system.ltx.
        resolve_section_visuals(root, &wanted)
    };

    // --- geometry / textures ---------------------------------------------
    let mut geometry_hits = 0;
    let mut models: HashMap<String, Result<std::sync::Arc<StaticModel>, String>> = HashMap::new();
    let mut failed_logged = 0usize;
    let mut tc = TextureCache::new();
    tc.cancel = cancel.clone();
    tc.bias = bias;
    let mut buckets: HashMap<(WorldBlendMode, String), Vec<u32>> = HashMap::new();
    let mut pending: Vec<PendingVisual> = Vec::new();
    let mut placed_vertices = 0usize;
    let mut placed_indices = 0usize;

    // A single contiguous dynamic vertex span keeps unrelated static
    // triangles in the ray tracing acceleration structure.
    let mut ordered = Vec::new();
    if prop_doors {
        ordered.extend(spawn.objects.iter());
        let configs = registry.configs();
        ordered.sort_by_cached_key(|o| {
            let class = configs.and_then(|db| db.value(&o.section, "class"));
            crate::moving_prop::priority(&o.section, &o.name, class).unwrap_or(3)
        });
    }
    // Sample the original level only. Props must never shadow their own probe.
    let lighting = underground.then(|| gwe_render::renderer::prop_lighting(mesh, textures, batches));
    for (i, original) in spawn.objects.iter().enumerate() {
        let obj = ordered.get(i).copied().unwrap_or(original);
        cancel.check()?;
        if stats.objects_placed >= MAX_STATIC_OBJECTS {
            break;
        }
        let section = obj.section.to_ascii_lowercase();
        // Some levels bake the visible chest into the level and only
        // supply a transparent interaction volume in the spawn packet.
        let probe = (probe_boxes || probe_box == Some(obj.spawn_id)) && section == "inventory_box";
        let visual = if probe {
            Some("dynamics/box/box_paper")
        } else {
            prop_models.get(&obj.spawn_id).or_else(|| index.visuals.get(&section)).map(String::as_str)
        };
        let Some(visual) = visual else {
            stats.objects_skipped += 1;
            continue;
        };
        stats.with_visual += 1;
        let Some(ogf_path) = visual_virtual_path(visual) else {
            stats.objects_skipped += 1;
            continue;
        };
        // Model cache: decode each OGF once.
        if !models.contains_key(&ogf_path) {
            let res = geometry_cache::load(root, &ogf_path, &mut geometry_hits);
            match &res {
                Ok(m) => {
                    stats.models_resolved += 1;
                    for w in m.warnings.iter().take(1) {
                        if failed_logged < 4 {
                            report.push(format!("  statics warning: {ogf_path}: {w}"));
                            failed_logged += 1;
                        }
                    }
                }
                Err(e) => {
                    stats.models_failed += 1;
                    if failed_logged < 4 {
                        report.push(format!("  statics model failed: {ogf_path}: {e}"));
                        failed_logged += 1;
                    }
                }
            }
            models.insert(ogf_path.clone(), res);
        }
        let model = match models.get(&ogf_path) {
            Some(Ok(m)) => m,
            _ => {
                stats.objects_skipped += 1;
                continue;
            }
        };
        let Some((lo, hi)) = model.aabb else {
            stats.objects_skipped += 1;
            continue;
        };
        let mut position = obj.position;
        if probe { position[1] += 0.65; }
        let mat = hpb_matrix(position, obj.angle);
        let light = lighting.as_ref().map_or([0.; 2], |probe| probe(position));
        let aabb = transform_aabb(&mat, lo, hi);
        let mut any_part = false;
        for part in &model.parts {
            if part.indices.is_empty() || part.verts.len() < 8 {
                continue;
            }
            let vcount = part.verts.len() / 8;
            let base_vertex = (mesh.vertices.len() / WORLD_VERTEX_FLOATS) as u32;
            mesh.vertices.reserve(vcount * WORLD_VERTEX_FLOATS);
            for v in part.verts.chunks_exact(8) {
                let p = mat.transform_point3(Vec3::new(v[0], v[1], v[2]));
                let n = mat.transform_vector3(Vec3::new(v[3], v[4], v[5]));
                let n = if n.length_squared() > 1e-12 {
                    n.normalize()
                } else {
                    Vec3::Y
                };
                mesh.vertices.extend_from_slice(&[
                    p.x, p.y, p.z, v[6], v[7], n.x, n.y, n.z, light[0], light[1],
                ]);
            }
            let key = (part.blend, part.texture.clone());
            let bucket = buckets.entry(key.clone()).or_default();
            let start = bucket.len() as u32;
            bucket.extend(part.indices.iter().map(|&i| base_vertex + i));
            let count = bucket.len() as u32 - start;
            pending.push(PendingVisual {
                blend: key.0,
                texture: key.1,
                start,
                count,
                aabb,
                vtype: model.vtype,
                spawn_id: obj.spawn_id,
            });
            placed_vertices += vcount;
            placed_indices += part.indices.len();
            any_part = true;
        }
        if any_part {
            stats.objects_placed += 1;
            if prop_doors && crate::moving_prop::priority(&obj.section, &obj.name, None) == Some(0) {
                if let Some((shape, half)) = model.door_box {
                    stats.door_boxes.insert(
                        obj.spawn_id,
                        transform_aabb(&(mat * shape), (-half).to_array(), half.to_array()),
                    );
                }
            }
        } else {
            stats.objects_skipped += 1;
        }
    }

    // --- material batches (one per texture + blend mode) ------------------
    let mut keys: Vec<(WorldBlendMode, String)> = buckets
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, _)| k.clone())
        .collect();
    keys.sort();
    let mut final_of: HashMap<(WorldBlendMode, String), (u16, u32)> = HashMap::new();
    for key in &keys {
        let Some(indices) = buckets.get(key) else {
            continue;
        };
        if batches.len() > u16::MAX as usize {
            return Err(format!(
                "level '{level_name}': too many material batches for the static objects"
            ));
        }
        let texture = tc.resolve(root, &key.1, textures);
        let mat = tc.pbr_of(root, level_name, &key.1, pbr, textures);
        let index_start = mesh.indices.len() as u32;
        mesh.indices.extend_from_slice(indices);
        let batch_index = batches.len() as u16;
        batches.push(MaterialBatch {
            index_start,
            index_count: indices.len() as u32,
            texture,
            lightmap: WORLD_NO_TEXTURE,
            hemi: WORLD_NO_TEXTURE,
            detail: WORLD_NO_TEXTURE,
            detail_scale: 0.0,
            blend: key.0,
            lightmap_base_uv: false,
            bump: mat.bump,
            bump_strength: mat.bump_strength,
            bump_encoding: mat.bump_encoding,
            specular: mat.specular,
            gloss: mat.gloss,
            water: false,
            seasonal_leaves: false,
            winter_leaves: Default::default(),
            tree_wind: false,
        });
        final_of.insert(key.clone(), (batch_index, index_start));
        stats.batches += 1;
    }

    // --- culling records (one visual per placed part) --------------------
    for pv in &pending {
        let Some(&(batch, batch_start)) = final_of.get(&(pv.blend, pv.texture.clone())) else {
            continue;
        };
        if push_visual(
            cull_map,
            bounds,
            draws,
            batch,
            batch_start + pv.start,
            pv.count,
            pv.aabb,
            pv.vtype,
            BoundsSource::OgfHeader,
        ) {
            stats.visuals += 1;
            // The visual id just appended (== index of the new last bounds).
            if let Some(vid) = bounds.visuals.last().map(|b| b.visual) {
                stats.spawn_visuals.push((pv.spawn_id, vid));
            }
        }
    }

    geometry_cache::report(geometry_hits, models.len());
    stats.vertices = placed_vertices;
    stats.indices = placed_indices;
    stats.triangles = placed_indices / 3;
    stats.textures_loaded = tc.loaded;
    stats.textures_missing = tc.missing;
    let ms = t_all.elapsed().as_secs_f64() * 1000.0;
    let line = format!(
        "statics: {} spawn objects, {} with visual, {} models resolved ({} failed), {} textures ({} missing), {} triangles ({} vertices, {} visuals), {} batches | config index {} files scanned / {} parsed in {:.1} ms, load {:.1} ms",
        stats.spawn_objects,
        stats.with_visual,
        stats.models_resolved,
        stats.models_failed,
        tc.loaded + tc.stub.map_or(0, |_| 1),
        tc.missing,
        stats.triangles,
        stats.vertices,
        stats.visuals,
        stats.batches,
        index.files_scanned,
        index.files_parsed,
        index.ms,
        ms
    );
    report.push(line.clone());
    log::info!("{line}");
    Ok(())
}

/// Collects unique collider edges near `center`: `(u, v, face normal)` with
/// `u < v`. Stops at `budget` edges.
fn collect_collider_edges(
    cf: &CformMesh,
    center: [f32; 3],
    radius: f32,
    budget: usize,
) -> (Vec<(u32, u32, [f32; 3])>, u32) {
    let c = Vec3::from_array(center);
    let r2 = radius * radius;
    let mut seen: HashSet<(u32, u32)> = HashSet::new();
    let mut edges: Vec<(u32, u32, [f32; 3])> = Vec::new();
    let mut faces_near = 0u32;
    let verts = &cf.vertices;
    for face in &cf.faces {
        if edges.len() >= budget {
            break;
        }
        let [ia, ib, ic] = face.v;
        let (Some(pa), Some(pb), Some(pc)) = (
            verts.get(ia as usize),
            verts.get(ib as usize),
            verts.get(ic as usize),
        ) else {
            continue;
        };
        let va = Vec3::from_array(*pa);
        let vb = Vec3::from_array(*pb);
        let vc = Vec3::from_array(*pc);
        let mut near = false;
        for p in [va, vb, vc] {
            if (p - c).length_squared() <= r2 {
                near = true;
                break;
            }
        }
        if !near {
            for (p, q) in [(va, vb), (vb, vc), (vc, va)] {
                if ((p + q) * 0.5 - c).length_squared() <= r2 {
                    near = true;
                    break;
                }
            }
        }
        if !near {
            continue;
        }
        faces_near += 1;
        let n = (vb - va).cross(vc - va);
        let n = if n.length_squared() > 1e-12 {
            n.normalize().to_array()
        } else {
            [0.0, 1.0, 0.0]
        };
        for (u, v) in [(ia, ib), (ib, ic), (ic, ia)] {
            if u == v {
                continue;
            }
            if edges.len() >= budget {
                break;
            }
            let key = if u < v { (u, v) } else { (v, u) };
            if seen.insert(key) {
                edges.push((key.0, key.1, n));
            }
        }
    }
    (edges, faces_near)
}

/// Builds the collider overlay geometry: two thin quads per edge (offset to
/// both sides of the collider surface). Returns `(verts, indices, aabb)`.
fn build_collider_geometry(
    cf: &CformMesh,
    edges: &[(u32, u32, [f32; 3])],
) -> (Vec<f32>, Vec<u32>, [f32; 6]) {
    let mut verts: Vec<f32> = Vec::with_capacity(edges.len() * 8 * WORLD_VERTEX_FLOATS);
    let mut indices: Vec<u32> = Vec::with_capacity(edges.len() * 12);
    let mut min = [f32::INFINITY; 3];
    let mut max = [f32::NEG_INFINITY; 3];
    for &(u, v, n) in edges {
        let (Some(&pu), Some(&pv)) = (cf.vertices.get(u as usize), cf.vertices.get(v as usize))
        else {
            continue;
        };
        let p0 = Vec3::from_array(pu);
        let p1 = Vec3::from_array(pv);
        let d = p1 - p0;
        let len = d.length();
        if len < 1e-4 {
            continue;
        }
        let dir = d / len;
        let nrm = Vec3::from_array(n);
        let mut side = nrm.cross(dir);
        if side.length_squared() < 1e-8 {
            side = dir.cross(Vec3::Y);
        }
        if side.length_squared() < 1e-8 {
            side = Vec3::X;
        }
        let side = side.normalize() * COLLIDER_LINE_WIDTH;
        for sign in [1.0f32, -1.0f32] {
            let off = nrm * (COLLIDER_DEPTH_OFFSET * sign);
            let a = p0 - side + off;
            let b = p0 + side + off;
            let c = p1 + side + off;
            let e = p1 - side + off;
            let base = (verts.len() / WORLD_VERTEX_FLOATS) as u32;
            for p in [a, b, c, e] {
                verts.extend_from_slice(&[
                    p.x, p.y, p.z, 0.0, 0.0, nrm.x, nrm.y, nrm.z, 0.0, 0.0,
                ]);
                min[0] = min[0].min(p.x);
                min[1] = min[1].min(p.y);
                min[2] = min[2].min(p.z);
                max[0] = max[0].max(p.x);
                max[1] = max[1].max(p.y);
                max[2] = max[2].max(p.z);
            }
            indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        }
    }
    if min[0] > max[0] {
        min = [0.0; 3];
        max = [0.0; 3];
    }
    (verts, indices, [min[0], min[1], min[2], max[0], max[1], max[2]])
}

/// Appends the `level.cform` debug overlay (`--draw-colliders`).
#[allow(clippy::too_many_arguments)]
fn append_colliders(
    cf: &CformMesh,
    center: [f32; 3],
    mesh: &mut WorldMesh,
    textures: &mut Vec<WorldTexture>,
    batches: &mut Vec<MaterialBatch>,
    bounds: &mut LevelBounds,
    draws: &mut Vec<VisualDrawRef>,
    cull_map: bool,
    stats: &mut StaticStats,
    report: &mut Vec<String>,
) {
    let t = Instant::now();
    let (edges, faces_near) =
        collect_collider_edges(cf, center, DEFAULT_COLLIDER_RADIUS, COLLIDER_EDGE_BUDGET);
    let (verts, local_indices, aabb) = build_collider_geometry(cf, &edges);
    let tris = local_indices.len() / 3;
    let vcount = verts.len() / WORLD_VERTEX_FLOATS;
    if tris > 0 && !verts.is_empty() {
        let tex_index = textures.len() as u32;
        textures.push(WorldTexture::rgba8(1, 1, COLLIDER_COLOR.to_vec()));
        let base = (mesh.vertices.len() / WORLD_VERTEX_FLOATS) as u32;
        mesh.vertices.extend_from_slice(&verts);
        let index_start = mesh.indices.len() as u32;
        mesh.indices
            .extend(local_indices.iter().map(|&i| base + i));
        let batch_index = batches.len() as u16;
        batches.push(MaterialBatch {
            index_start,
            index_count: local_indices.len() as u32,
            texture: tex_index,
            lightmap: WORLD_NO_TEXTURE,
            hemi: WORLD_NO_TEXTURE,
            detail: WORLD_NO_TEXTURE,
            detail_scale: 0.0,
            blend: WorldBlendMode::Additive,
            lightmap_base_uv: false,
            ..MaterialBatch::default()
        });
        stats.collider_edges = edges.len();
        stats.collider_triangles = tris;
        stats.collider_vertices = vcount;
        if push_visual(
            cull_map,
            bounds,
            draws,
            batch_index,
            index_start,
            local_indices.len() as u32,
            aabb,
            0,
            BoundsSource::Vertices,
        ) {
            stats.visuals += 1;
        }
    }
    let ms = t.elapsed().as_secs_f64() * 1000.0;
    let line = format!(
        "colliders: {} edges (limit {}), {} triangles ({} vertices, radius {:.0} m around ({:.1}, {:.1}, {:.1}), {} faces near, {} of {} cform faces) | {:.1} ms",
        edges.len(),
        COLLIDER_EDGE_BUDGET,
        tris,
        vcount,
        DEFAULT_COLLIDER_RADIUS,
        center[0],
        center[1],
        center[2],
        faces_near,
        faces_near,
        cf.faces.len(),
        ms
    );
    report.push(line.clone());
    log::info!("{line}");
}

/// Appends the spawn static objects and/or the collider overlay to the loaded
/// level buffers (`mesh`, `textures`, `batches`) and to its culling records
/// (`bounds`, `draws`). Never fails the level load: errors are reported and
/// the pass is skipped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn append_to_level(
    root: &AssetRoot,
    registry: &gwe_items::ItemRegistry,
    cancel: &crate::startup::Cancel,
    bias: u32,
    level_name: &str,
    underground: bool,
    opts: StaticOptions,
    cform: Option<&CformMesh>,
    focus_center: [f32; 3],
    mesh: &mut WorldMesh,
    textures: &mut Vec<WorldTexture>,
    batches: &mut Vec<MaterialBatch>,
    bounds: &mut LevelBounds,
    draws: &mut Vec<VisualDrawRef>,
    report: &mut Vec<String>,
) -> StaticStats {
    let t0 = Instant::now();
    let mut stats = StaticStats::default();
    // A level without a visual draw map (fallback VB/IB pairing) draws every
    // batch unculled; keep statics in that mode (no partial visual map).
    let cull_map = !draws.is_empty() && !bounds.visuals.is_empty();
    if opts.statics {
        if let Err(e) = append_spawn_statics(
            root, registry, cancel, bias, level_name, underground, mesh, textures, batches, bounds, draws, cull_map, opts.pbr, opts.prop_doors, opts.probe_box, opts.probe_boxes, &mut stats,
            report,
        ) {
            log::warn!("statics: {e}");
            report.push(format!("statics: disabled ({e})"));
        }
    } else {
        report.push("statics: disabled (--no-statics)".to_string());
    }
    if opts.draw_colliders {
        match cform {
            Some(cf) => append_colliders(
                cf, focus_center, mesh, textures, batches, bounds, draws, cull_map, &mut stats,
                report,
            ),
            None => report.push("colliders: no level.cform mesh loaded — skipped".to_string()),
        }
    }
    stats.load_ms = t0.elapsed().as_secs_f64() * 1000.0;
    stats
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_assets_xray::ogf::{
        OGF_VERTEXFORMAT_FVF_1L, OGF_VERTEXFORMAT_FVF_2L, OGF_VERTEXFORMAT_FVF_3L,
        OGF_VERTEXFORMAT_FVF_4L, OGF_VERTEXFORMAT_FVF_NL,
    };
    use gwe_assets_xray::ogf::OgfTexture;
    use gwe_assets_xray::level::CformFace;
    use gwe_assets_xray::ogf::{OgfHeader, OgfIndices};
    use gwe_assets_xray::CformMesh;

    const ROOT: &str = r"D:\Games\GlobalWarRust";

    fn approx(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn hpb_matrix_matches_xray_set_hpb() {
        // Identity.
        let m = hpb_matrix([0.0; 3], [0.0; 3]);
        for (c, e) in m.to_cols_array().iter().zip([
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
        ]) {
            assert!(approx(*c, e), "identity column {c} != {e}");
        }
        // h = pi/2 (yaw): local +X -> world +Z, local +Z -> world -X.
        let m = hpb_matrix([1.0, 2.0, 3.0], [0.0, std::f32::consts::FRAC_PI_2, 0.0]);
        let x = m.transform_point3(Vec3::X);
        assert!(approx(x.x, 1.0) && approx(x.y, 2.0) && approx(x.z, 4.0), "{x:?}");
        let z = m.transform_point3(Vec3::Z);
        assert!(approx(z.x, 0.0) && approx(z.y, 2.0) && approx(z.z, 3.0), "{z:?}");
        // Reference values of `Fmatrix::setHPB(0.5, 0.25, 0.125)`: columns are
        // the X-Ray rows i/j/k of the rotation.
        let m = hpb_matrix([0.0; 3], [0.25, 0.5, 0.125]);
        let cols = m.to_cols_array_2d();
        let i = [0.855947479f32, -0.120798898, 0.502753955];
        let j = [0.227098700f32, 0.961352645, -0.155651127];
        let k = [-0.464521360f32, 0.247403959, 0.850300645];
        for (col, exp) in [i, j, k].iter().enumerate() {
            for r in 0..3 {
                assert!(
                    approx(cols[col][r], exp[r]),
                    "col {col} row {r}: {} != {}",
                    cols[col][r],
                    exp[r]
                );
            }
        }
        // X-Ray spawn angles are (pitch, heading, bank): `setXYZ(angle)` is
        // `setHPB(angle.y, angle.x, angle.z)`.
        let a = [0.25f32, 0.5, 0.125];
        let hpb = hpb_matrix([4.0, 5.0, 6.0], a);
        assert!(approx(hpb.w_axis.x, 4.0) && approx(hpb.w_axis.y, 5.0) && approx(hpb.w_axis.z, 6.0));
        // Rotating a vector keeps its length.
        let v = Vec3::new(0.3, 0.8, -0.5);
        let n = hpb.transform_vector3(v);
        assert!(approx(n.length(), v.length()), "{} != {}", n.length(), v.length());
        // Rotation columns are unit axes: local +Y maps to the expected column.
        let up = hpb.transform_vector3(Vec3::Y);
        assert!(approx(up.x, 0.227098700) && approx(up.y, 0.961352645) && approx(up.z, -0.155651127));
    }

    #[test]
    fn visual_and_texture_paths_normalise() {
        assert_eq!(
            visual_virtual_path("dynamics\\box\\box_paper.ogf").as_deref(),
            Some("meshes/dynamics/box/box_paper.ogf")
        );
        assert_eq!(
            visual_virtual_path("  \"dynamics\\weapons\\wpn_ammo\\ammo_9x18_pmm\" ").as_deref(),
            Some("meshes/dynamics/weapons/wpn_ammo/ammo_9x18_pmm.ogf")
        );
        assert_eq!(visual_virtual_path(""), None);
        assert_eq!(visual_virtual_path("   "), None);
        assert_eq!(texture_virtual_path("prop/prop_box_3"), "textures/prop/prop_box_3.dds");
        assert_eq!(normalize_texture_name(" Glow\\Glow_Ghost "), "glow/glow_ghost");
        assert_eq!(normalize_texture_name("prop/box.dds"), "prop/box");
    }

    #[test]
    fn ogf_shader_blend_classification() {
        assert_eq!(blend_of_ogf_shader("models\\model"), WorldBlendMode::Opaque);
        assert_eq!(blend_of_ogf_shader("models\\weapons"), WorldBlendMode::Opaque);
        assert_eq!(blend_of_ogf_shader("models\\model_aref"), WorldBlendMode::AlphaTest);
        assert_eq!(blend_of_ogf_shader("models\\window"), WorldBlendMode::AlphaBlend);
        assert_eq!(blend_of_ogf_shader("models\\glow_add"), WorldBlendMode::Additive);
    }

    #[test]
    fn static_vertices_and_indices_decode() {
        // FVF 0x112: pos(12) normal(12) uv(8), 32 bytes/vertex.
        let mut raw = Vec::new();
        for (p, n, uv) in [
            ([1.0f32, 2.0, 3.0], [0.0f32, 1.0, 0.0], [0.25f32, 0.5]),
            ([4.0, 5.0, 6.0], [1.0, 0.0, 0.0], [0.75, 1.0]),
            ([7.0, 8.0, 9.0], [0.0, 0.0, 1.0], [0.0, 0.0]),
        ] {
            for v in p.iter().chain(n.iter()).chain(uv.iter()) {
                raw.extend_from_slice(&v.to_le_bytes());
            }
        }
        let verts = OgfVertices {
            format: 0x112,
            count: 3,
            stride: 32,
            format_name: "FVF 0x112 (32B)".to_string(),
            raw: raw.clone(),
        };
        let layout = static_vertex_layout(&verts).expect("layout");
        assert_eq!((layout.stride, layout.pos, layout.nrm, layout.uv), (32, 0, Some(12), Some(24)));
        let out = decode_static_vertices(&verts).expect("decode");
        assert_eq!(out.len(), 3 * 8);
        assert_eq!(&out[0..8], &[1.0, 2.0, 3.0, 0.0, 1.0, 0.0, 0.25, 0.5]);
        assert_eq!(&out[8..16], &[4.0, 5.0, 6.0, 1.0, 0.0, 0.0, 0.75, 1.0]);
        // Truncated payload is an error.
        let bad = OgfVertices {
            count: 4,
            raw: raw.clone(),
            ..verts.clone()
        };
        assert!(decode_static_vertices(&bad).is_err());
        // Unsupported declaration is an error.
        let bad_fmt = OgfVertices {
            format: 0,
            count: 1,
            stride: 0,
            raw: vec![0u8; 4],
            format_name: "?".to_string(),
        };
        assert!(decode_static_vertices(&bad_fmt).is_err());

        // Indices: 2 valid triangles out of 3, one out of range.
        let mut iraw = Vec::new();
        for i in [0u16, 1, 2, 1, 2, 0, 0, 1, 9] {
            iraw.extend_from_slice(&i.to_le_bytes());
        }
        let idx = OgfIndices { count: 9, raw: iraw };
        let (out, dropped) = decode_static_indices_window(&idx.raw, 0, 9, 3);
        assert_eq!(out, vec![0, 1, 2, 1, 2, 0]);
        assert_eq!(dropped, 1);
        let (_, dropped) = decode_static_indices_window(&idx.raw, 0, 9, 0);
        assert_eq!(dropped, 3);
        // A window offset is applied to the raw buffer, never to an array
        // shortened by earlier dropped triangles.
        let (out, dropped) = decode_static_indices_window(&idx.raw, 3, 3, 3);
        assert_eq!(out, vec![1, 2, 0]);
        assert_eq!(dropped, 0);
    }

    #[test]
    fn skeleton_vertex_formats_decode_rest_pose() {
        // 1L: P(0) N(12) T(24) B(36) uv(48) bone(56), stride 60.
        let mut raw = vec![0u8; 60];
        for (i, v) in [1.5f32, 2.5, 3.5].iter().enumerate() {
            raw[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [0.0f32, 1.0, 0.0].iter().enumerate() {
            raw[12 + i * 4..16 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        for (i, v) in [0.3f32, 0.7].iter().enumerate() {
            raw[48 + i * 4..52 + i * 4].copy_from_slice(&v.to_le_bytes());
        }
        let verts = OgfVertices {
            format: OGF_VERTEXFORMAT_FVF_1L,
            count: 1,
            stride: 60,
            format_name: "skel 1L".to_string(),
            raw,
        };
        let out = decode_static_vertices(&verts).expect("1L");
        assert_eq!(&out[0..8], &[1.5, 2.5, 3.5, 0.0, 1.0, 0.0, 0.3, 0.7]);
    }

    #[test]
    fn ogf_model_decodes_parts_and_aabb() {
        let mut raw = Vec::new();
        let corners = [
            [0.0f32, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [0.0, 2.0, 0.0],
        ];
        for p in corners {
            for v in p.iter().chain([0.0f32, 1.0, 0.0].iter()).chain([0.0f32, 0.0].iter()) {
                raw.extend_from_slice(&v.to_le_bytes());
            }
        }
        let mut iraw = Vec::new();
        for i in [0u16, 1, 2] {
            iraw.extend_from_slice(&i.to_le_bytes());
        }
        let child = OgfFile {
            header: OgfHeader {
                vtype: mt_type::MT_NORMAL,
                ..Default::default()
            },
            texture: Some(OgfTexture {
                textures: vec!["Prop\\Prop_Box_3".to_string()],
                shader: "models\\model".to_string(),
                ..Default::default()
            }),
            vertices: Some(OgfVertices {
                format: 0x112,
                count: 3,
                stride: 32,
                format_name: "FVF".to_string(),
                raw,
            }),
            indices: Some(OgfIndices { count: 3, raw: iraw }),
            ..Default::default()
        };
        let root = OgfFile {
            header: OgfHeader {
                vtype: mt_type::MT_SKELETON_RIGID,
                bbox_min: [0.0, 0.0, 0.0],
                bbox_max: [1.0, 2.0, 0.0],
                ..Default::default()
            },
            children: vec![child],
            ..Default::default()
        };
        let model = decode_ogf_model(&root).expect("model");
        assert_eq!(model.parts.len(), 1);
        assert_eq!(model.parts[0].texture, "prop/prop_box_3");
        assert_eq!(model.parts[0].blend, WorldBlendMode::Opaque);
        assert_eq!(model.parts[0].verts.len() / 8, 3);
        assert_eq!(model.parts[0].indices, vec![0, 1, 2]);
        assert_eq!(model.vertices, 3);
        assert_eq!(model.triangles, 1);
        assert_eq!(model.aabb, Some(([0.0, 0.0, 0.0], [1.0, 2.0, 0.0])));
        assert_eq!(model.vtype, mt_type::MT_SKELETON_RIGID);
    }

    /// Static SWI path: the slide window is validated against the raw index
    /// buffer (offset not shifted by dropped triangles), an invalid first
    /// window falls through to the next valid one, and out-of-bounds window
    /// indices or missing SWI data skip the part instead of drawing the whole
    /// buffer.
    #[test]
    fn static_swi_windows_validate_on_raw_indices_and_refuse_invalid() {
        use gwe_assets_xray::ogf::{FSlideWindow, FSlideWindowItem};
        fn node(vtype: u8, sw: Option<Vec<FSlideWindow>>) -> OgfFile {
            // 4 vertices, 2 triangles: the first references vertex 3 (outside
            // a 3-vertex window), the second uses vertices 0..3.
            let mut raw = Vec::new();
            for i in 0..4 {
                let p = [i as f32, 0.0, 0.0];
                for v in p
                    .iter()
                    .chain([0.0f32, 1.0, 0.0].iter())
                    .chain([0.0f32, 0.0].iter())
                {
                    raw.extend_from_slice(&v.to_le_bytes());
                }
            }
            let mut iraw = Vec::new();
            for i in [0u16, 1, 3, 0, 1, 2] {
                iraw.extend_from_slice(&i.to_le_bytes());
            }
            OgfFile {
                header: OgfHeader {
                    vtype,
                    ..Default::default()
                },
                texture: Some(OgfTexture {
                    textures: vec!["prop/prop_box".to_string()],
                    shader: "models\\model".to_string(),
                    ..Default::default()
                }),
                vertices: Some(OgfVertices {
                    format: 0x112,
                    count: 4,
                    stride: 32,
                    format_name: "FVF".to_string(),
                    raw,
                }),
                indices: Some(OgfIndices { count: 6, raw: iraw }),
                swi: sw.map(|sw| FSlideWindowItem {
                    reserved: [0; 4],
                    sw,
                }),
                ..Default::default()
            }
        }
        // Window offset 3 selects the second triangle from the raw buffer; the
        // first triangle (out-of-range index 3 for a 3-vertex window) is
        // outside the window and must not shift the offset.
        let w = FSlideWindow {
            offset: 3,
            num_tris: 1,
            num_verts: 3,
        };
        let model =
            decode_ogf_model(&node(mt_type::MT_PROGRESSIVE, Some(vec![w]))).expect("model");
        assert_eq!(model.parts.len(), 1);
        assert_eq!(model.parts[0].indices, vec![0, 1, 2]);
        assert_eq!(model.triangles, 1);
        assert_eq!(model.dropped_triangles, 0);
        // First window out of range, second valid: the valid one is used.
        let bad = FSlideWindow {
            offset: 100,
            num_tris: 1,
            num_verts: 3,
        };
        let model = decode_ogf_model(&node(mt_type::MT_PROGRESSIVE, Some(vec![bad, w])))
            .expect("model");
        assert_eq!(model.parts[0].indices, vec![0, 1, 2]);
        assert!(
            model.warnings.iter().any(|l| l.contains("slide window 0 rejected")),
            "{:?}",
            model.warnings
        );
        // Window index equal to `num_verts` -> no valid window -> the model is
        // refused with the reason, never drawn whole.
        let over = FSlideWindow {
            offset: 0,
            num_tris: 1,
            num_verts: 3,
        };
        let err = decode_ogf_model(&node(mt_type::MT_PROGRESSIVE, Some(vec![over])))
            .expect_err("no valid window");
        assert!(err.contains("no valid slide window"), "{err}");
        assert!(
            err.contains("index 3 is not below its 3 vertices"),
            "{err}"
        );
        // Missing SWI data on a windowed type -> refused with a diagnostic.
        let err = decode_ogf_model(&node(mt_type::MT_PROGRESSIVE, None))
            .expect_err("missing SWI data");
        assert!(err.contains("slide-window data is missing"), "{err}");
        // MT_SKELETON_GEOMDEF_PM child gets the same windowed policy ...
        let model =
            decode_ogf_model(&node(mt_type::MT_SKELETON_GEOMDEF_PM, Some(vec![w])))
                .expect("model");
        assert_eq!(model.parts[0].indices, vec![0, 1, 2]);
        // ... while an ordinary static type ignores SWI and draws the whole
        // index buffer.
        let model = decode_ogf_model(&node(mt_type::MT_NORMAL, Some(vec![w]))).expect("model");
        assert_eq!(model.parts[0].indices, vec![0, 1, 3, 0, 1, 2]);
        assert_eq!(model.dropped_triangles, 0);
    }

    /// Vertex formats covered by plan 81 G1: skeleton 1L..4L / NL in both
    /// constant and legacy literal encodings, plus a static FVF declaration.
    const VERTEX_FORMATS: [(u32, usize); 10] = [
        (OGF_VERTEXFORMAT_FVF_1L, 60),
        (1, 60),
        (OGF_VERTEXFORMAT_FVF_2L, 64),
        (2, 64),
        (OGF_VERTEXFORMAT_FVF_3L, 70),
        (3, 70),
        (OGF_VERTEXFORMAT_FVF_4L, 76),
        (4, 76),
        (OGF_VERTEXFORMAT_FVF_NL, 56),
        (0x112, 32),
    ];

    fn fill_vertex(format: u32, raw: &mut [u8], i: usize, pos: [f32; 3], uv: [f32; 2]) {
        let info = vertex_format_info(format).expect("format info");
        let base = i * info.stride;
        let b = &mut raw[base..base + info.stride];
        for (k, v) in pos.iter().enumerate() {
            b[info.pos + k * 4..info.pos + k * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        if let Some(n) = info.nrm {
            for (k, v) in [0.0f32, 1.0, 0.0].iter().enumerate() {
                b[n + k * 4..n + k * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        if let Some(u) = info.uv {
            for (k, v) in uv.iter().enumerate() {
                b[u + k * 4..u + k * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
    }

    fn test_ogf_node(tex: &str, format: u32, count: u32, raw: Vec<u8>, indices: &[u16]) -> OgfFile {
        let mut iraw = Vec::new();
        for i in indices {
            iraw.extend_from_slice(&i.to_le_bytes());
        }
        OgfFile {
            header: OgfHeader {
                vtype: mt_type::MT_SKELETON_GEOMDEF_ST,
                ..Default::default()
            },
            texture: Some(OgfTexture {
                textures: vec![tex.to_string()],
                shader: "models\\model".to_string(),
                ..Default::default()
            }),
            vertices: Some(OgfVertices {
                format,
                count,
                stride: 0,
                format_name: format!("test 0x{format:08X}"),
                raw,
            }),
            indices: Some(OgfIndices {
                count: indices.len() as u32,
                raw: iraw,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn truncated_vertex_slice_errors_without_panicking() {
        // Plan 81 G1 reproduction: 1L, 3 vertices, 24 bytes instead of 180,
        // with the stale `stride` fallback set to 8 (the old decoder picked
        // it up and indexed `pos + 8` inside an 8-byte slice).
        let fixture = OgfVertices {
            format: 1,
            count: 3,
            stride: 8,
            format_name: "skel 1L".to_string(),
            raw: vec![0u8; 24],
        };
        let err = decode_static_vertices(&fixture).expect_err("short 1L slice");
        assert!(err.contains("truncated") && err.contains("60") && err.contains("24"), "{err}");

        for (format, stride) in VERTEX_FORMATS {
            let count = 3u32;
            let exact = count as usize * stride;
            for len in [0usize, 1, 8, 24, exact - 1] {
                let verts = OgfVertices {
                    format,
                    count,
                    stride: 8,
                    format_name: format!("test 0x{format:08X}"),
                    raw: vec![0u8; len],
                };
                let err = decode_static_vertices(&verts)
                    .expect_err(&format!("0x{format:08X} len {len} must fail"));
                assert!(
                    err.contains("truncated") && err.contains(&format!("{count}")),
                    "0x{format:08X} len {len}: {err}"
                );
            }
        }

        // Huge counter with a tiny payload: diagnostic error, no allocation.
        let huge = OgfVertices {
            format: OGF_VERTEXFORMAT_FVF_1L,
            count: u32::MAX,
            stride: 8,
            format_name: "huge".to_string(),
            raw: vec![0u8; 8],
        };
        assert!(decode_static_vertices(&huge).is_err());

        // Unknown declaration / FVF without position bits.
        for format in [0u32, 0x040] {
            let bad = OgfVertices {
                format,
                count: 1,
                stride: 32,
                format_name: "?".to_string(),
                raw: vec![0u8; 32],
            };
            assert!(decode_static_vertices(&bad).is_err(), "0x{format:08X}");
        }
    }

    #[test]
    fn exact_vertex_slices_decode_all_formats_including_negative_positions() {
        for (format, stride) in VERTEX_FORMATS {
            let count = 2u32;
            let exact = count as usize * stride;
            // Extra trailing bytes must not change the format-defined stride.
            let mut raw = vec![0u8; exact + 7];
            fill_vertex(format, &mut raw, 0, [-1.0, 2.0, 3.5], [0.25, 0.5]);
            fill_vertex(format, &mut raw, 1, [4.0, 5.0, 6.0], [0.75, 1.0]);
            let verts = OgfVertices {
                format,
                count,
                stride: stride as u32,
                format_name: format!("test 0x{format:08X}"),
                raw,
            };
            let out = decode_static_vertices(&verts)
                .unwrap_or_else(|e| panic!("0x{format:08X}: {e}"));
            assert_eq!(out.len(), 16, "0x{format:08X}");
            assert_eq!(
                &out[0..8],
                &[-1.0, 2.0, 3.5, 0.0, 1.0, 0.0, 0.25, 0.5],
                "0x{format:08X}"
            );
            assert_eq!(
                &out[8..16],
                &[4.0, 5.0, 6.0, 0.0, 1.0, 0.0, 0.75, 1.0],
                "0x{format:08X}"
            );
        }
    }

    #[test]
    fn defective_ogf_node_is_skipped_between_valid_nodes() {
        let mut raw_a = vec![0u8; 3 * 32];
        for i in 0..3 {
            fill_vertex(0x112, &mut raw_a, i, [i as f32, 0.0, 0.0], [0.0, 0.0]);
        }
        let ok_a = test_ogf_node("tex_a", 0x112, 3, raw_a, &[0, 1, 2]);
        let bad = test_ogf_node("tex_bad", 1, 3, vec![0u8; 24], &[0, 1, 2]);
        let mut raw_c = vec![0u8; 2 * 60];
        fill_vertex(OGF_VERTEXFORMAT_FVF_1L, &mut raw_c, 0, [0.0, 0.0, 0.0], [0.0, 0.0]);
        fill_vertex(OGF_VERTEXFORMAT_FVF_1L, &mut raw_c, 1, [1.0, 0.0, 0.0], [1.0, 0.0]);
        let ok_c = test_ogf_node("tex_c", OGF_VERTEXFORMAT_FVF_1L, 2, raw_c, &[0, 1, 1]);
        let header = OgfHeader {
            vtype: mt_type::MT_HIERRARHY,
            bbox_min: [0.0, 0.0, 0.0],
            bbox_max: [2.0, 1.0, 1.0],
            ..Default::default()
        };
        let root = OgfFile {
            header,
            children: vec![ok_a, bad, ok_c],
            ..Default::default()
        };
        let model = decode_ogf_model(&root).expect("valid children still decode");
        assert_eq!(model.parts.len(), 2);
        let total_verts: usize = model.parts.iter().map(|p| p.verts.len() / 8).sum();
        assert_eq!(total_verts, 5);
        assert_eq!(model.vertices, 5);
        assert_eq!(model.triangles, 2);
        assert!(
            model
                .warnings
                .iter()
                .any(|w| w.contains("truncated vertex payload") && w.contains("MT_SKELETON_GEOMDEF_ST")),
            "warnings: {:?}",
            model.warnings
        );

        // A model with only defective geometry fails with a diagnostic.
        let bad_root = OgfFile {
            header,
            children: vec![test_ogf_node("tex_bad", 1, 3, vec![0u8; 24], &[0, 1, 2])],
            ..Default::default()
        };
        let err = decode_ogf_model(&bad_root).expect_err("no geometry");
        assert!(err.contains("no static geometry decoded") && err.contains("truncated"), "{err}");

        // Parse-level warnings of a node (e.g. rejected OGF_VERTICES chunk)
        // are surfaced in the model diagnostic too.
        let mut parsed_node = test_ogf_node("tex_x", 0x112, 0, Vec::new(), &[]);
        parsed_node.vertices = None;
        parsed_node
            .warnings
            .push("OGF_VERTICES: truncated vertex payload".to_string());
        let warn_root = OgfFile {
            header,
            children: vec![parsed_node],
            ..Default::default()
        };
        let err = decode_ogf_model(&warn_root).expect_err("no geometry");
        assert!(err.contains("OGF_VERTICES"), "{err}");
    }

    #[test]
    fn real_static_ogf_counts_are_unchanged() {
        const OGF: &str = r"D:\Games\GlobalWarRust\gamedata\meshes\dynamics\box\box_paper.ogf";
        if !Path::new(OGF).exists() {
            eprintln!("skip: {OGF} is not present");
            return;
        }
        let data = std::fs::read(OGF).expect("read box_paper.ogf");
        let ogf = OgfFile::parse(&data).expect("parse box_paper.ogf");
        assert!(ogf.warnings.is_empty(), "parse warnings: {:?}", ogf.warnings);
        assert!(ogf.vertices.is_none(), "geometry lives in the child node");
        let model = decode_ogf_model(&ogf).expect("decode box_paper.ogf");
        assert_eq!(model.parts.len(), 1);
        assert_eq!(model.parts[0].texture, "prop/prop_box_3");
        assert_eq!(model.parts[0].blend, WorldBlendMode::Opaque);
        assert_eq!(model.parts[0].verts.len() / 8, 138);
        assert_eq!(model.parts[0].indices.len(), 372);
        assert_eq!(model.vertices, 138);
        assert_eq!(model.triangles, 124);
        assert_eq!(model.dropped_triangles, 0);
        assert_eq!(model.vtype, mt_type::MT_SKELETON_RIGID);
        assert!(model.aabb.is_some());
    }

    #[test]
    fn world_aabb_of_rotated_model() {
        // Unit box rotated yaw 90 deg around the Y axis at position (10, 0, 0):
        // the box [0..1]x[0..1]x[0..2] becomes [-2..0]x[0..1]x[0..1].
        let m = hpb_matrix([10.0, 0.0, 0.0], [0.0, std::f32::consts::FRAC_PI_2, 0.0]);
        let a = transform_aabb(&m, [0.0, 0.0, 0.0], [1.0, 1.0, 2.0]);
        let exp = [8.0, 0.0, 0.0, 10.0, 1.0, 1.0];
        for i in 0..6 {
            assert!(approx(a[i], exp[i]), "aabb[{i}] {} != {}", a[i], exp[i]);
        }
    }

    #[test]
    fn collider_edges_radius_and_budget() {
        // Two triangles: one at the origin (inside radius 5), one 100 m away.
        let cf = CformMesh {
            version: 4,
            declared_verts: 6,
            declared_faces: 2,
            aabb: [-100.0, -1.0, -1.0, 10.0, 1.0, 1.0],
            vertices: vec![
                [0.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [0.0, 0.0, 1.0],
                [100.0, 0.0, 0.0],
                [101.0, 0.0, 0.0],
                [100.0, 0.0, 1.0],
            ],
            faces: vec![
                CformFace { v: [0, 1, 2], material: 0, suppress_shadows: false, suppress_wm: false, sector: 0 },
                CformFace { v: [3, 4, 5], material: 0, suppress_shadows: false, suppress_wm: false, sector: 0 },
            ],
            trailing_bytes: 0,
        };
        let (edges, faces) = collect_collider_edges(&cf, [0.0; 3], 5.0, 100);
        assert_eq!(faces, 1);
        assert_eq!(edges.len(), 3);
        // Canonical vertex order (u < v).
        assert!(edges.iter().all(|&(u, v, _)| u < v));
        // Budget caps the edge count.
        let (edges, _) = collect_collider_edges(&cf, [0.0; 3], 5.0, 2);
        assert_eq!(edges.len(), 2);
        // No faces in radius -> nothing.
        let (edges, faces) = collect_collider_edges(&cf, [500.0, 0.0, 0.0], 5.0, 100);
        assert!(edges.is_empty() && faces == 0);
    }

    #[test]
    fn collider_geometry_counts_and_depth_offsets() {
        let cf = CformMesh {
            version: 4,
            declared_verts: 3,
            declared_faces: 1,
            aabb: [0.0, 0.0, 0.0, 1.0, 0.0, 1.0],
            vertices: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            faces: vec![CformFace { v: [0, 1, 2], material: 0, suppress_shadows: false, suppress_wm: false, sector: 0 }],
            trailing_bytes: 0,
        };
        let (edges, _) = collect_collider_edges(&cf, [0.0; 3], 5.0, 100);
        assert_eq!(edges.len(), 3);
        let (verts, indices, aabb) = build_collider_geometry(&cf, &edges);
        // 2 quads (both sides) x 4 vertices per edge.
        assert_eq!(verts.len(), 3 * 8 * WORLD_VERTEX_FLOATS);
        assert_eq!(indices.len(), 3 * 12);
        assert!(indices.iter().all(|&i| (i as usize) < verts.len() / WORLD_VERTEX_FLOATS));
        // Geometry spans both sides of the surface: y goes negative and positive.
        assert!(aabb[1] < 0.0 && aabb[4] > 0.0, "aabb {aabb:?}");
        // Normals are the unit face normal of the XZ triangle: +X x +Z = -Y.
        let n = &verts[5..8];
        assert!(approx(n[1], -1.0), "normal {n:?}");
    }

    #[test]
    fn section_index_resolves_real_configs() {
        if !Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        let Ok(root) = AssetRoot::open(ROOT) else {
            return;
        };
        let wanted: HashSet<String> = ["box_paper", "inventory_box", "graph_point", "climable_object"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let idx = resolve_section_visuals(&root, &wanted);
        assert!(
            idx.files_scanned > 100,
            "configs scanned: {}",
            idx.files_scanned
        );
        assert_eq!(
            idx.visuals.get("box_paper").map(String::as_str),
            Some("dynamics\\box\\box_paper.ogf")
        );
        assert!(idx.visuals.contains_key("inventory_box"));
        assert!(!idx.visuals.contains_key("graph_point"));
        assert!(!idx.visuals.contains_key("climable_object"));
    }

    #[test]
    fn load_options_defaults() {
        let o = StaticOptions::default();
        assert!(o.statics, "statics are on by default");
        assert!(!o.draw_colliders, "collider overlay is off by default");
    }

    #[test]
    fn real_factory_statics_are_appended() {
        if !Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        if !Path::new(ROOT).join("gamedata").join("levels").join("factory").join("level").exists() {
            eprintln!("skip: factory level not present in {ROOT}");
            return;
        }
        let off = crate::level::load_with_options(
            ROOT,
            Some("factory"),
            crate::level::LoadOptions {
                statics: false,
                draw_colliders: false,
                ..crate::level::LoadOptions::default()
            },
        )
        .expect("factory without statics");
        let on = crate::level::load_with_options(
            ROOT,
            Some("factory"),
            crate::level::LoadOptions {
                statics: true,
                draw_colliders: false,
                ..crate::level::LoadOptions::default()
            },
        )
        .expect("factory with statics");
        assert!(
            on.batches.len() > off.batches.len(),
            "statics must add material batches ({} vs {})",
            on.batches.len(),
            off.batches.len()
        );
        assert!(
            on.mesh.triangle_count() > off.mesh.triangle_count(),
            "statics must add triangles ({} vs {})",
            on.mesh.triangle_count(),
            off.mesh.triangle_count()
        );
        assert!(on.visuals.len() > off.visuals.len(), "statics visuals appended");
        assert!(
            on.report.iter().any(|l| l.starts_with("statics:") && l.contains("12 with visual")),
            "statics report line missing: {:?}",
            on.report.iter().filter(|l| l.contains("statics")).collect::<Vec<_>>()
        );
        assert!(off.report.iter().any(|l| l.contains("--no-statics")));
        check_draw_map(&on);
    }

    #[test]
    fn real_labx8_statics_are_visible_geometry() {
        if !Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        if !Path::new(ROOT).join("gamedata").join("levels").join("labx8").join("level").exists() {
            eprintln!("skip: labx8 level not present in {ROOT}");
            return;
        }
        let off = crate::level::load_with_options(
            ROOT,
            Some("labx8"),
            crate::level::LoadOptions { statics: false, ..crate::level::LoadOptions::default() },
        )
        .expect("labx8 without statics");
        let on = crate::level::load_with_options(
            ROOT,
            Some("labx8"),
            crate::level::LoadOptions { statics: true, ..crate::level::LoadOptions::default() },
        )
        .expect("labx8 with statics");
        let added = on.mesh.triangle_count() - off.mesh.triangle_count();
        assert!(added > 10_000, "labx8 statics triangles: {added}");
        assert!(on.textures.len() > off.textures.len(), "labx8 statics textures");
        check_draw_map(&on);
    }

    #[test]
    fn real_factory_collider_overlay_builds() {
        if !Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        if !Path::new(ROOT).join("gamedata").join("levels").join("factory").join("level.cform").exists() {
            eprintln!("skip: factory cform not present");
            return;
        }
        let off = crate::level::load_with_options(
            ROOT,
            Some("factory"),
            crate::level::LoadOptions { statics: false, ..crate::level::LoadOptions::default() },
        )
        .expect("factory plain");
        let on = crate::level::load_with_options(
            ROOT,
            Some("factory"),
            crate::level::LoadOptions { statics: false, draw_colliders: true, ..crate::level::LoadOptions::default() },
        )
        .expect("factory with colliders");
        assert_eq!(on.batches.len(), off.batches.len() + 1, "one additive collider batch");
        let cb = on.batches.last().expect("collider batch");
        assert_eq!(cb.blend, WorldBlendMode::Additive, "collider overlay is additive");
        assert!(cb.blend.is_transparent(), "additive is excluded from the shadow pass");
        assert!(cb.lightmap == WORLD_NO_TEXTURE && cb.detail == WORLD_NO_TEXTURE);
        let added = on.mesh.triangle_count() - off.mesh.triangle_count();
        assert!(added > 0 && added % 4 == 0, "collider triangles per edge: {added}");
        assert!(
            on.report.iter().any(|l| l.starts_with("colliders:") && l.contains("edges")),
            "colliders report missing"
        );
        check_draw_map(&on);
    }

    /// Verifies the world draw-map invariants after static/collider appends:
    /// every visual range lies inside its batch, consecutive ranges of one
    /// batch touch, and the ranges cover every index of every batch.
    fn check_draw_map(a: &crate::level::LevelAssets) {
        let mut per_batch: Vec<Vec<(u32, u32)>> = vec![Vec::new(); a.batches.len()];
        for v in &a.visuals {
            let b = &a.batches[v.batch as usize];
            assert!(v.index_count > 0 && v.index_count % 3 == 0);
            assert!(v.index_start % 3 == 0);
            assert!(
                v.index_start >= b.index_start && v.index_end() <= b.index_start + b.index_count,
                "visual {} range {}..{} outside batch {} ({}..{})",
                v.visual,
                v.index_start,
                v.index_end(),
                v.batch,
                b.index_start,
                b.index_start + b.index_count
            );
            assert!((v.visual as usize) < a.bounds.visuals.len());
            per_batch[v.batch as usize].push((v.index_start, v.index_end()));
        }
        for (bi, ranges) in per_batch.iter_mut().enumerate() {
            if ranges.is_empty() {
                continue;
            }
            ranges.sort_unstable();
            let b = &a.batches[bi];
            let mut cur = b.index_start;
            for &(s, e) in ranges.iter() {
                assert_eq!(s, cur, "batch {bi} gap/overlap at {s} (expected {cur})");
                cur = e;
            }
            assert_eq!(cur, b.index_start + b.index_count, "batch {bi} tail not covered");
        }
        assert!(
            a.visuals.windows(2).all(|w| w[0].visual < w[1].visual),
            "visuals sorted and unique"
        );
    }
}
