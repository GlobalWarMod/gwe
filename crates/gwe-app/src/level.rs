//! Real game-data loading for the `gwe` app.
//!
//! Opens a `gamedata` root through `gwe-assets`, reads a level
//! (`levels/<level>/level.geom`, `level.cform` and the `level` visual table),
//! groups the level geometry into per-material batches (one batch per base
//! texture, resolved through [`MaterialResolver`]) and converts everything
//! into the plain CPU payloads `gwe-render` consumes ([`WorldMesh`],
//! [`WorldTexture`], [`MaterialBatch`]). `gwe-render` itself never sees the
//! asset layer.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use gwe_assets::AssetRoot;
use gwe_assets_xray::ogf::{mt_type, OgfTreeDef};
use gwe_assets_xray::{
    generate_bc_mips, is_lightmap_name, CformMesh, DdsFile, DdsFormatClass, GeomVertexBuffer,
    LevelBounds, LevelFile, LevelGeom, LevelVisual, MaterialResolver, ResolvedMaterial,
    VertexElement,
};
use gwe_render::{
    MaterialBatch, ViewFocus, WorldBlendMode, WorldBumpEncoding, WorldMesh, WorldTexture,
    WorldTextureFormat, WORLD_NO_TEXTURE, WORLD_VERTEX_FLOATS,
};
use rayon::prelude::*;

use crate::water_field::WaterField;

/// World-space baking of instanced tree visuals (`level_tree.rs`).
#[path = "level_tree.rs"]
mod level_tree;
mod texture_read;

/// Everything the renderer needs for one real level, already decoded on CPU.
pub struct LevelAssets {
    pub level_name: String,
    /// Shared by lighting and local collision preparation, including level travel.
    pub underground: bool,
    pub mesh: WorldMesh,
    pub indoor_lamps: Vec<[f32; 8]>,
    /// Primary (largest decoded) material texture; the single-texture fallback
    /// used by consumers that only need one texture (e.g. the NPC skin
    /// fallback).
    pub primary_texture: usize,
    /// Moved out before the renderer receives the level. Never persisted
    /// beyond startup physics construction.
    pub collision: Option<(CformMesh, usize)>,
    pub registry: Option<gwe_items::ItemRegistry>,
    pub spawn: Option<gwe_alife::spawn::SpawnFile>,
    pub(crate) npc_openable_doors: HashSet<u32>,
    pub(crate) door_boxes: std::collections::HashMap<u32, [f32; 6]>,
    /// Material textures, indexed by [`MaterialBatch::texture`].
    pub textures: Vec<WorldTexture>,
    /// Material draw ranges of [`LevelAssets::mesh`], one per base texture.
    pub batches: Vec<MaterialBatch>,
    /// Per-visual index ranges of [`LevelAssets::mesh`] (`R-1` culling): one
    /// record per `level` visual that emitted triangles, sorted by `visual`
    /// id (== index into `bounds.visuals`).
    pub visuals: Vec<VisualDrawRef>,
    /// World-space bounds of the `level` visual table (index ==
    /// visual id).
    pub bounds: LevelBounds,
    pub(crate) moving_prop: Option<crate::moving_prop::Props>,
    /// `(spawn_id, visual id)` of every placeable spawn object that got static
    /// geometry records (statics pass): lets gameplay hide picked-up items by
    /// visual id.
    pub static_visuals: Vec<(u32, u32)>,
    /// Height grid of the level's water surfaces (`water_field.rs`): player
    /// wading slowdown + culling of detail grass rooted under water.
    pub water: WaterField,
    pub rain_cover: Option<gwe_render::rain_cover::RainCover>,
    pub focus: ViewFocus,
    /// Human readable load report (one line per step, with timings in ms).
    pub report: Vec<String>,
}

impl LevelAssets {
    pub(crate) fn bind_snow_surface(&self, tracks: &gwe_render::snow_tracks::SnowTracks) {
        tracks.set_level(&self.level_name);
        let water = self.water.clone();
        // Include the surface itself and the collision skin at the waterline.
        tracks.set_water_test(move |p| water.blocks_snow(p));
    }

    /// Level buffers still live when startup imports a save, before GPU upload.
    pub(crate) fn payload_bytes(&self) -> usize {
        (self.mesh.vertices.capacity() + self.mesh.indices.capacity()) * 4
            + self.textures.iter().map(|t| t.data.capacity()).sum::<usize>()
            + std::mem::size_of_val(self.batches.as_slice())
            + std::mem::size_of_val(self.bounds.visuals.as_slice())
            + std::mem::size_of_val(self.visuals.as_slice())
    }

    /// The window releases the upload arrays. CullWorld retains these tables.
    pub(crate) fn cull_bytes(&self) -> usize {
        std::mem::size_of_val(self.bounds.visuals.as_slice())
            + self.bounds.visuals.len() * std::mem::size_of::<Option<VisualDrawRef>>()
            + self.batches.len() * (std::mem::size_of::<u32>() + std::mem::size_of::<usize>())
    }
}

/// One contiguous index range of the merged world index buffer produced by
/// one `level` visual: the triangles it draws inside `batches[batch]`.
///
/// Built during [`load`] from the emission spans of
/// [`build_indices_by_material`]: all triangles a visual emits are appended
/// back to back to its material bucket, and buckets are concatenated into
/// texture-identity batches without splitting, so one visual always maps to
/// a single `[index_start, index_start + index_count)` range. Visuals whose
/// ranges were already emitted by an earlier visual (duplicate ranges) draw
/// nothing new and have no record.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VisualDrawRef {
    /// Visual id (index into `LevelFile::visuals` / `LevelBounds::visuals`).
    pub visual: u32,
    /// Index into [`LevelAssets::batches`].
    pub batch: u16,
    /// First index (element of [`WorldMesh::indices`]) of the visual.
    pub index_start: u32,
    /// Number of indices emitted for the visual (a multiple of 3).
    pub index_count: u32,
}

impl VisualDrawRef {
    /// One past the last index of this visual.
    pub fn index_end(&self) -> u32 {
        self.index_start + self.index_count
    }
}

/// Per-vertex-buffer placement inside the merged vertex array.
#[derive(Clone, Copy, Debug)]
struct VbSlot {
    /// First vertex index of this VB in the merged array.
    base: u32,
    /// Vertex count actually present in the merged array.
    count: u32,
}

/// Picks the level to load: explicit `--level`, else `factory`, else the first
/// level directory that has a `level.geom`.
fn pick_level(root: &AssetRoot, level_arg: Option<&str>) -> Result<String, String> {
    if let Some(name) = level_arg {
        let name = name.trim().trim_matches(|c| c == '/' || c == '\\');
        if name.is_empty() {
            return Err("--level is empty".to_string());
        }
        if !root.exists(&format!("levels/{name}")) {
            return Err(format!("level '{name}' not found (no levels/{name} in root)"));
        }
        return Ok(name.to_string());
    }
    let entries = root
        .list_dir("levels")
        .map_err(|e| format!("list levels/: {e}"))?;
    let dirs: Vec<String> = entries
        .into_iter()
        .filter(|n| n.ends_with('/'))
        .map(|n| n.trim_end_matches('/').to_string())
        .collect();
    if let Some(f) = dirs.iter().find(|d| d.eq_ignore_ascii_case("factory")) {
        return Ok(f.clone());
    }
    if let Some(f) = dirs
        .iter()
        .find(|d| root.exists(&format!("levels/{d}/level.geom")))
    {
        return Ok(f.clone());
    }
    dirs.into_iter()
        .next()
        .ok_or_else(|| "no levels found under levels/".to_string())
}

/// Finds the vertex element with the given `D3DDECLUSAGE`/index in stream 0.
fn element_at(vb: &GeomVertexBuffer, usage: u8, usage_index: u8) -> Option<VertexElement> {
    vb.decl
        .iter()
        .find(|e| e.stream == 0 && e.usage == usage && e.usage_index == usage_index)
        .copied()
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = (h >> 15) & 1;
    let exp = ((h >> 10) & 0x1f) as i32;
    let mant = (h & 0x03ff) as f32;
    let v = if exp == 0 {
        mant * (2.0f32).powi(-24)
    } else if exp == 31 {
        if mant == 0.0 {
            f32::INFINITY
        } else {
            f32::NAN
        }
    } else {
        (1024.0 + mant) * (2.0f32).powi(exp - 25)
    };
    if sign != 0 {
        -v
    } else {
        v
    }
}

/// Reason a single vertex element could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodeFailure {
    /// `D3DDECLTYPE_*` not handled by the level decoder.
    Unsupported,
    /// The element bytes do not fit into the vertex record.
    OutOfBounds,
    /// A decoded component is NaN or infinite (damaged vertex data).
    NonFinite,
}

/// Decodes one vertex element (all `D3DDECLTYPE_*` variants used by X-Ray
/// level vertex declarations) into up to 4 floats. Unlike
/// [`decode_element`] it separates an unsupported declaration from damaged
/// (`NaN`/`Inf`) vertex data, so the vertex buffer decoder can reject the
/// latter instead of silently substituting a default.
fn decode_element_strict(raw: &[u8], elem: &VertexElement) -> Result<[f32; 4], DecodeFailure> {
    let mut out = [0.0f32, 0.0, 0.0, 1.0];
    let off = elem.offset as usize;
    let size = elem.type_size() as usize;
    if size == 0 {
        return Err(DecodeFailure::Unsupported);
    }
    if off.checked_add(size).map_or(true, |end| end > raw.len()) {
        return Err(DecodeFailure::OutOfBounds);
    }
    let b = &raw[off..off + size];
    let f = |i: usize| f32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let i16_at = |i: usize| i16::from_le_bytes([b[i], b[i + 1]]);
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    match elem.type_ {
        0 => out[0] = f(0),
        1 => {
            out[0] = f(0);
            out[1] = f(4);
        }
        2 => {
            out[0] = f(0);
            out[1] = f(4);
            out[2] = f(8);
        }
        3 => {
            out[0] = f(0);
            out[1] = f(4);
            out[2] = f(8);
            out[3] = f(12);
        }
        6 => {
            // SHORT2
            out[0] = i16_at(0) as f32;
            out[1] = i16_at(2) as f32;
        }
        8 => {
            // UBYTE4N
            for c in 0..4 {
                out[c] = b[c] as f32 / 255.0;
            }
        }
        9 => {
            // SHORT2N
            out[0] = i16_at(0) as f32 / 32767.0;
            out[1] = i16_at(2) as f32 / 32767.0;
        }
        11 => {
            // USHORT2N
            out[0] = u16_at(0) as f32 / 65535.0;
            out[1] = u16_at(2) as f32 / 65535.0;
        }
        12 => {
            // USHORT4N
            for c in 0..4 {
                out[c] = u16_at(c * 2) as f32 / 65535.0;
            }
        }
        14 => {
            // DEC3N: three signed 10-bit fields starting at bits 0/10/20,
            // normalized to [-1, 1] (`-512` saturates to `-1.0`); the top two
            // bits (30..31) are ignored.
            let packed = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            let field = |shift: u32| -> f32 {
                let v = ((packed << (32 - shift - 10)) as i32) >> 22;
                (v as f32 / 511.0).max(-1.0)
            };
            out[0] = field(0);
            out[1] = field(10);
            out[2] = field(20);
        }
        15 => {
            // FLOAT16_2
            out[0] = f16_to_f32(u16_at(0));
            out[1] = f16_to_f32(u16_at(2));
        }
        16 => {
            // FLOAT16_4
            for c in 0..4 {
                out[c] = f16_to_f32(u16_at(c * 2));
            }
        }
        _ => return Err(DecodeFailure::Unsupported),
    }
    if out.iter().any(|v| !v.is_finite()) {
        return Err(DecodeFailure::NonFinite);
    }
    Ok(out)
}

/// [`decode_element_strict`] with every failure collapsed to `None`.
fn decode_element(raw: &[u8], elem: &VertexElement) -> Option<[f32; 4]> {
    decode_element_strict(raw, elem).ok()
}

/// `D3DDECLTYPE_D3DCOLOR` (BGRA bytes) -> `(r, g, b, a)` in `0..1`.
fn decode_color(raw: &[u8], elem: &VertexElement) -> Option<[f32; 4]> {
    let o = elem.offset as usize;
    if o + 4 > raw.len() {
        return None;
    }
    let b = &raw[o..o + 4];
    Some([
        b[2] as f32 / 255.0,
        b[1] as f32 / 255.0,
        b[0] as f32 / 255.0,
        b[3] as f32 / 255.0,
    ])
}

/// First two components of a raw `SHORT2`/`SHORT4` element — the packed
/// X-Ray UV forms (`D3DDECLTYPE_SHORT2`/`SHORT4`).
fn raw_short_pair(raw: &[u8], elem: &VertexElement) -> Option<[i16; 2]> {
    if elem.type_ != 6 && elem.type_ != 7 {
        return None;
    }
    let o = elem.offset as usize;
    if o + 4 > raw.len() {
        return None;
    }
    Some([
        i16::from_le_bytes([raw[o], raw[o + 1]]),
        i16::from_le_bytes([raw[o + 2], raw[o + 3]]),
    ])
}

/// X-Ray packed base texture coordinate (`v_static.tc`):
/// `unpack_tc_base(tc, T.w, B.w) = (tc + (du, dv)) * 32 / 32768`. The
/// fractional offsets `du`/`dv` are the alpha channels of the visual's
/// `TANGENT`/`BINORMAL` `D3DCOLOR` elements (`0` when absent). Float
/// declarations are used as stored.
///
/// `SHORT4` (`type_ == 7`) is the `mu_model` / tree-instance layout
/// (`OGF_GContainer_Vertices.hpp`): X-Ray's `deffer_tree_*.vs` reads it as
/// `int4 tc` and computes `tc * consts` with `consts = 1 / (32768 / 16)`
/// (`FTreeVisual_quant = 2048`) — i.e. `short * 16 / 32768`, without the
/// tangent/binormal offset (`tc.z` is the wind fraction). Using the SHORT2
/// scale here stretched the atlas 2× and made props/vehicles sample foreign
/// atlas pieces ("wrong textures").
fn unpack_tc_base(
    raw: &[u8],
    uv: &VertexElement,
    du: f32,
    dv: f32,
) -> Result<[f32; 2], DecodeFailure> {
    if let Some(tc) = raw_short_pair(raw, uv) {
        if uv.type_ == 7 {
            let s = 16.0 / 32768.0;
            return Ok([tc[0] as f32 * s, tc[1] as f32 * s]);
        }
        let s = 32.0 / 32768.0;
        return Ok([(tc[0] as f32 + du) * s, (tc[1] as f32 + dv) * s]);
    }
    match decode_element_strict(raw, uv) {
        Ok(v) => Ok([v[0], v[1]]),
        // A non-finite float UV is damaged data; unsupported forms keep the
        // zero default.
        Err(DecodeFailure::NonFinite) => Err(DecodeFailure::NonFinite),
        Err(_) => Ok([0.0, 0.0]),
    }
}

/// X-Ray packed lightmap coordinate (`v_static.lmh`):
/// `unpack_tc_lmap(lmh) = lmh / 32768` (`[-1 .. +1]` range).
fn unpack_tc_lmap(raw: &[u8], lm: &VertexElement) -> Result<[f32; 2], DecodeFailure> {
    if let Some(tc) = raw_short_pair(raw, lm) {
        return Ok([tc[0] as f32 / 32768.0, tc[1] as f32 / 32768.0]);
    }
    match decode_element_strict(raw, lm) {
        Ok(v) => Ok([v[0], v[1]]),
        Err(DecodeFailure::NonFinite) => Err(DecodeFailure::NonFinite),
        Err(_) => Ok([0.0, 0.0]),
    }
}

/// Vertex normal from its declaration element: `D3DCOLOR` stores the packed
/// normal in RGB. Regular static vertices use `normal * 0.5 + 0.5`
/// (`unpack_normal` = `2 * v - 1`); `mu_model` (SHORT4 UV, tree instances)
/// buffers use `unpack_bx4` = `4 * v - 2` (`deffer_tree_bump.vs:48`). Float
/// declarations are already in model space.
fn decode_normal(raw: &[u8], elem: &VertexElement, bx4: bool) -> Result<[f32; 3], DecodeFailure> {
    if elem.type_ == 4 {
        let c = decode_color(raw, elem).ok_or(DecodeFailure::OutOfBounds)?;
        let (scale, bias) = if bx4 { (4.0, -2.0) } else { (2.0, -1.0) };
        return Ok([
            c[0] * scale + bias,
            c[1] * scale + bias,
            c[2] * scale + bias,
        ]);
    }
    let v = decode_element_strict(raw, elem)?;
    Ok([v[0], v[1], v[2]])
}

/// Alpha channel of a `TANGENT`/`BINORMAL` `D3DCOLOR` element (the fractional
/// part of the packed base UV); `0` when the element is absent.
fn color_alpha(raw: &[u8], elem: Option<&VertexElement>) -> f32 {
    elem.and_then(|e| {
        if e.type_ == 4 {
            decode_color(raw, e).map(|c| c[3])
        } else {
            None
        }
    })
    .unwrap_or(0.0)
}

/// `D3DDECLTYPE_*` values [`decode_element_strict`] can decode.
fn element_type_supported(type_: u8) -> bool {
    matches!(type_, 0 | 1 | 2 | 3 | 6 | 8 | 9 | 11 | 12 | 14 | 15 | 16)
}

/// Declaration name of an element for diagnostics (`POSITION0`, `TEXCOORD1`).
fn semantic_name(elem: &VertexElement) -> String {
    format!("{}{}", elem.usage_name(), elem.usage_index)
}

/// Decodes one `level.geom` vertex buffer into `vertices` as a single atomic
/// unit: `Ok(None)` for a buffer without a usable declaration / zero
/// vertices, `Err(diagnostic)` for damaged data. The reserved vertex range is
/// rolled back before either failure result is returned, so no partial
/// buffer ever reaches the merged array.
fn decode_one_vertex_buffer(
    vb_id: usize,
    level_name: &str,
    vb: &GeomVertexBuffer,
    vertices: &mut Vec<f32>,
) -> Result<Option<VbSlot>, String> {
    // Normals/uvs missing from a declaration fall back to these constants.
    const DEFAULT_NORMAL: [f32; 3] = [0.0, 1.0, 0.0];
    let fail = |vertex: Option<usize>, semantic: &str, what: String| {
        let place = match vertex {
            Some(i) => format!("vertex {i} {semantic}"),
            None => format!("declaration {semantic}"),
        };
        format!("vertex buffer #{vb_id} of level '{level_name}' rejected: {place} {what}")
    };
    let stride = vb.vertex_size as usize;
    let count = vb.vertex_count as usize;
    let pos_e = element_at(vb, 0, 0);
    let nrm_e = element_at(vb, 3, 0);
    let tan_e = element_at(vb, 6, 0);
    let bin_e = element_at(vb, 7, 0);
    let uv_e = element_at(vb, 5, 0);
    let lm_e = element_at(vb, 5, 1);
    let color_e = element_at(vb, 10, 0).filter(|e| lm_e.is_none() && e.type_ == 4);
    // No POSITION, zero stride/vertices or an undecodable POSITION type:
    // nothing this decoder can publish (declaration skip, not damage).
    let Some(pos_e) = pos_e else {
        return Ok(None);
    };
    if stride == 0 || count == 0 || !element_type_supported(pos_e.type_) {
        return Ok(None);
    }
    // Every decoded element must fit into one vertex record.
    for e in [Some(pos_e), nrm_e, uv_e, lm_e, tan_e, bin_e, color_e]
        .into_iter()
        .flatten()
    {
        let size = e.type_size() as usize;
        // Unsupported declaration types are decoded with a default value
        // (`decode_normal` / `unpack_tc_*`), so only readable elements need
        // to fit into the record.
        if size == 0 {
            continue;
        }
        if e.offset as usize + size > stride {
            return Err(fail(
                None,
                &semantic_name(&e),
                format!(
                    "offset {} + size {size} exceeds the vertex stride {stride}",
                    e.offset
                ),
            ));
        }
    }
    // All `count` records must be present (checked arithmetic).
    let Some(total) = stride.checked_mul(count) else {
        return Err(fail(
            None,
            "record",
            format!("{count} vertices x {stride} bytes overflows"),
        ));
    };
    if vb.raw.len() < total {
        return Err(fail(
            None,
            "record",
            format!(
                "short vertex data: {} bytes for {count} vertices x {stride} bytes = {total}",
                vb.raw.len()
            ),
        ));
    }
    let base = (vertices.len() / WORLD_VERTEX_FLOATS) as u32;
    let rollback = base as usize * WORLD_VERTEX_FLOATS;
    vertices.resize(vertices.len() + count * WORLD_VERTEX_FLOATS, 0.0);
    // `mu_model` (SHORT4 TEXCOORD0) buffers pack normals as `unpack_bx4`
    // (`4 * v - 2`); regular SHORT2 / float UV buffers use `unpack_normal`.
    let bx4 = uv_e.map(|e| e.type_ == 7).unwrap_or(false);
    let result = (|| -> Result<(), String> {
        for i in 0..count {
            let raw = &vb.raw[i * stride..i * stride + stride];
            let pos = match decode_element_strict(raw, &pos_e) {
                Ok(v) => v,
                Err(DecodeFailure::NonFinite) => {
                    return Err(fail(
                        Some(i),
                        &semantic_name(&pos_e),
                        "decodes to a non-finite (NaN/Inf) value".to_string(),
                    ));
                }
                Err(kind) => {
                    return Err(fail(
                        Some(i),
                        &semantic_name(&pos_e),
                        format!("cannot be decoded from the vertex record ({kind:?})"),
                    ));
                }
            };
            let nrm = match nrm_e {
                None => DEFAULT_NORMAL,
                Some(e) => match decode_normal(raw, &e, bx4) {
                    Ok(n) => n,
                    // Unsupported normal declarations keep the default.
                    Err(DecodeFailure::Unsupported) => DEFAULT_NORMAL,
                    Err(kind) => {
                        return Err(fail(
                            Some(i),
                            &semantic_name(&e),
                            format!("decodes to a non-finite (NaN/Inf) value ({kind:?})"),
                        ));
                    }
                },
            };
            let du = color_alpha(raw, tan_e.as_ref());
            let dv = color_alpha(raw, bin_e.as_ref());
            let uv = match uv_e {
                None => [0.0, 0.0],
                Some(e) => match unpack_tc_base(raw, &e, du, dv) {
                    Ok(v) => v,
                    Err(kind) => {
                        return Err(fail(
                            Some(i),
                            &semantic_name(&e),
                            format!("decodes to a non-finite (NaN/Inf) value ({kind:?})"),
                        ));
                    }
                },
            };
            let lm_uv = match lm_e {
                // Vertex-lit meshes carry BGRA instead of TEXCOORD1. RGB24 fits
                // exactly in f32. Tag it outside the packed UV range so the
                // vertex shader can unpack before raster interpolation.
                None => color_e.map_or([0.0, 0.0], |e| {
                    let i = e.offset as usize;
                    let rgb = u32::from_le_bytes([raw[i + 2], raw[i + 1], raw[i], 0]);
                    [rgb as f32, -65536.0]
                }),
                Some(e) => match unpack_tc_lmap(raw, &e) {
                    Ok(v) => v,
                    Err(kind) => {
                        return Err(fail(
                            Some(i),
                            &semantic_name(&e),
                            format!("decodes to a non-finite (NaN/Inf) value ({kind:?})"),
                        ));
                    }
                },
            };
            let off = (base as usize + i) * WORLD_VERTEX_FLOATS;
            let dst = &mut vertices[off..off + WORLD_VERTEX_FLOATS];
            dst[0] = pos[0];
            dst[1] = pos[1];
            dst[2] = pos[2];
            dst[3] = uv[0];
            dst[4] = uv[1];
            dst[5] = nrm[0];
            dst[6] = nrm[1];
            dst[7] = nrm[2];
            dst[8] = lm_uv[0];
            dst[9] = lm_uv[1];
        }
        Ok(())
    })();
    if let Err(msg) = result {
        vertices.truncate(rollback);
        return Err(msg);
    }
    Ok(Some(VbSlot {
        base,
        count: count as u32,
    }))
}

/// Decodes all vertex buffers of `level.geom` into the interleaved
/// `pos(3) uv(2) normal(3) lm_uv(2)` layout (`WORLD_VERTEX_FLOATS` = 10
/// floats / 40 bytes) used by the world pipeline.
///
/// Attribute decoding follows `xrRender_R2` / `r2/shared/common.h`:
/// * base UV `TEXCOORD0`: `SHORT2`/`SHORT4` packed (`unpack_tc_base`), the
///   fractional offsets come from the `TANGENT`/`BINORMAL` `D3DCOLOR` alpha;
/// * normal `NORMAL`: `D3DCOLOR` packed `2 * v - 1` (`unpack_normal`);
/// * lightmap UV `TEXCOORD1`: `SHORT2` packed `lmh / 32768`
///   (`unpack_tc_lmap`); float declarations are copied as stored.
///
/// Every vertex buffer is decoded atomically (plan 86 M1): a buffer with a
/// damaged declaration/record or a non-finite (`NaN`/`Inf`) position, UV or
/// normal is rejected as a whole — its vertex range is rolled back and its
/// slot becomes `None`, so the merged array is never compacted under the
/// original vertex indices: a triangle either reads its true vertices or
/// belongs to a rejected buffer. `strict` turns the first rejection into a
/// load error instead of a report line.
fn decode_vertex_buffers(
    level_name: &str,
    geom: &LevelGeom,
    strict: bool,
    vertices: &mut Vec<f32>,
    report: &mut Vec<String>,
) -> Result<Vec<Option<VbSlot>>, String> {
    let mut slots: Vec<Option<VbSlot>> = Vec::with_capacity(geom.vertex_buffers.len());
    let mut skipped = 0u32;
    let mut with_lm_uv = 0u32;
    let mut rejected: Vec<String> = Vec::new();
    for (vb_id, vb) in geom.vertex_buffers.iter().enumerate() {
        if element_at(vb, 5, 1).is_some() {
            with_lm_uv += 1;
        }
        match decode_one_vertex_buffer(vb_id, level_name, vb, vertices) {
            Ok(Some(slot)) => slots.push(Some(slot)),
            Ok(None) => {
                skipped += 1;
                slots.push(None);
            }
            Err(msg) => {
                if strict {
                    return Err(format!(
                        "{msg} (strict geometry mode: level '{level_name}' not loaded)"
                    ));
                }
                rejected.push(msg);
                slots.push(None);
            }
        }
    }
    if skipped > 0 {
        report.push(format!(
            "  vertex buffers skipped (no usable declaration): {skipped} of {}",
            geom.vertex_buffers.len()
        ));
    }
    if !rejected.is_empty() {
        report.push(format!(
            "  vertex buffers rejected (damaged data, no vertices published): {} of {}",
            rejected.len(),
            geom.vertex_buffers.len()
        ));
        for msg in rejected.iter().take(8) {
            report.push(format!("    {msg}"));
        }
        if rejected.len() > 8 {
            report.push(format!(
                "    ... and {} more rejected vertex buffers",
                rejected.len() - 8
            ));
        }
    }
    report.push(format!(
        "  vertex decode: {} vertex buffers, {} with TEXCOORD1 (lightmap UV), {} rejected, layout pos(3) uv(2) normal(3) lm_uv(2) = {} floats",
        geom.vertex_buffers.len(),
        with_lm_uv,
        rejected.len(),
        WORLD_VERTEX_FLOATS
    ));
    Ok(slots)
}

/// Subtracts the already-covered `[start, end)` intervals and returns the
/// not-yet-covered pieces (in index units).
fn subtract_intervals(covered: &[(usize, usize)], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut cur = start;
    for &(s, e) in covered {
        if e <= cur {
            continue;
        }
        if s >= end {
            break;
        }
        if s > cur {
            out.push((cur, s.min(end)));
        }
        cur = cur.max(e);
        if cur >= end {
            break;
        }
    }
    if cur < end {
        out.push((cur, end));
    }
    out
}

/// Adds `[start, end)` to a sorted, merged interval list.
fn insert_interval(covered: &mut Vec<(usize, usize)>, start: usize, end: usize) {
    covered.push((start, end));
    covered.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(covered.len());
    for &(s, e) in covered.iter() {
        match merged.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => merged.push((s, e)),
        }
    }
    *covered = merged;
}

/// Canonical cyclic rotation of a triangle for exact-duplicate detection:
/// keeps the winding (the reversed triangle has a different canonical form)
/// and is a deterministic value comparison (no sorting).
fn canonical_triangle(a: u32, b: u32, c: u32) -> (u32, u32, u32) {
    let r0 = (a, b, c);
    let r1 = (b, c, a);
    let r2 = (c, a, b);
    if r0 <= r1 && r0 <= r2 {
        r0
    } else if r1 <= r2 {
        r1
    } else {
        r2
    }
}

/// Statistics of the visual -> index buffer conversion.
#[derive(Default)]
struct VisualStats {
    used: u64,
    no_container: u64,
    invalid: u64,
    requested_indices: u64,
    emitted_indices: u64,
    duplicate_ranges: u64,
    dropped_triangles: u64,
    /// `MT_PROGRESSIVE` visuals whose stacked LOD range was trimmed to their
    /// nearest (highest detail) slide window.
    lod_trimmed: u64,
    /// Copy-range indices skipped by that trim (all other LOD windows).
    lod_skipped_indices: u64,
    /// Exact duplicate triangles (same three merged world vertex ids in the
    /// same material bucket) dropped while emitting indices.
    duplicate_triangles: u64,
    /// `MT_TREE_ST` / `MT_TREE_PM` instances baked into world space (own
    /// transformed copy of the shared VB slice) and the copied vertices.
    tree_visuals: u64,
    tree_vertices: u64,
    /// Tree visuals without a usable `OGF_TREEDEF2` transform (identity).
    tree_without_treedef: u64,
    /// Tree visuals whose transformed vertex bbox differs from the
    /// world-space `OGF_HEADER` box by more than `TREE_BBOX_TOLERANCE` (m),
    /// and the largest per-axis difference seen.
    tree_bbox_mismatch: u64,
    tree_bbox_max_diff: f32,
    /// `MT_TREE_PM` instances trimmed to their nearest (`sw[0]`) slide window
    /// of `level.geom`'s SWI table and the skipped (other LOD) indices.
    tree_lod_trimmed: u64,
    tree_lod_skipped_indices: u64,
    /// Visuals refused because a required slide window is missing or
    /// invalid, the slide windows skipped before a valid one, and up to
    /// eight diagnostic lines for the refused visuals.
    swi_rejected: u64,
    swi_windows_skipped: u64,
    swi_diagnostics: Vec<String>,
}

/// Indices one `level` visual emitted into its material bucket: `[offset,
/// offset + count)` of bucket `key` (before the buckets are merged by
/// material identity into the final index buffer).
struct VisualSpan {
    visual: u32,
    key: String,
    offset: u32,
    count: u32,
}

/// Result of [`build_indices_by_material`]: merged buckets per material key,
/// the per-visual emitted spans inside those buckets, the material spec of
/// every key and the conversion statistics.
struct MaterialBuild {
    buckets: HashMap<String, Vec<u32>>,
    spans: Vec<VisualSpan>,
    /// Bucket key -> material description derived from its shader entry.
    specs: HashMap<String, MaterialSpec>,
    stats: VisualStats,
}

/// Render-relevant description of one material, derived from its `level`
/// shader table entry (`<shader>/<base>[,<lmap#..>...]`).
///
/// `detail` parameters of the base texture come from its `.thm` file and are
/// attached later (during texture resolution), where the `.thm` is parsed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct MaterialSpec {
    /// Base diffuse texture name (shader table first texture, no extension).
    base: String,
    foliage: bool,
    /// Static lightmap name (`lmap#<sector>_1`) or terrain lightmap
    /// (`terrain/..._lm`); empty = unlightmapped material.
    lightmap: String,
    /// Second lightmap page (`lmap#<sector>_2`: hemi occlusion + sun mask),
    /// sibling of a `lmap#<sector>_1` lightmap; empty otherwise.
    hemi: String,
    /// `true` = sample the lightmap with the base UV (terrain lightmaps,
    /// which share the terrain UV tiling) instead of the vertex `lm_uv`.
    lightmap_base_uv: bool,
    /// Blend mode (X-Ray blender classification of the shader name).
    blend: WorldBlendMode,
    /// `true` = X-Ray water surface (`effects\water`, wave 20B): the batch is
    /// flagged so the renderer can draw it with the water shader.
    water: bool,
}

impl MaterialSpec {
    /// Canonical bucket key: the base texture name, with `|lm=...` for a
    /// lightmap, `|lmuv` for a base-UV lightmap, `|water` for a water surface
    /// and `|bl=<mode>` for a non-opaque blend mode. Materials with the same
    /// key share one batch.
    fn key(&self) -> String {
        let mut k = self.base.clone();
        if !self.lightmap.is_empty() {
            k.push_str("|lm=");
            k.push_str(&self.lightmap);
            if self.lightmap_base_uv {
                k.push_str("|lmuv");
            }
        }
        if self.foliage { k.push_str("|leaf"); }
        if self.water {
            k.push_str("|water");
        }
        if self.blend != WorldBlendMode::Opaque {
            k.push_str("|bl=");
            k.push_str(self.blend.name());
        }
        k
    }
}

/// `true` for the X-Ray water surface blender (`effects\water`): the visual's
/// material is a water plane (`water\water_water`) drawn with the water shader
/// (sky reflection, scrolling `water_normal`, fresnel, rain ripples).
fn is_water_shader(shader_name: &str) -> bool {
    let n = shader_name.trim().replace('/', "\\").to_ascii_lowercase();
    let last = n.rsplit('\\').next().unwrap_or(n.as_str());
    last == "water"
}

/// Classifies a `level` shader entry name (the blender name left of `/` in
/// `fsL_SHADERS`, e.g. `default`, `def_shaders\def_trans`, `effects\water`)
/// into the world blend mode it needs:
///
/// * `effects\water`, `def_shaders\def_trans[_v]`, `effects\wallmarkblend`,
///   `effects\wallmarkmult` -> `AlphaBlend` (transparent pass, depth read);
/// * `def_shaders\def_aref[_v]`, `flora\leaf_wave` -> `AlphaTest` (opaque
///   pass, shader alpha-test discard);
/// * `effects\glow`, `effects\lightplanes` -> `Additive` (additive pass);
/// * everything else (`default`, `def_vertex`, `flora\trunk_wave`,
///   `selflight`, `def_objects_lod`, terrain `levels\*`, ...) -> `Opaque`.
fn blend_mode_of_shader(shader_name: &str) -> WorldBlendMode {
    let n = shader_name.trim().replace('/', "\\").to_ascii_lowercase();
    let last = n.rsplit('\\').next().unwrap_or(n.as_str());
    match last {
        "water" | "def_trans" | "def_trans_v" | "wallmarkblend" | "wallmarkmult"
        | "wallmarkset" => WorldBlendMode::AlphaBlend,
        "def_aref" | "def_aref_v" | "leaf_wave" => WorldBlendMode::AlphaTest,
        "glow" | "lightplanes" => WorldBlendMode::Additive,
        _ => WorldBlendMode::Opaque,
    }
}

/// Explicit base maps for living deciduous leaf-wave cards.
fn is_seasonal_leaf_texture(texture: &str) -> bool {
    let path = texture.replace('\\', "/").to_ascii_lowercase();
    let path = path.strip_prefix("textures/").unwrap_or(&path);
    let path = path.strip_suffix(".dds").unwrap_or(path);
    matches!(
        path,
        "trees/trees_dub" | "trees/trees_orex" | "trees/trees_vetkagreen1"
            | "trees/trees_vetkagreen3" | "trees/trees_vetkagreen5"
    )
}

/// Explicit living cutouts. Bark, conifers and pre-painted dead foliage stay unchanged.
fn winter_leaf_profile(texture: &str) -> gwe_render::WinterLeaves {
    use gwe_render::WinterLeaves::*;
    let path = texture.replace('\\', "/").to_ascii_lowercase();
    let path = path.strip_prefix("textures/").unwrap_or(&path);
    let path = path.strip_suffix(".dds").unwrap_or(path);
    match path {
        "trees/trees_dub" | "trees/trees_dub_green" | "trees/trees_atp_birch_branch"
        | "trees/trees_atp_birch_branch_green" | "trees/trees_atp_birch_frond"
        | "trees/trees_atp_oak_branch_sm1" | "trees/trees_atp_oak_branch_sm1_green"
        | "trees/trees_atp_oak_branch_sm2" | "trees/trees_atp_oak_branch_sm2_green"
        | "trees/trees_atp_oak_frond3" | "trees/trees_atp_willow_branch1"
        | "trees/trees_atp_willow_branch1_green" | "trees/trees_vetka_green_bereza"
        | "trees/trees_vetkatopol" => Tree,
        "trees/trees_a_bush" | "trees/trees_orex" | "trees/trees_orex_green"
        | "trees/trees_vetkagreen" | "trees/trees_vetkagreen1" | "trees/trees_vetkagreen2"
        | "trees/trees_vetkagreen3" | "trees/trees_vetkagreen4" | "trees/trees_vetkagreen5"
        | "trees/trees_vetkagreen6" | "trees/trees_vetkagreen7" | "trees/trees_vetkagreen8"
        | "trees/trees_vetkagreen9" | "trees/trees_vetkagreenv" => Shrub,
        "lod/lod_trees_trees_dub" | "lod/lod_trees_trees_orex"
        | "lod/lod_trees_trees_atp_birch" | "lod/lod_trees_trees_atp_oak"
        | "lod/lod_trees_trees_atp_willow" => Distant,
        _ => None,
    }
}

/// Material spec of one visual: the base texture, optional static lightmap
/// (`lmap#<sector>_1`; the trailing `_2` entry is the hemi map and is not
/// bound) and blend mode of its `level` shader table entry. `None` for
/// missing/empty entries and for pure lightmap entries — those visuals are
/// drawn with the shared neutral stub texture.
fn visual_material_spec(level: &LevelFile, visual: &LevelVisual) -> Option<MaterialSpec> {
    let shader = level.shader(visual.shader_id)?;
    let tex = shader.texture.trim();
    if tex.is_empty() || is_lightmap_name(tex) {
        return None;
    }
    let blend = blend_mode_of_shader(&shader.name);
    let mut lightmap = String::new();
    let mut hemi = String::new();
    let mut lightmap_base_uv = false;
    if let Some(lm) = shader.lightmaps.first() {
        lightmap = lm.trim().to_owned();
        // `lmap#<sector>_1` (lightmap) pairs with `lmap#<sector>_2` (hemi /
        // sun mask page, X-Ray `s_textures[2]`).
        if let Some((head, _)) = lightmap.rsplit_once('_') {
            if lightmap.to_ascii_lowercase().starts_with("lmap#") && lightmap.ends_with("_1") {
                hemi = format!("{head}_2");
            }
        }
    } else if shader.name.trim().to_ascii_lowercase().starts_with("levels\\") {
        // Terrain blenders (`levels\<level>_<surface>`) list base + terrain
        // lightmap (`..._lm`), which tiles with the base UV.
        if let Some(extra) = shader
            .textures
            .iter()
            .skip(1)
            .map(|t| t.trim())
            .find(|t| !t.is_empty() && !is_lightmap_name(t))
        {
            lightmap = extra.to_owned();
            lightmap_base_uv = true;
        }
    }
    Some(MaterialSpec {
        base: tex.to_owned(),
        foliage: shader.name.trim().rsplit(['/', '\\']).next()
            .is_some_and(|s| s.eq_ignore_ascii_case("leaf_wave")),
        lightmap,
        hemi,
        lightmap_base_uv,
        blend,
        water: is_water_shader(&shader.name),
    })
}

/// Base texture name of one visual's material (`None` for missing/empty
/// entries and for pure lightmap entries). See [`visual_material_spec`] for
/// the full material description.
#[cfg_attr(not(test), allow(dead_code))]
fn visual_material_key(level: &LevelFile, visual: &LevelVisual) -> Option<String> {
    visual_material_spec(level, visual).map(|s| s.base)
}

/// UV multiplier for the fallback detail map. Terrain UVs span the level,
/// unlike the UVs of authored tiled materials. Tiling the existing 512 px
/// texture 128 times gives about 109 texels/m over a 600 m map, within the
/// 64..170 scale range used by the source terrain THMs.
const TERRAIN_DETAIL_SCALE: f32 = 128.0;

/// Candidate terrain detail maps, first existing wins. The SoC terrain
/// texture of the original level has no `.thm` (and `levels/<level>/terrain/`
/// ships only the base + `_lm`), so the `detail_name` X-Ray would read is
/// missing; the `textures/detail/detail_*_det1` maps are the neutral grey
/// (~0.5 mean) tiling maps designed for the `base * 2 * detail` formula.
const TERRAIN_DETAIL_CANDIDATES: &[&str] = &[
    "detail\\detail_asfalt_det1",
    "detail\\detail_earth_det1",
    "detail\\detail_dirt_det1",
    "detail\\detail_beton_det1",
];

/// Resolves the first existing terrain detail texture of
/// [`TERRAIN_DETAIL_CANDIDATES`] to its virtual DDS path.
fn terrain_detail_fallback(resolver: &MaterialResolver, level_name: &str) -> Option<String> {
    for &name in TERRAIN_DETAIL_CANDIDATES {
        let r = resolver.resolve(name, level_name);
        if r.exists {
            if let Some(p) = &r.texture_path {
                return Some(p.clone());
            }
        }
    }
    None
}

/// Identity suffix of a material whose base texture is missing from the
/// asset root: the shared stub texture is drawn instead of the base, but the
/// lightmap / hemi page, blend mode and water flag of its spec are kept
/// (`<base>|stub|lm=...|bl=...`; distinct from the key of the resolved
/// material and from the empty identity of shader-less visuals).
fn stub_identity_suffix(spec: &MaterialSpec, lightmap: &str, hemi: &str) -> String {
    let mut id = String::from("|stub");
    if !lightmap.is_empty() {
        id.push('|');
        id.push_str(lightmap);
        if !hemi.is_empty() {
            id.push('|');
            id.push_str(hemi);
        }
        if spec.lightmap_base_uv {
            id.push_str("|lmuv");
        }
    }
    if spec.blend != WorldBlendMode::Opaque {
        id.push_str("|bl=");
        id.push_str(spec.blend.name());
    }
    if spec.water {
        id.push_str("|water");
    }
    id
}

/// Tolerance (metres) of the tree-instance sanity check: the bbox of the
/// `OGF_TREEDEF2`-transformed `level.geom` vertices must reproduce the
/// world-space `OGF_HEADER` box of the visual.
const TREE_BBOX_TOLERANCE: f32 = 0.05;

// Limit the converted geometry (including copies and staging), independently
// of the size of source files. Repeated tree instances can amplify a tiny VB.
const MAX_GEOMETRY_BYTES: u64 = 2 * 1024 * 1024 * 1024;

fn reserve_geometry(
    vertices: &mut Vec<f32>,
    additional: u64,
    indices: u64,
    limit: u64,
) -> Result<(), String> {
    let overflow = || "geometry byte count overflow".to_owned();
    let extra = additional.checked_mul(WORLD_VERTEX_FLOATS as u64).ok_or_else(overflow)?;
    let total = extra.checked_add(vertices.len() as u64).ok_or_else(overflow)?;
    // Vertex output + upload, index buckets + merged IB + upload and
    // transient triangle deduplication (one entry per three indices).
    let bytes = total.checked_mul(8)
        .and_then(|v| v.checked_add(indices.checked_mul(24)?))
        .ok_or_else(overflow)?;
    if bytes > limit || indices > u32::MAX as u64 || total / WORLD_VERTEX_FLOATS as u64 > u32::MAX as u64 {
        return Err(format!("geometry requires {bytes} bytes, budget {limit}"));
    }
    vertices.try_reserve_exact(usize::try_from(extra).map_err(|_| overflow())?)
        .map_err(|e| format!("geometry reservation failed: {e}"))
}

/// Builds the merged world index buffers grouped by material: every `level`
/// visual contributes its index range, re-based onto the VB slot it
/// references, into the bucket of its base texture (the empty key holds
/// visuals without a usable shader, drawn with the shared stub texture).
///
/// Visuals may reference overlapping index ranges of the same VB/IB pair
/// (duplicated visuals); every (vb, ib) index range is emitted only once so
/// no triangle is drawn repeatedly — the emitted piece belongs to the
/// material of the first visual that covers it. Visuals are visited in table
/// order, so the emitted triangles (and their order inside one material) are
/// exactly those of the former single-material path.
///
/// Instanced tree visuals (`MT_TREE_ST`, `MT_TREE_PM`) are the exception:
/// their shared VB/IB ranges are reused on purpose (one range per tree
/// model, one visual per instance placed by `OGF_TREEDEF2`), so they are
/// never deduplicated; instead every instance gets its own world-space copy
/// of its vertex slice ([`level_tree::bake_tree_vertices`]) and its indices
/// are re-based onto that copy. `MT_TREE_PM` instances draw only their
/// nearest (`sw[0]`) slide window from `level.geom`'s SWI table.
///
/// Every emitted piece of a visual is appended to its material bucket in
/// visual order, so all indices one visual contributes form a single
/// contiguous span `[offset, offset + count)` of that bucket. The span is
/// recorded right there (no extra pass over the index data) and mapped onto
/// the final batches by [`build_visual_draws`].
fn build_indices_by_material(
    geom: &LevelGeom,
    level: &LevelFile,
    slots: &[Option<VbSlot>],
    vertices: &mut Vec<f32>,
    report: &mut Vec<String>,
) -> Result<MaterialBuild, String> {
    let mut buckets: HashMap<String, Vec<u32>> = HashMap::new();
    let mut spans: Vec<VisualSpan> = Vec::new();
    let mut st = VisualStats::default();
    // Coverage identity -> covered absolute IB index intervals. A range is
    // deduplicated only when the emitted output is identical: same IB, same
    // container vertex slice, same local vertex bound (slide window) and
    // same material bucket (see the key built in the loop).
    let mut coverage: HashMap<(usize, usize, u32, u32, String), Vec<(usize, usize)>> =
        HashMap::new();
    // shader_id -> material spec (`None` = no usable base texture).
    let mut material_of: HashMap<u16, Option<MaterialSpec>> = HashMap::new();
    // bucket key -> spec of every bucket that received geometry.
    let mut specs: HashMap<String, MaterialSpec> = HashMap::new();
    // bucket key -> canonical merged vertex-id triples already emitted into
    // it (exact duplicate triangles of the same winding are dropped: a
    // level's index buffers repeat identical triangles inside one visual /
    // material, which only adds overdraw and z-fighting).
    let mut tri_seen: HashMap<String, HashSet<(u32, u32, u32)>> = HashMap::new();
    // Check the complete expansion before baking any instance. The compact
    // result also prevents a failed validation taking the emission path.
    let mut tree_vertices = 0u64;
    let mut indices = 0u64;
    let mut ranges = Vec::with_capacity(level.visuals.len());
    for (id, visual) in level.visuals.iter().enumerate() {
        let Some(c) = visual.container else {
            st.no_container += 1;
            continue;
        };
        let range = match visual.active_index_range_checked(geom) {
            Ok(range) => range,
            Err(e) => {
                st.invalid += 1;
                st.swi_rejected += 1;
                if st.swi_diagnostics.len() < 8 {
                    st.swi_diagnostics.push(format!(
                        "  swi rejected: visual {id} ({}) shader {}: {e}",
                        visual.type_name(), visual.shader_id
                    ));
                }
                continue;
            }
        };
        st.swi_windows_skipped += range.rejected.len() as u64;
        // A container may contain padding between LODs. Only the
        // selected draw interval must consist of complete triangles.
        if range.index_count % 3 != 0 {
            return Err(format!("visual {id}: incomplete triangle in active index range"));
        }
        indices = indices.checked_add(u64::from(range.index_count))
            .ok_or_else(|| format!("visual {id}: index count overflow"))?;
        if matches!(visual.vtype, mt_type::MT_TREE_ST | mt_type::MT_TREE_PM) {
            let Some(Some(slot)) = slots.get(c.vertex.id as usize) else {
                return Err(format!("tree visual {id}: missing VB {}", c.vertex.id));
            };
            if c.vertex.base.checked_add(c.vertex.count).is_none_or(|end| end > slot.count) {
                return Err(format!("tree visual {id}: vertex slice exceeds VB {}", c.vertex.id));
            }
            let ib = &geom.index_buffers[c.index.id as usize];
            let start = range.index_base as usize;
            let end = start + range.index_count as usize;
            if range.vertex_count == 0 || start == end || ib.raw[start * 2..end * 2]
                .chunks_exact(2)
                .any(|b| u32::from(u16::from_le_bytes([b[0], b[1]])) >= range.vertex_count)
            {
                return Err(format!("tree visual {id}: invalid local indices in IB {}", c.index.id));
            }
            tree_vertices = tree_vertices.checked_add(u64::from(range.vertex_count))
                .ok_or_else(|| format!("tree visual {id}: vertex count overflow"))?;
        }
        // Do not retain potentially long lists of rejected windows per instance.
        ranges.push((id, c, range.index_base, range.index_count, range.vertex_count));
    }
    reserve_geometry(vertices, tree_vertices, indices, MAX_GEOMETRY_BYTES)?;
    for (vi, c, range_base, range_count, vertex_count) in ranges {
        let visual = &level.visuals[vi];
        let vb_id = c.vertex.id as usize;
        // `FVisual::Render` draws with `BaseVertexIndex = c.vertex.base`
        // (`Render(TRIANGLELIST, vBase, ...)`): the index buffer stores
        // indices relative to the visual's vertex slice, so the world vertex
        // of raw index `i` is `c.vertex.base + i`.
        let vbase = c.vertex.base as u32;
        let ib_id = c.index.id as usize;
        let (Some(Some(slot)), Some(ib)) = (slots.get(vb_id), geom.index_buffers.get(ib_id)) else {
            st.invalid += 1;
            continue;
        };
        let is_tree = visual.vtype == mt_type::MT_TREE_ST || visual.vtype == mt_type::MT_TREE_PM;
        // Material of this visual (cached by shader id) resolves before the
        // range coverage check: the output bucket is part of the coverage
        // identity, so two visuals over the same IB range with different
        // materials never swallow each other's triangles.
        let spec = material_of
            .entry(visual.shader_id)
            .or_insert_with(|| visual_material_spec(level, visual))
            .clone();
        let key = spec.as_ref().map(|s| s.key()).unwrap_or_default();
        if (range_count as usize) < c.index.count as usize {
            let skipped = (c.index.count - range_count) as u64;
            if is_tree {
                st.tree_lod_trimmed += 1;
                st.tree_lod_skipped_indices += skipped;
            } else {
                st.lod_trimmed += 1;
                st.lod_skipped_indices += skipped;
            }
        }
        let start = range_base as usize;
        let count = range_count as usize;
        if count == 0 {
            st.invalid += 1;
            continue;
        }
        let end = start + count;
        st.requested_indices += count as u64;

        // Vertex source of the emitted indices: tree instances draw a
        // world-space copy of their shared VB slice (one per instance, the
        // `OGF_TREEDEF2` transform applied to positions and normals);
        // everything else draws the decoded VB vertices directly. Local
        // indices of the active range are bounded by the checked range's
        // vertex bound (slide window `num_verts` or the container vertex
        // slice) and by the decoded VB slot.
        let (vsrc, rebase, local_bound) = if is_tree {
            let vcount = vertex_count.min(slot.count.saturating_sub(vbase));
            if vcount == 0 {
                st.invalid += 1;
                continue;
            }
            let def = match &visual.ogf.treedef {
                Some(t) if t.is_finite() => *t,
                _ => {
                    st.tree_without_treedef += 1;
                    OgfTreeDef::default()
                }
            };
            let baked = level_tree::bake_tree_vertices(vertices, slot.base + vbase, vcount, &def);
            st.tree_visuals += 1;
            st.tree_vertices += baked.count as u64;
            if visual.ogf.treedef.is_some() {
                let h = &visual.ogf.header;
                let header = [
                    h.bbox_min[0], h.bbox_min[1], h.bbox_min[2], h.bbox_max[0], h.bbox_max[1],
                    h.bbox_max[2],
                ];
                match level_tree::bbox_max_diff(baked.bbox, header) {
                    Some(d) => {
                        if d.is_finite() && d > st.tree_bbox_max_diff {
                            st.tree_bbox_max_diff = d;
                        }
                        if !(d <= TREE_BBOX_TOLERANCE) {
                            st.tree_bbox_mismatch += 1;
                        }
                    }
                    None => st.tree_bbox_mismatch += 1,
                }
            }
            (
                VbSlot {
                    base: baked.base,
                    count: baked.count,
                },
                0u32,
                baked.count,
            )
        } else {
            (
                *slot,
                vbase,
                vertex_count.min(slot.count.saturating_sub(vbase)),
            )
        };

        // Index ranges are emitted once only when they produce identical
        // output: same absolute IB range, same container vertex slice
        // (`vbase`), same local vertex bound (slide window) and same material
        // bucket. Different owners of one VB/IB container keep their range.
        let coverage_key = (vb_id, ib_id, vbase, local_bound, key.clone());
        let pieces = if is_tree {
            // Tree instances share VB/IB ranges by design (one range per
            // model): every instance draws its own transformed copy and is
            // never treated as a duplicate range.
            vec![(start, end)]
        } else {
            let covered = coverage.entry(coverage_key).or_default();
            let pieces = subtract_intervals(covered, start, end);
            if pieces.is_empty() {
                st.duplicate_ranges += 1;
            }
            insert_interval(covered, start, end);
            pieces
        };
        if !pieces.is_empty() {
            if let Some(s) = &spec {
                specs.entry(key.clone()).or_insert_with(|| s.clone());
            }
            let bucket = buckets.entry(key.clone()).or_default();
            let mut seen = if is_tree {
                None
            } else {
                Some(tri_seen.entry(key.clone()).or_default())
            };
            let before = bucket.len() as u32;
            for (ps, pe) in pieces {
                // Keep every emitted piece aligned on whole triangles of this range.
                let ps = ps + (3 - (ps - start) % 3) % 3;
                let pe = ps + ((pe.saturating_sub(ps)) / 3) * 3;
                if pe <= ps {
                    continue;
                }
                let raw = &ib.raw[ps * 2..pe * 2];
                for tri in raw.chunks_exact(6) {
                    let a = u16::from_le_bytes([tri[0], tri[1]]) as u32;
                    let b = u16::from_le_bytes([tri[2], tri[3]]) as u32;
                    let cc = u16::from_le_bytes([tri[4], tri[5]]) as u32;
                    if a < local_bound && b < local_bound && cc < local_bound {
                        let ga = vsrc.base + rebase + a;
                        let gb = vsrc.base + rebase + b;
                        let gc = vsrc.base + rebase + cc;
                        if let Some(seen) = seen.as_mut() {
                            // Exact duplicate triangle (same winding) inside
                            // one material bucket is dropped; winding is
                            // preserved and the emitted order is `ga, gb, gc`.
                            if seen.insert(canonical_triangle(ga, gb, gc)) {
                                bucket.push(ga);
                                bucket.push(gb);
                                bucket.push(gc);
                                st.emitted_indices += 3;
                            } else {
                                st.duplicate_triangles += 1;
                            }
                        } else {
                            // Each tree instance owns its vertex copy:
                            // duplicate triangles across instances are
                            // distinct vertex ids, so no dedup set is kept.
                            bucket.push(ga);
                            bucket.push(gb);
                            bucket.push(gc);
                            st.emitted_indices += 3;
                        }
                    } else {
                        st.dropped_triangles += 1;
                    }
                }
            }
            let after = bucket.len() as u32;
            if after > before {
                spans.push(VisualSpan {
                    visual: vi as u32,
                    key,
                    offset: before,
                    count: after - before,
                });
            }
        }
        st.used += 1;
    }
    report.push(format!(
        "  visuals: {} total, {} used, {} without geometry container, {} invalid",
        level.visuals.len(),
        st.used,
        st.no_container,
        st.invalid
    ));
    report.push(format!(
        "  visual index ranges: requested {}, emitted {} (overlapping/duplicate ranges skipped: {}, dropped triangles: {}, duplicate triangles deduplicated: {}, progressive LOD visuals trimmed to nearest window: {} / {} indices skipped, TREE_PM instances trimmed to nearest SWI window: {} / {} indices skipped, slide windows rejected: {}, slide windows skipped: {})",
        st.requested_indices,
        st.emitted_indices,
        st.duplicate_ranges,
        st.dropped_triangles,
        st.duplicate_triangles,
        st.lod_trimmed,
        st.lod_skipped_indices,
        st.tree_lod_trimmed,
        st.tree_lod_skipped_indices,
        st.swi_rejected,
        st.swi_windows_skipped
    ));
    for line in &st.swi_diagnostics {
        report.push(line.clone());
    }
    report.push(format!(
        "  tree instances: {} baked in world space ({} vertices transformed with OGF_TREEDEF2, {} without usable transform, {} bbox mismatches vs OGF_HEADER, max per-axis diff {:.3} m)",
        st.tree_visuals,
        st.tree_vertices,
        st.tree_without_treedef,
        st.tree_bbox_mismatch,
        st.tree_bbox_max_diff
    ));
    Ok(MaterialBuild {
        buckets,
        spans,
        specs,
        stats: st,
    })
}

/// Maps the visual -> material-bucket spans onto the merged index buffer.
///
/// `keys` are the material keys in the deterministic order their texture
/// identity groups were assembled in; `key_offsets[ki]` is where key
/// `keys[ki]`'s indices start inside its identity group, `key_identities[ki]`
/// the identity of that key and `identity_final` the `(batch, base)` of every
/// identity in the final index buffer. The result is sorted by visual id,
/// with one [`VisualDrawRef`] per visual that emitted indices.
fn build_visual_draws(
    spans: &[VisualSpan],
    keys: &[&String],
    key_offsets: &[u32],
    key_identities: &[String],
    identity_final: &HashMap<String, (u16, u32)>,
) -> Vec<VisualDrawRef> {
    let mut key_pos: HashMap<&str, usize> = HashMap::with_capacity(keys.len());
    for (ki, k) in keys.iter().enumerate() {
        key_pos.insert(k.as_str(), ki);
    }
    let mut out: Vec<VisualDrawRef> = Vec::with_capacity(spans.len());
    for span in spans {
        let Some(&ki) = key_pos.get(span.key.as_str()) else {
            continue;
        };
        let Some(&(batch, base)) = identity_final.get(&key_identities[ki]) else {
            continue;
        };
        let Some(&key_off) = key_offsets.get(ki) else {
            continue;
        };
        out.push(VisualDrawRef {
            visual: span.visual,
            batch,
            index_start: base + key_off + span.offset,
            index_count: span.count,
        });
    }
    out.sort_unstable_by_key(|v| v.visual);
    out
}

/// Shared neutral stub texture drawn for materials whose base texture is not
/// installed (or that have no usable shader entry): a flat light grey.
fn stub_texture() -> WorldTexture {
    const N: u32 = 8;
    const GREY: u8 = 190;
    let mut rgba8 = Vec::with_capacity((N * N * 4) as usize);
    for _ in 0..N * N {
        rgba8.extend_from_slice(&[GREY, GREY, GREY, 255]);
    }
    WorldTexture::rgba8(N, N, rgba8)
}

/// Virtual path of the X-Ray "texture not found" placeholder
/// (`CRender::texture_load`, `xray-16/src/Layers/xrRender/Texture.cpp` loads
/// `ed\ed_not_existing_texture` for every missing texture).
const XRAY_MISSING_TEXTURE: &str = "textures/ed/ed_not_existing_texture.dds";

/// Loads the X-Ray missing-texture placeholder when the asset root ships it
/// (`textures/ed/ed_not_existing_texture.dds`); `None` = keep the 8x8 grey
/// [`stub_texture`].
fn load_stub_texture(root: &AssetRoot) -> Option<WorldTexture> {
    if !root.exists(XRAY_MISSING_TEXTURE) {
        return None;
    }
    match load_world_texture(root, XRAY_MISSING_TEXTURE) {
        Ok(t) => Some(t),
        Err(e) => {
            log::warn!(
                "stub texture {XRAY_MISSING_TEXTURE}: {e} — using the 8x8 grey stub instead"
            );
            None
        }
    }
}

/// Index of the shared stub texture, created on first use: the placeholder
/// file when [`load_stub_texture`] found it, else the 8x8 grey image.
fn stub_texture_index(
    textures: &mut Vec<WorldTexture>,
    stub: &mut Option<u32>,
    from_file: Option<&WorldTexture>,
) -> u32 {
    if let Some(i) = *stub {
        return i;
    }
    let i = textures.len() as u32;
    textures.push(from_file.cloned().unwrap_or_else(stub_texture));
    *stub = Some(i);
    i
}

/// Result of [`parse_dds_texture`]: the uploadable texture plus the stats
/// needed by the load report (generated BC mip chain).
struct ParsedTexture {
    texture: WorldTexture,
    format_desc: String,
    /// `true` when the file was a BC1..BC5 DDS that stored only its base
    /// level (`mip_count() == 1`) and mip generation was attempted.
    no_mip_bc: bool,
    /// Mip levels generated and appended to the base level (`0` = none).
    generated_mips: u32,
    /// Payload bytes of the generated levels (added VRAM).
    generated_bytes: u64,
    /// CPU time spent on the mip chain of this texture (ms).
    gen_ms: f64,
}

/// Loads one DDS file of the asset root into a [`WorldTexture`].
///
/// Block-compressed files (BC1..BC5) are kept in their GPU block format: the
/// raw mip chain present in the file is copied as is (no CPU decode, 4..8x
/// less VRAM than RGBA8); a BC file that stores only its base level
/// (`mip_count() == 1`) gets a full box-filtered mip chain generated on the
/// CPU (`gwe_assets_xray::generate_bc_mips`), so minified geometry samples
/// the lower levels instead of aliasing the base one. Unpacked files are
/// decoded to RGBA8 as before. Refuses images larger than 4096 per side.
fn load_texture(root: &AssetRoot, path: &str) -> Result<ParsedTexture, String> {
    let cancel = crate::startup::Cancel::default();
    texture_read::Request::open(root, path, &cancel, 0)?.load(&cancel, 0)
}

/// Loads one DDS file of the asset root into a [`WorldTexture`] with the
/// same block-compression / mip-chain handling as the level materials
/// (shared with the spawn static objects).
pub(crate) fn load_world_texture(root: &AssetRoot, path: &str) -> Result<WorldTexture, String> {
    load_texture(root, path).map(|p| p.texture)
}

pub(crate) fn load_static_texture(root: &AssetRoot, path: &str, cancel: &crate::startup::Cancel, bias: u32) -> Result<WorldTexture, String> {
    texture_read::Request::open(root, path, cancel, bias)?
        .load(cancel, bias).map(|p| p.texture)
}

/// Parses one DDS buffer into a [`WorldTexture`] (see [`load_texture`]).
#[cfg(test)]
fn parse_dds_texture(bytes: &[u8]) -> Result<ParsedTexture, String> {
    parse_dds_biased(bytes, 0)
}

/// Select only a valid BC subchain. wgpu requires the top mip to be
/// block-aligned, even if the remaining chain ends at 1x1.
fn parse_dds_biased(bytes: &[u8], bias: u32) -> Result<ParsedTexture, String> {
    const MAX_DIM: u32 = 4096;
    let dds = DdsFile::parse_header(bytes).map_err(|e| format!("parse: {e}"))?;
    let (w, h) = (dds.width(), dds.height());
    let format_desc = dds.format_desc.clone();
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM {
        return Err(format!("unusable image {w}x{h} ({format_desc})"));
    }
    // wgpu requires block-compressed textures to have base dimensions that are
    // a multiple of the 4x4 block size; odd BC files (e.g. 1x1 placeholders in
    // GW) are decoded to RGBA8 on the CPU instead.
    let block_aligned = w % 4 == 0 && h % 4 == 0;
    let compressed = if block_aligned {
        match dds.format {
            DdsFormatClass::Bc1 => Some(WorldTextureFormat::Bc1),
            DdsFormatClass::Bc2 => Some(WorldTextureFormat::Bc2),
            DdsFormatClass::Bc3 => Some(WorldTextureFormat::Bc3),
            DdsFormatClass::Bc4 => Some(WorldTextureFormat::Bc4),
            DdsFormatClass::Bc5 => Some(WorldTextureFormat::Bc5),
            _ => None,
        }
    } else {
        None
    };
    if compressed.is_none()
        && matches!(
            dds.format,
            DdsFormatClass::Bc1
                | DdsFormatClass::Bc2
                | DdsFormatClass::Bc3
                | DdsFormatClass::Bc4
                | DdsFormatClass::Bc5
        )
    {
        log::debug!("texture: {w}x{h} {format_desc} is BC but not block aligned; decoding to RGBA8");
    }
    if let Some(fmt) = compressed {
        let chain = dds.mip_chain();
        if chain.mips.is_empty() {
            return Err(format!("no mip level fits in the file ({format_desc})"));
        }
        let first = chain.mips.iter().rposition(|m| m.level <= bias &&
            m.width % 4 == 0 && m.height % 4 == 0).unwrap_or(0);
        let selected = &chain.mips[first..];
        let (w,h) = (selected[0].width, selected[0].height);
        let mut data = Vec::with_capacity(selected.iter().map(|m| m.size).sum());
        for m in selected {
            let end = m
                .offset
                .checked_add(m.size)
                .ok_or_else(|| format!("mip {} offset overflow", m.level))?;
            let slice = bytes
                .get(m.offset..end)
                .ok_or_else(|| format!("mip {} out of file bounds", m.level))?;
            let expected = fmt.level_size(m.width, m.height);
            if slice.len() != expected {
                return Err(format!(
                    "mip {} holds {} bytes, expected {expected} ({format_desc})",
                    m.level,
                    slice.len()
                ));
            }
            data.extend_from_slice(slice);
        }
        let mut mips = selected.len() as u32;
        // No-mip BC file: generate the missing levels (box filter + BC
        // encode, `bc_mips.rs`). Only when the file declared a single level.
        let full = WorldTexture::full_mip_count(w, h);
        let no_mip_bc = dds.mip_count() == 1 && full > 1;
        let mut generated_mips = 0u32;
        let mut generated_bytes = 0u64;
        let mut gen_ms = 0.0f64;
        if no_mip_bc {
            let t = Instant::now();
            let generated = {
                let _z = gwe_profiler::zone!("assets/load_level/bc_mips");
                generate_bc_mips(&dds, bytes)
            };
            match generated {
                Ok(levels) => {
                    // The generated levels must fit the standard chain
                    // (halved dimensions, tight BC payload) or the texture
                    // stays base-only.
                    let mut dims = (w, h);
                    let valid = levels.len() == (full - 1) as usize
                        && levels.iter().all(|l| {
                            dims = ((dims.0 / 2).max(1), (dims.1 / 2).max(1));
                            l.width == dims.0
                                && l.height == dims.1
                                && l.data.len() == fmt.level_size(dims.0, dims.1)
                        });
                    if valid {
                        for l in &levels {
                            generated_bytes += l.data.len() as u64;
                            generated_mips += 1;
                            data.extend_from_slice(&l.data);
                        }
                        mips += generated_mips;
                    } else {
                        log::warn!(
                            "texture: generated BC mip chain of {w}x{h} ({format_desc}) does not match the expected levels; keeping the base level only"
                        );
                    }
                }
                Err(e) => log::warn!(
                    "texture: BC mip generation failed for {w}x{h} ({format_desc}): {e}; keeping the base level only"
                ),
            }
            gen_ms = t.elapsed().as_secs_f64() * 1000.0;
            if gen_ms > 0.0 {
                log::debug!(
                    "bc mips: {w}x{h} {format_desc} -> {} levels in {gen_ms:.2} ms",
                    chain.mips.len() as u32 + generated_mips
                );
            }
        }
        // A base-only file needed generation first. Discard skipped levels
        // and their reserved capacity after generation.
        let (mut w, mut h) = (w, h);
        if no_mip_bc && generated_mips > 0 && bias > 0 {
            let mut skipped = 0;
            for _ in 0..bias.min(mips - 1) {
                if w % 8 != 0 || h % 8 != 0 { break; }
                skipped += fmt.level_size(w,h);
                w /= 2;
                h /= 2;
                mips -= 1;
            }
            if skipped > 0 { data = data.split_off(skipped); }
        }
        let tex = WorldTexture::compressed(w, h, fmt, mips, data);
        if !tex.is_valid() {
            return Err(format!("compressed mip chain is inconsistent ({format_desc})"));
        }
        return Ok(ParsedTexture {
            texture: tex,
            format_desc,
            no_mip_bc,
            generated_mips,
            generated_bytes,
            gen_ms,
        });
    }
    // Unpacked formats: CPU decode of the base level to RGBA8 (as before).
    let mut dds = DdsFile::parse(bytes).map_err(|e| format!("parse: {e}"))?;
    let decode_note = dds.decode_note.clone();
    let Some(rgba8) = dds.rgba8.take() else {
        return Err(format!(
            "no decoded pixels ({format_desc}){}",
            decode_note
                .map(|n| format!(": {n}"))
                .unwrap_or_default()
        ));
    };
    if rgba8.len() != (w as usize) * (h as usize) * 4 {
        return Err(format!(
            "unusable image {w}x{h} ({} bytes, {format_desc})",
            rgba8.len()
        ));
    }
    Ok(ParsedTexture {
        texture: WorldTexture::rgba8(w, h, rgba8),
        format_desc,
        no_mip_bc: false,
        generated_mips: 0,
        generated_bytes: 0,
        gen_ms: 0.0,
    })
}

/// Load options of [`load_with_options`]: the spawn static objects, the
/// debug `--draw-colliders` overlay and the PBR-lite material conversion
/// (THM bump / specular; `--no-pbr` turns it off).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoadOptions {
    /// Load the `level.spawn` static objects (`--no-statics` turns them off).
    pub statics: bool,
    pub prop_doors: bool,
    pub probe_box: Option<u32>,
    pub probe_boxes: bool,
    /// Append the `level.cform` debug overlay (`--draw-colliders`).
    pub draw_colliders: bool,
    /// Convert THM bump maps and specular weights of the materials
    /// (`--no-pbr` disables; default on).
    /// Convert THM bump maps and specular weights of the materials
    /// (`--no-pbr` disables; default on).
    pub pbr: bool,
    /// Strict geometry (`--strict-geom`): a vertex buffer with damaged data
    /// (short record, element outside its stride, non-finite vertex value)
    /// fails the whole level load with an error instead of only being
    /// rejected in the report (plan 86 M1).
    pub strict_geometry: bool,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            statics: true,
            prop_doors: false,
            probe_box: None,
            probe_boxes: false,
            draw_colliders: false,
            pbr: true,
            strict_geometry: false,
        }
    }
}
/// Additive phase timers and copy inventory of the materials load (plan 64
/// M1): the breakdown of the "materials" phase into THM/dependency lookups,
/// material tables, grouping, batches, draw map and DDS load, plus the bytes
/// of the index buckets copied along the way.
///
/// Values are accumulated in plain `f64`/`u64` fields during the load and
/// formatted once into a report line — nothing is formatted inside the
/// per-material loop, and nothing outside a level load pays for it.
#[derive(Default)]
struct MaterialPhases {
    /// Time spent in [`MaterialResolver::resolve`] for the per-key
    /// dependencies (THM detail, bump, lightmap, hemi and the terrain detail
    /// fallback).
    deps_ms: f64,
    /// Whole per-key loop (dependency resolve + identity/material table).
    table_ms: f64,
    /// Index grouping per material identity and the identity sort.
    group_ms: f64,
    /// Batch construction (merged index buffer + [`MaterialBatch`] records +
    /// shared stub textures).
    batch_ms: f64,
    /// Visual draw map ([`build_visual_draws`]).
    draws_ms: f64,
    /// Index bytes copied from the per-key buckets into the identity groups.
    key_group_copy_bytes: u64,
    /// Index bytes copied from the identity groups into the merged buffer.
    batch_copy_bytes: u64,
}

/// Count material keys separately from files. Different lightmaps can share
/// one failed base DDS, and a failed optional dependency is not a lost base.
fn failed_base_keys(
    resolved: &[Option<ResolvedMaterial>],
    unique_pos: &HashMap<String, usize>,
    unique_texture: &[Option<u32>],
) -> usize {
    resolved
        .iter()
        .flatten()
        .filter_map(|r| r.texture_path.as_deref())
        .filter_map(|path| unique_pos.get(&path.to_ascii_lowercase()))
        .filter(|&&pos| unique_texture[pos].is_none())
        .count()
}

/// Keep the warning short. Include the most affected geometry first and
/// retain a longer, bounded inventory in the load report for asset repair.
fn missing_material_report(missing: Vec<(String, usize)>) -> Vec<String> {
    const WARN_NAMES: usize = 12;
    const REPORT_NAMES: usize = 64;
    let keys = missing.len();
    let mut total_triangles = 0;
    let mut usage = HashMap::<String, (usize, usize)>::new();
    for (name, triangles) in missing {
        total_triangles += triangles;
        let entry = usage.entry(name).or_default();
        entry.0 += 1;
        entry.1 += triangles;
    }
    let mut ranked: Vec<_> = usage.into_iter().collect();
    ranked.sort_unstable_by(|(a, (_, na)), (b, (_, nb))| nb.cmp(na).then_with(|| a.cmp(b)));
    let names = ranked.len();
    let mut summary = ranked
        .iter()
        .take(WARN_NAMES)
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if names > WARN_NAMES {
        summary.push_str(&format!(" (+{} more)", names - WARN_NAMES));
    }
    let mut lines = vec![format!(
        "missing material textures: {keys} material keys / {names} base names not in gamedata: {summary} — {total_triangles} triangles drawn with the shared stub texture, material lightmap/blend kept"
    )];
    ranked.truncate(REPORT_NAMES);
    for group in ranked.chunks(8) {
        let detail = group
            .iter()
            .map(|(name, (keys, triangles))| format!("{name} [{keys}/{triangles}]"))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("missing base DDS [keys/triangles]: {detail}"));
    }
    if names > REPORT_NAMES {
        lines.push(format!("missing base DDS: {} more omitted", names - REPORT_NAMES));
    }
    lines
}

/// Loads a whole level (geometry, material textures + batches, camera focus)
/// from an asset root.
#[cfg_attr(not(test), allow(dead_code))]
pub fn load(root_path: &str, level_arg: Option<&str>) -> Result<LevelAssets, String> {
    load_with_options(root_path, level_arg, LoadOptions::default())
}

pub(crate) mod cover_capture;
pub(crate) use cover_capture::profile as cover_capture_profile;

/// Keep the active world's Rayon jobs independent of parallel material
/// lookup, file reads and texture decoding. Foreground startup retains its
/// existing pool. Reuse this small pool across consecutive transitions.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn load_background(root: &str, level: &str, cancel: &crate::startup::Cancel) -> Result<LevelAssets, String> {
    load_background_options(root,level,cancel,LoadOptions::default())
}

pub(crate) fn load_background_options(root: &str, level: &str, cancel: &crate::startup::Cancel, opts: LoadOptions) -> Result<LevelAssets, String> {
    static WORKERS: std::sync::OnceLock<Result<rayon::ThreadPool, String>> = std::sync::OnceLock::new();
    cancel.check()?;
    let pool = WORKERS.get_or_init(|| {
        let cpus = std::thread::available_parallelism().map_or(1, usize::from);
        rayon::ThreadPoolBuilder::new()
            .num_threads(cpus.saturating_sub(2).clamp(1, 3))
            .thread_name(|n| format!("gwe-preload-{n}"))
            .build().map_err(|e| format!("asset workers: {e}"))
    }).as_ref().map_err(Clone::clone)?;
    pool.install(|| load_cancelable(root, Some(level), opts, cancel))
}

/// Loads a whole level, optionally without the spawn static objects
/// (`opts.statics = false`) or with the collider debug overlay
/// (`opts.draw_colliders = true`).
pub fn load_with_options(
    root_path: &str,
    level_arg: Option<&str>,
    opts: LoadOptions,
) -> Result<LevelAssets, String> {
    load_cancelable(root_path, level_arg, opts, &crate::startup::Cancel::default())
}

/// Budgets apply to CPU and GPU payloads owned by the world loader.
/// Driver reservations and other subsystems are reported separately.
struct WorldBudget {
    ram: usize,
    vram: usize,
    bias: u32,
}

impl WorldBudget {
    fn from_env() -> Result<Self, String> {
        Ok(Self {
            ram: crate::startup::mib("GWE_WORLD_RAM_MIB", 3072)?,
            vram: crate::startup::mib("GWE_WORLD_VRAM_MIB", 3072)?,
            bias: std::env::var("GWE_TEXTURE_MIP_BIAS").unwrap_or_else(|_| "0".into())
                .parse::<u32>().map_err(|_| "GWE_TEXTURE_MIP_BIAS: expected unsigned integer")?.min(12),
        })
    }

    fn check(&self, ram: usize, vram: usize) -> Result<(), String> {
        if ram > self.ram || vram > self.vram {
            return Err(format!("world payload budget exceeded: RAM {ram}/{} VRAM {vram}/{} bytes", self.ram, self.vram));
        }
        Ok(())
    }
}

pub fn load_cancelable(
    root_path: &str,
    level_arg: Option<&str>,
    opts: LoadOptions,
    cancel: &crate::startup::Cancel,
) -> Result<LevelAssets, String> {
    std::thread::scope(|scope| {
        let read = || gwe_items::ItemRegistry::load(std::path::Path::new(root_path));
        let registry = std::thread::Builder::new().name("gwe-item-registry".into())
            .spawn_scoped(scope, read);
        load_inner(root_path, level_arg, opts, cancel, || match registry {
            Ok(worker) => worker.join().unwrap_or_else(|e| std::panic::resume_unwind(e)),
            Err(_) => read(),
        })
    })
}

fn load_inner(
    root_path: &str,
    level_arg: Option<&str>,
    opts: LoadOptions,
    cancel: &crate::startup::Cancel,
    registry: impl FnOnce() -> gwe_items::ItemRegistry,
) -> Result<LevelAssets, String> {
    if let Some(profile) = cover_capture_profile(level_arg.unwrap_or_default())? {
        cancel.check()?;
        return Ok(cover_capture::assets(profile, registry()));
    }
    let budget = WorldBudget::from_env()?;
    let t_all = Instant::now();
    let root = AssetRoot::open(root_path).map_err(|e| e.to_string())?;
    let mut report = Vec::new();
    report.push(format!("asset root: {}", root.root_path().display()));

    let level_name = pick_level(&root, level_arg)?;
    report.push(format!("level: {level_name}"));

    // --- level.geom --------------------------------------------------------
    let geom_path = format!("levels/{level_name}/level.geom");
    let t0 = Instant::now();
    let geom_bytes = cancel.read(&root, &geom_path)
        .map_err(|e| format!("read {geom_path}: {e}"))?;
    let read_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let t1 = Instant::now();
    let geom = {
        let _z = gwe_profiler::zone!("assets/load_level/parse/geom");
        LevelGeom::parse(&geom_bytes).map_err(|e| format!("parse {geom_path}: {e}"))?
    };
    let parse_ms = t1.elapsed().as_secs_f64() * 1000.0;
    drop(geom_bytes);
    report.push(format!(
        "{geom_path}: {} bytes read ({read_ms:.1} ms), parsed ({parse_ms:.1} ms) | VBs {} IBs {} SWIs {} | vertices {} indices {}",
        std::fs::metadata(root.resolve(&geom_path).unwrap_or_default())
            .map(|m| m.len())
            .unwrap_or(0),
        geom.vertex_buffers.len(),
        geom.index_buffers.len(),
        geom.swis.len(),
        geom.total_vertices(),
        geom.total_indices()
    ));
    for w in geom.warnings.iter().take(4) {
        report.push(format!("  geom warning: {w}"));
    }
    if let Some((ver, quality)) = geom.header {
        report.push(format!("  geom header: version {ver}, quality {quality}"));
    }

    // --- `level` visual table ---------------------------------------------
    let t2 = Instant::now();
    let level_path = format!("levels/{level_name}/level");
    let level_file = match cancel.read(&root, &level_path) {
        Ok(bytes) => match {
            let _z = gwe_profiler::zone!("assets/load_level/parse/level");
            LevelFile::parse(&bytes)
        } {
            Ok(l) => {
                report.push(format!(
                    "level: {} shaders, {} visuals, {} sectors (parse {:.1} ms)",
                    l.shaders.len(),
                    l.visuals.len(),
                    l.sectors.len(),
                    t2.elapsed().as_secs_f64() * 1000.0
                ));
                Some(l)
            }
            Err(e) => return Err(format!("{level_path}: {e}")),
        },
        Err(e) => return Err(format!("{level_path}: {e}")),
    };

    // --- convert to the renderer's world mesh ------------------------------
    let t3 = Instant::now();
    let mut vertices = Vec::new();
    reserve_geometry(&mut vertices, geom.total_vertices(), 0, MAX_GEOMETRY_BYTES)
        .map_err(|e| format!("{level_path}.geom: {e}"))?;
    let slots = {
        let _z = gwe_profiler::zone!("assets/load_level/convert/vertices");
        decode_vertex_buffers(
            &level_name,
            &geom,
            opts.strict_geometry,
            &mut vertices,
            &mut report,
        )?
    };
    let decode_ms = t3.elapsed().as_secs_f64() * 1000.0;

    // --- indices, grouped by material (shader store + lightmap + blend) -----
    let t4 = Instant::now();
    let mut material_indices: HashMap<String, Vec<u32>> = HashMap::new();
    let mut material_specs: HashMap<String, MaterialSpec> = HashMap::new();
    let mut visual_spans: Vec<VisualSpan> = Vec::new();
    let mut visual_draws: Vec<VisualDrawRef>;
    let mut visual_emitted: u64 = 0;
    if let Some(level) = &level_file {
        let _z = gwe_profiler::zone!("assets/load_level/convert/indices");
        let build = build_indices_by_material(&geom, level, &slots, &mut vertices, &mut report)
            .map_err(|e| format!("{level_path}: {e}"))?;
        if build.stats.invalid > 0 || build.stats.dropped_triangles > 0 {
            let reason = format!(
                "{level_path}: partial geometry ({} invalid visuals, {} dropped triangles)",
                build.stats.invalid, build.stats.dropped_triangles
            );
            if opts.strict_geometry {
                return Err(reason);
            }
            report.push(reason);
        }
        material_indices = build.buckets;
        material_specs = build.specs;
        visual_spans = build.spans;
        visual_emitted = build.stats.emitted_indices;
    }
    if visual_emitted == 0 {
        return Err(format!("{level_path}: no valid visual index ranges"));
    }
    drop(geom);
    cancel.check()?;
    let index_ms = t4.elapsed().as_secs_f64() * 1000.0;

    // --- material batches ---------------------------------------------------
    // One batch per material identity: base texture + optional static
    // lightmap (`lmap#<sector>_1`) + optional detail texture + blend mode.
    // Materials whose base texture is not installed keep their spec
    // (lightmap / hemi / blend / water) on the shared stub texture
    // (`<base>|stub|...`); entries without any shader use the plain `""`
    // stub batch.
    // Plan 64 M1: additive phase timers / copy inventory of this phase.
    let mut phases = MaterialPhases::default();
    let t5 = Instant::now();
    let mut indices: Vec<u32> = Vec::new();
    let mut textures: Vec<WorldTexture> = Vec::new();
    let mut batches: Vec<MaterialBatch> = Vec::new();
    let mut foliage_batches = Vec::new();
    let mut batch_blend_counts: [u32; 4] = [0; 4];
    let mut lightmapped_batches = 0u32;
        let mut detail_batches = 0u32;
        let mut water_batches = 0u32;
    let lightmap_textures;
    let detail_textures;
    {
        let _z = gwe_profiler::zone!("assets/load_level/textures");
        let resolver = MaterialResolver::new(&root);
        // X-Ray's missing-texture placeholder when the root ships it
        // (`textures/ed/ed_not_existing_texture.dds`), else the 8x8 grey stub.
        let stub_file = load_stub_texture(&root);
        if stub_file.is_some() {
            report.push(format!(
                "  stub texture: {XRAY_MISSING_TEXTURE} (X-Ray missing-texture placeholder)"
            ));
        }
        let mut stub: Option<u32> = None;
        // One entry per missing base key, with the emitted triangle count.
        let mut missing_bases = Vec::new();
        // Deterministic material order (the hash map iteration is not).
        let mut keys: Vec<&String> = material_indices
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        /// One material batch identity: the resolved DDS paths and render
        /// parameters shared by every material key of the batch.
        struct BatchMaterial {
            base: String,
            lightmap: String,
            hemi: String,
            detail: String,
            detail_scale: f32,
            blend: WorldBlendMode,
            lightmap_base_uv: bool,
            bump: String,
            bump_strength: f32,
            bump_encoding: WorldBumpEncoding,
            specular: f32,
            gloss: f32,
            water: bool,
            foliage: bool,
        }
        // Material identity -> material description; also the batch grouping
        // keys. `""` is the shared stub batch.
        let mut identity_material: HashMap<String, BatchMaterial> = HashMap::new();
        // Each identity stores a total and references to its ordered key
        // buckets. Copy directly into the final IB, never a second full IB.
        let mut identity_indices: HashMap<String, (usize, Vec<&[u32]>)> = HashMap::new();
        let mut decoded_files = 0u32;
        let mut decoded_bytes: u64 = 0;
        let mut compressed_files = 0u32;
        let mut total_mips = 0u32;
        let mut decode_failed = 0u32;
        let mut no_material = 0usize;
        let mut formats: HashMap<String, u32> = HashMap::new();
        // BC1..BC5 files that stored only their base level: how many, how
        // many mip levels were generated, their payload (VRAM) and CPU time.
        let mut bc_no_mip = 0u32;
        let mut bc_gen_mips = 0u32;
        let mut bc_gen_bytes = 0u64;
        let mut bc_gen_ms = 0.0f64;

        // --- resolve every material key (its base texture name) in parallel --
        let t_resolve = Instant::now();
        let resolved: Vec<Option<ResolvedMaterial>> = {
            let _zr = gwe_profiler::zone!("assets/load_level/resolve");
            keys.par_iter()
                .map(|k| {
                    let _z = gwe_profiler::tracy_zone!(rayon, "worker/assets/resolve");
                    let base = material_specs
                        .get(k.as_str())
                        .map(|s| s.base.as_str())
                        .unwrap_or(k.as_str());
                    if base.is_empty() {
                        None
                    } else {
                        Some(resolver.resolve(base, &level_name))
                    }
                })
                .collect()
        };
        let resolve_ms = t_resolve.elapsed().as_secs_f64() * 1000.0;

        // Unique DDS files in first-occurrence order (identity = lowercase
        // virtual path; `""` selects the shared stub). Includes base textures,
        // static lightmaps (`lmap#<sector>_1`) and THM detail textures.
        let mut unique_paths: Vec<(String, String)> = Vec::new();
        let mut unique_pos: HashMap<String, usize> = HashMap::new();
        let mut key_identity: Vec<String> = Vec::with_capacity(keys.len());
        // Registers one DDS path in the unique list; returns its key.
        let mut register_path = |path: &str| -> String {
            let lower = path.to_ascii_lowercase();
            if !unique_pos.contains_key(&lower) {
                unique_pos.insert(lower.clone(), unique_paths.len());
                unique_paths.push((lower.clone(), path.to_owned()));
            }
            lower
        };
        // Plan 64 M1: the per-key dependency/table phase is timed as a whole;
        // the resolver lookups inside it are accumulated separately.
        let t_table = Instant::now();
        for (ki, key) in keys.iter().enumerate() {
            let spec = material_specs.get(key.as_str()).cloned().unwrap_or_default();
            let mut identity = String::new();
            if key.is_empty() {
                no_material += 1;
            } else if let Some(path) = resolved[ki]
                .as_ref()
                .filter(|r| r.exists)
                .and_then(|r| r.texture_path.as_deref())
            {
                let base = register_path(path);
                            // THM detail parameters of the base texture
                            // (`detail_name` + `detail_scale`; THM chunk 0x0815).
                            let mut detail = String::new();
                            let mut detail_scale = 0.0f32;
                            if let Some(thm) = resolved[ki].as_ref().and_then(|r| r.thm.as_ref()) {
                                let dn = thm.detail_name.as_deref().map(str::trim).unwrap_or("");
                                let ds = thm.detail_scale.unwrap_or(1.0);
                                if !dn.is_empty() && ds.is_finite() && ds > 0.0 {
                                    let t_dep = Instant::now();
                                    let dr = resolver.resolve(dn, &level_name);
                                    phases.deps_ms += t_dep.elapsed().as_secs_f64() * 1000.0;
                                    if dr.exists {
                                        if let Some(dp) = &dr.texture_path {
                                            detail = register_path(dp);
                                            detail_scale = ds;
                                        }
                                    }
                                }
                            }
                            // Terrain blenders (`levels\*`, `lightmap_base_uv`):
                            // the original SoC level ships no `.thm` for its
                            // single blended terrain texture, so no detail
                            // name comes from the file. Attach a neutral
                            // tiling detail map so the near ground gets
                            // sub-texel structure (X-Ray `tcdbump = uv *
                            // detail_scale`, `base * 2 * detail` fading out
                            // with distance in the world shader).
                            if detail.is_empty() && spec.lightmap_base_uv {
                                let t_dep = Instant::now();
                                let terrain_detail = terrain_detail_fallback(&resolver, &level_name);
                                phases.deps_ms += t_dep.elapsed().as_secs_f64() * 1000.0;
                                if let Some(dp) = terrain_detail {
                                    detail = register_path(&dp);
                                    detail_scale = TERRAIN_DETAIL_SCALE;
                                }
                            }
                            // PBR-lite from the base texture THM: the bump /
                            // normal map (`bump_name` when the bump mode is
                            // used — 2 = tbmUse, 3 = tbmUseParallax — else
                            // `ext_normal_map_name`), its channel layout from
                            // the DDS format, plus the specular weight
                            // (`material_weight`, X-Ray `xmaterial`) and the
                            // Blinn-Phong exponent of the THM material class.
                            let mut bump = String::new();
                            let mut bump_strength = 0.0f32;
                            let mut bump_encoding = WorldBumpEncoding::Rgb;
                            let mut specular = 0.0f32;
                            let mut gloss = 8.0f32;
                            if opts.pbr {
                                if let Some(thm) = resolved[ki].as_ref().and_then(|r| r.thm.as_ref()) {
                                    let w = thm.material_weight.unwrap_or(0.0);
                                    if w.is_finite() && w > 0.01 {
                                        specular = w.clamp(0.0, 1.0);
                                        gloss = match thm.material.unwrap_or(0) {
                                            0 => 8.0,
                                            1 => 24.0,
                                            2 => 96.0,
                                            _ => 32.0,
                                        };
                                    }
                                    let mode_used = matches!(thm.bump_mode, Some(2) | Some(3));
                                    let primary = thm
                                        .bump_name
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| mode_used && !s.is_empty());
                                    let fallback = thm
                                        .ext_normal_map_name
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty());
                                    if let Some(name) = primary.or(fallback) {
                                        let t_dep = Instant::now();
                                        let br = resolver.resolve(name, &level_name);
                                        phases.deps_ms += t_dep.elapsed().as_secs_f64() * 1000.0;
                                        if br.exists {
                                            if let Some(bp) = &br.texture_path {
                                                let enc = match br
                                                    .dds
                                                    .as_ref()
                                                    .map(|d| d.format_class)
                                                {
                                                    Some(DdsFormatClass::Bc2)
                                                    | Some(DdsFormatClass::Bc3) => {
                                                        Some(WorldBumpEncoding::Alpha)
                                                    }
                                                    Some(DdsFormatClass::Bc5) => {
                                                        Some(WorldBumpEncoding::TwoChannel)
                                                    }
                                                    // BC4 stores one channel only: no normal.
                                                    Some(DdsFormatClass::Bc4) => None,
                                                    _ => Some(WorldBumpEncoding::Rgb),
                                                };
                                                if let Some(enc) = enc {
                                                    bump = register_path(bp);
                                                    bump_strength = 1.0;
                                                    bump_encoding = enc;
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            // Static lightmap (`lmap#<sector>_1` or terrain `_lm`)
                            // and its optional hemi / sun-mask page (`_2`).
                            let mut lightmap = String::new();
                            let mut hemi = String::new();
                            if !spec.lightmap.is_empty() {
                                let t_dep = Instant::now();
                                let lr = resolver.resolve(&spec.lightmap, &level_name);
                                phases.deps_ms += t_dep.elapsed().as_secs_f64() * 1000.0;
                                if lr.exists {
                                    if let Some(lp) = &lr.texture_path {
                                        lightmap = register_path(lp);
                                    }
                                }
                            }
                            if !spec.hemi.is_empty() && !lightmap.is_empty() {
                                let t_dep = Instant::now();
                                let hr = resolver.resolve(&spec.hemi, &level_name);
                                phases.deps_ms += t_dep.elapsed().as_secs_f64() * 1000.0;
                                if hr.exists {
                                    if let Some(hp) = &hr.texture_path {
                                        hemi = register_path(hp);
                                    }
                                }
                            }
                            // Composite batch identity: every render-relevant part.
                            identity.push_str(&base);
                            if !lightmap.is_empty() {
                                identity.push('|');
                                identity.push_str(&lightmap);
                                if !hemi.is_empty() {
                                    identity.push('|');
                                    identity.push_str(&hemi);
                                }
                                if spec.lightmap_base_uv {
                                    identity.push_str("|lmuv");
                                }
                            }
                            if !detail.is_empty() {
                                identity.push('|');
                                identity.push_str(&detail);
                                identity.push('|');
                                identity.push_str(&format!("{detail_scale:.3}"));
                            }
                            if !bump.is_empty() {
                                identity.push_str("|b=");
                                identity.push_str(&bump);
                                identity.push('|');
                                identity.push_str(bump_encoding.name());
                            }
                            if specular > 0.0 {
                                identity.push_str(&format!("|sp={specular:.2}:{gloss:.0}"));
                            }
                            if spec.blend != WorldBlendMode::Opaque {
                                identity.push_str("|bl=");
                                identity.push_str(spec.blend.name());
                            }
                            if spec.foliage { identity.push_str("|leaf"); }
                            if spec.water {
                                identity.push_str("|water");
                            }
                            identity_material
                                .entry(identity.clone())
                                .or_insert_with(|| BatchMaterial {
                                    base,
                                    lightmap,
                                    hemi,
                                    detail,
                                    detail_scale,
                                    blend: spec.blend,
                                    lightmap_base_uv: spec.lightmap_base_uv,
                                    bump,
                                    bump_strength,
                                    bump_encoding,
                                    specular,
                                    gloss,
                                    water: spec.water,
                                    foliage: spec.foliage,
                                });
            } else {
                // Base texture not installed: draw the shared stub texture
                // but keep the spec's lightmap / hemi / blend / water, under
                // its own identity (`<base>|stub|lm=...|bl=...`).
                let mut lightmap = String::new();
                let mut hemi = String::new();
                if !spec.lightmap.is_empty() {
                    let t_dep = Instant::now();
                    let lr = resolver.resolve(&spec.lightmap, &level_name);
                    phases.deps_ms += t_dep.elapsed().as_secs_f64() * 1000.0;
                    if lr.exists {
                        if let Some(lp) = &lr.texture_path {
                            lightmap = register_path(lp);
                        }
                    }
                }
                if !spec.hemi.is_empty() && !lightmap.is_empty() {
                    let t_dep = Instant::now();
                    let hr = resolver.resolve(&spec.hemi, &level_name);
                    phases.deps_ms += t_dep.elapsed().as_secs_f64() * 1000.0;
                    if hr.exists {
                        if let Some(hp) = &hr.texture_path {
                            hemi = register_path(hp);
                        }
                    }
                }
                identity.push_str(&spec.base);
                identity.push_str(&stub_identity_suffix(&spec, &lightmap, &hemi));
                missing_bases.push((spec.base, material_indices[key.as_str()].len() / 3));
                identity_material
                    .entry(identity.clone())
                    .or_insert_with(|| BatchMaterial {
                        // Empty base key: `resolve_tex` maps it to the shared
                        // stub texture (file placeholder or 8x8 grey).
                        base: String::new(),
                        lightmap,
                        hemi,
                        detail: String::new(),
                        detail_scale: 0.0,
                        blend: spec.blend,
                        lightmap_base_uv: spec.lightmap_base_uv,
                        bump: String::new(),
                        bump_strength: 0.0,
                        bump_encoding: WorldBumpEncoding::Rgb,
                        specular: 0.0,
                        gloss: 8.0,
                        water: spec.water,
                        foliage: spec.foliage,
                    });
            }
            key_identity.push(identity);
        }
        phases.table_ms = t_table.elapsed().as_secs_f64() * 1000.0;
        let missing = missing_bases.len();
        if missing > 0 {
            let lines = missing_material_report(missing_bases);
            log::warn!("level '{level_name}': {}", lines[0]);
            report.extend(lines.into_iter().map(|line| format!("  {line}")));
        }

        // --- load the unique DDS files in parallel: BC files are copied as
        // GPU blocks (with their mip chain), unpacked ones decoded to RGBA8 --
        let t_parallel = Instant::now();
        let mut loaded: Vec<Result<ParsedTexture, String>> = {
            let _zd = gwe_profiler::zone!("assets/load_level/decode");
            // Base maps first, then light/detail/bump dependencies. Restore
            // source order for all publication, diagnostics and material ids.
            let bases: HashSet<_> = identity_material.values().map(|m| m.base.as_str()).collect();
            let (primary, secondary): (Vec<_>, Vec<_>) = unique_paths.iter().enumerate()
                .partition(|(_, (key, _))| bases.contains(key.as_str()));
            let geometry = vertices.len() * 4 + visual_emitted as usize * 4;
            let mut payload = geometry;
            budget.check(payload, payload)?;
            let mut out: Vec<_> = (0..unique_paths.len()).map(|_| Err(String::new())).collect();
            let mut queue_peak = 0;
            for tier in [&primary, &secondary] {
                for jobs in tier.chunks(64) {
                    cancel.check()?;
                    let requests: Vec<_> = jobs.par_iter().map(|(pos, (_, path))| {
                        (*pos, texture_read::Request::open(&root, path, cancel, budget.bias))
                    }).collect();
                    let mut pending = requests.into_iter().peekable();
                    while pending.peek().is_some() {
                        cancel.check()?;
                        let mut group = Vec::new();
                        let mut queued = 0usize;
                        while let Some((_, request)) = pending.peek() {
                            let cost = request.as_ref().map_or(0, |r| r.cost());
                            let max = (budget.ram - payload).min(192 << 20);
                            if queued + cost > max && !group.is_empty() { break; }
                            budget.check(payload + queued + cost, payload)?;
                            queued += cost;
                            group.push(pending.next().unwrap());
                        }
                        queue_peak = queue_peak.max(queued);
                        let results: Vec<_> = group.into_par_iter().map(|(pos, request)| {
                            let _z = gwe_profiler::tracy_zone!(rayon, "worker/assets/decode");
                            (pos, request.and_then(|r| r.load(cancel, budget.bias)))
                        }).collect();
                        for (pos, result) in results {
                            if let Ok(ref parsed) = result {
                                payload += parsed.texture.data.len();
                                budget.check(payload, payload)?;
                            }
                            out[pos] = result;
                        }
                    }
                }
            }
            report.push(format!("memory: DDS base={} secondary={} batch_max=64 queue_peak={queue_peak} mip_bias={}",
                primary.len(), secondary.len(), budget.bias));
            out
        };
        cancel.check()?;
        let parallel_ms = t_parallel.elapsed().as_secs_f64() * 1000.0;

        // Decode / upload every unique DDS once (base textures, static
        // lightmaps and detail textures share one texture list).
        let mut unique_texture: Vec<Option<u32>> = vec![None; unique_paths.len()];
        for pos in 0..unique_paths.len() {
            match &mut loaded[pos] {
                Ok(parsed) => {
                    let ti = textures.len() as u32;
                    decoded_files += 1;
                    decoded_bytes += parsed.texture.data.len() as u64;
                    if parsed.texture.format.is_compressed() {
                        compressed_files += 1;
                    }
                    total_mips += parsed.texture.mips;
                    if parsed.no_mip_bc {
                        bc_no_mip += 1;
                        bc_gen_mips += parsed.generated_mips;
                        bc_gen_bytes += parsed.generated_bytes;
                        bc_gen_ms += parsed.gen_ms;
                    }
                    *formats.entry(parsed.format_desc.clone()).or_default() += 1;
                    textures.push(std::mem::take(&mut parsed.texture));
                    unique_texture[pos] = Some(ti);
                }
                Err(e) => {
                    decode_failed += 1;
                    if decode_failed <= 3 {
                        report.push(format!(
                            "  texture decode failed: {}: {e}",
                            unique_paths[pos].1
                        ));
                    }
                }
            }
        }
        let failed_keys = if decode_failed == 0 {
            0
        } else {
            let failed = failed_base_keys(&resolved, &unique_pos, &unique_texture);
            let msg = format!(
                "{decode_failed} DDS files failed to decode (including dependencies), {failed} material keys lost their base texture"
            );
            log::warn!("level '{level_name}': {msg}");
            report.push(format!("  {msg}"));
            failed
        };
        let unresolved = missing + failed_keys + no_material;
        let found = keys.len() - unresolved;
        // Plan 64 M1: grouping of the index buckets per material identity.
        let t_group = Instant::now();
        // Offset of each key's indices inside its material identity group.
        let mut key_offsets: Vec<u32> = Vec::with_capacity(keys.len());
        for (ki, key) in keys.iter().enumerate() {
            let identity = key_identity[ki].clone();
            let group = identity_indices.entry(identity).or_default();
            key_offsets.push(group.0 as u32);
            let bucket = &material_indices[key.as_str()];
            group.0 += bucket.len();
            group.1.push(bucket);
        }
        // Resolve a DDS path key to its uploaded texture index (shared stub
        // when the path is empty or failed to decode).
        let resolve_tex =
            |key: &str, stub: &mut Option<u32>, textures: &mut Vec<WorldTexture>| -> u32 {
                if key.is_empty() {
                    return stub_texture_index(textures, stub, stub_file.as_ref());
                }
                match unique_pos.get(key).copied().and_then(|p| unique_texture[p]) {
                    Some(ti) => ti,
                    None => stub_texture_index(textures, stub, stub_file.as_ref()),
                }
            };
        // Largest batches first (early Z), then by material identity.
        let mut identities: Vec<(String, u32)> = identity_indices
            .iter()
            .map(|(id, v)| (id.clone(), v.0 as u32))
            .collect();
        identities.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        phases.group_ms = t_group.elapsed().as_secs_f64() * 1000.0;
        // Plan 64 M1: batch construction phase.
        let t_batch = Instant::now();
        // Material identity -> (batch index, base of its indices in `indices`).
        let mut identity_final: HashMap<String, (u16, u32)> = HashMap::new();
        let mut bump_batches = 0u32;
        let mut bump_enc_counts = [0u32; 3];
        let mut spec_batches = 0u32;
        indices.try_reserve_exact(identities.iter().map(|(_, n)| *n as usize).sum())
            .map_err(|e| format!("merged world indices: {e}"))?;
        for (identity, count) in &identities {
            let start = indices.len() as u32;
            if batches.len() > u16::MAX as usize {
                return Err(format!(
                    "level '{level_name}': too many material batches for the visual draw map"
                ));
            }
            let (
                tex_index,
                lightmap,
                hemi,
                detail,
                detail_scale,
                blend,
                lightmap_base_uv,
                bump,
                bump_strength,
                bump_encoding,
                specular,
                gloss,
                water,
                seasonal_leaves,
                winter_leaves,
                tree_wind,
            ) = if identity.is_empty() {
                (
                    stub_texture_index(&mut textures, &mut stub, stub_file.as_ref()),
                    WORLD_NO_TEXTURE,
                    WORLD_NO_TEXTURE,
                    WORLD_NO_TEXTURE,
                    0.0,
                    WorldBlendMode::Opaque,
                    false,
                    WORLD_NO_TEXTURE,
                    0.0,
                    WorldBumpEncoding::Rgb,
                    0.0,
                    8.0,
                    false,
                    false,
                    Default::default(),
                    false,
                )
            } else {
                let m = &identity_material[identity];
                if m.foliage { foliage_batches.push(start); }
                let base_i = resolve_tex(&m.base, &mut stub, &mut textures);
                // Resolve an optional material slot: an unresolved/decode
                // failed lmap, hemi, detail or bump stays disabled
                // (`WORLD_NO_TEXTURE`) rather than sampling the mid-grey
                // base stub (which would brighten or double-modulate the
                // albedo).
                let resolve_opt = |key: &str| -> u32 {
                    if key.is_empty() {
                        return WORLD_NO_TEXTURE;
                    }
                    unique_pos
                        .get(key)
                        .copied()
                        .and_then(|p| unique_texture[p])
                        .unwrap_or(WORLD_NO_TEXTURE)
                };
                let lm_i = resolve_opt(&m.lightmap);
                let hm_i = if lm_i == WORLD_NO_TEXTURE {
                    WORLD_NO_TEXTURE
                } else {
                    resolve_opt(&m.hemi)
                };
                let dt_i = resolve_opt(&m.detail);
                let detail_scale = if dt_i == WORLD_NO_TEXTURE {
                    0.0
                } else {
                    m.detail_scale
                };
                let bp_i = resolve_opt(&m.bump);
                let bump_strength = if bp_i == WORLD_NO_TEXTURE {
                    0.0
                } else {
                    m.bump_strength
                };
                let specular = if m.specular.is_finite() {
                    m.specular.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                (
                    base_i,
                    lm_i,
                    hm_i,
                    dt_i,
                    detail_scale,
                    m.blend,
                    m.lightmap_base_uv,
                    bp_i,
                    bump_strength,
                    m.bump_encoding,
                    specular,
                    m.gloss,
                    m.water,
                    m.foliage && is_seasonal_leaf_texture(&m.base),
                    winter_leaf_profile(&m.base),
                    m.foliage,
                )
            };
            let batch_index = batches.len() as u16;
            phases.batch_copy_bytes +=
                (*count as usize * std::mem::size_of::<u32>()) as u64;
            for bucket in &identity_indices[identity].1 {
                indices.extend_from_slice(bucket);
            }
            batches.push(MaterialBatch {
                index_start: start,
                index_count: *count,
                texture: tex_index,
                lightmap,
                hemi,
                detail,
                detail_scale,
                blend,
                lightmap_base_uv,
                bump,
                bump_strength,
                bump_encoding,
                specular,
                gloss,
                water,
                seasonal_leaves,
                winter_leaves,
                tree_wind,
            });
            if water {
                water_batches += 1;
            }
            if lightmap != WORLD_NO_TEXTURE {
                lightmapped_batches += 1;
            }
            if detail != WORLD_NO_TEXTURE {
                detail_batches += 1;
            }
            if bump != WORLD_NO_TEXTURE && bump_strength > 0.0 {
                bump_batches += 1;
                bump_enc_counts[match bump_encoding {
                    WorldBumpEncoding::Rgb => 0,
                    WorldBumpEncoding::Alpha => 1,
                    WorldBumpEncoding::TwoChannel => 2,
                }] += 1;
            }
            if specular > 0.0 {
                spec_batches += 1;
            }
            batch_blend_counts[match blend {
                WorldBlendMode::Opaque => 0,
                WorldBlendMode::AlphaTest => 1,
                WorldBlendMode::AlphaBlend => 2,
                WorldBlendMode::Additive => 3,
            }] += 1;
            identity_final.insert(identity.clone(), (batch_index, start));
        }
        lightmap_textures = identity_material
            .values()
            .filter(|m| !m.lightmap.is_empty())
            .map(|m| m.lightmap.as_str())
            .collect::<HashSet<_>>()
            .len() as u32;
        detail_textures = identity_material
            .values()
            .filter(|m| !m.detail.is_empty())
            .map(|m| m.detail.as_str())
            .collect::<HashSet<_>>()
            .len() as u32;
        phases.batch_ms = t_batch.elapsed().as_secs_f64() * 1000.0;
        // Plan 64 M1: visual draw map phase.
        let t_draws = Instant::now();
        visual_draws = build_visual_draws(
            &visual_spans,
            &keys,
            &key_offsets,
            &key_identity,
            &identity_final,
        );
        phases.draws_ms = t_draws.elapsed().as_secs_f64() * 1000.0;
        let textures_ms = t5.elapsed().as_secs_f64() * 1000.0;
        // The batching must not lose any triangle of the single-material path.
        if visual_emitted > 0 && indices.len() as u64 != visual_emitted {
            return Err(format!(
                "level '{level_name}': material batching lost geometry ({} indices vs {} emitted by the visual path)",
                indices.len(),
                visual_emitted
            ));
        }
        // ...and the visual -> segment map must cover the merged index buffer
        // exactly once (no lost or duplicated indices).
        let mapped_indices: u64 = visual_draws.iter().map(|v| v.index_count as u64).sum();
        if visual_emitted > 0 && mapped_indices != indices.len() as u64 {
            return Err(format!(
                "level '{level_name}': visual draw map covers {} of {} indices",
                mapped_indices,
                indices.len()
            ));
        }
        let (shader_entries, shader_valid) = level_file
            .as_ref()
            .map(|l| (l.shader_entries.len(), l.valid_shader_count()))
            .unwrap_or((0, 0));
        let mut fmt_list: Vec<String> = formats
            .iter()
            .map(|(f, n)| format!("{f} x{n}"))
            .collect();
        fmt_list.sort();
        report.push(format!(
            "materials: {} shader entries ({} non-empty), {} material keys -> {} batches (one per material identity), {} indices (single-material visual path emitted {})",
            shader_entries,
            shader_valid,
            keys.len(),
            batches.len(),
            indices.len(),
            visual_emitted
        ));
        report.push(format!(
            "material features: {} lightmapped batches ({} lmap textures), {} detail batches ({} detail textures), {} water batches, blends [{} opaque, {} alpha-test, {} alpha-blend, {} additive]",
            lightmapped_batches,
            lightmap_textures,
            detail_batches,
            detail_textures,
            water_batches,
            batch_blend_counts[0],
            batch_blend_counts[1],
            batch_blend_counts[2],
            batch_blend_counts[3]
        ));
        let bump_textures = identity_material
            .values()
            .filter(|m| !m.bump.is_empty())
            .map(|m| m.bump.as_str())
            .collect::<HashSet<_>>()
            .len() as u32;
        let pbr_line = format!(
            "pbr: {} bump batches ({} bump textures; encodings rgb {} / alpha {} / two-channel {}), {} specular batches (THM material_weight){}",
            bump_batches,
            bump_textures,
            bump_enc_counts[0],
            bump_enc_counts[1],
            bump_enc_counts[2],
            spec_batches,
            if opts.pbr { "" } else { " — disabled (--no-pbr)" }
        );
        report.push(pbr_line.clone());
        log::info!("{pbr_line}");
        let stub_desc = if stub_file.is_some() {
            XRAY_MISSING_TEXTURE
        } else {
            "8x8 grey"
        };
        report.push(format!(
            "textures: {} uploaded ({} DDS files, {:.1} MB payload, {} compressed, {} mips) for {} material keys — {} found, {} missing, {} decode failed, {} without shader/texture -> shared stub ({stub_desc}; missing-base materials keep their lightmap/blend in own batches) | formats [{}] | resolve {:.1} ms (par), load {:.1} ms (par), resolve+load+upload {:.1} ms",
            textures.len(),
            decoded_files,
            decoded_bytes as f64 / (1024.0 * 1024.0),
            compressed_files,
            total_mips,
            keys.len(),
            found,
            missing,
            failed_keys,
            no_material,
            fmt_list.join(", "),
            resolve_ms,
            parallel_ms,
            textures_ms
        ));
        report.push(format!(
            "bc mips: {} no-mip BC1..BC5 DDS of {} textures -> {} generated levels (+{:.2} MB payload/VRAM), generation CPU sum {:.1} ms (parallel inside the texture load)",
            bc_no_mip,
            decoded_files,
            bc_gen_mips,
            bc_gen_bytes as f64 / (1024.0 * 1024.0),
            bc_gen_ms
        ));
        // Plan 64 M1: the additive breakdown of the phase — THM/dependency
        // lookups, material tables, grouping, batches, draw map and the DDS
        // load — so the "materials minus resolve minus load" remainder is
        // visible per sub-phase. One formatted line per load.
        let accounted_ms = resolve_ms
            + phases.table_ms
            + parallel_ms
            + phases.group_ms
            + phases.batch_ms
            + phases.draws_ms;
        report.push(format!(
            "material phases: base resolve {resolve_ms:.1} ms (incl. THM), dependencies {:.1} ms (THM detail/bump/lmap/hemi), tables {:.1} ms, grouping {:.1} ms, batches {:.1} ms, draw map {:.1} ms, DDS load {parallel_ms:.1} ms (BC mips {bc_gen_ms:.1} ms), other {:.1} ms of {textures_ms:.1} ms | index copies {:.2} MB (key->group {:.2}, group->mesh {:.2})",
            phases.deps_ms,
            (phases.table_ms - phases.deps_ms).max(0.0),
            phases.group_ms,
            phases.batch_ms,
            phases.draws_ms,
            (textures_ms - accounted_ms).max(0.0),
            (phases.key_group_copy_bytes + phases.batch_copy_bytes) as f64 / (1024.0 * 1024.0),
            phases.key_group_copy_bytes as f64 / (1024.0 * 1024.0),
            phases.batch_copy_bytes as f64 / (1024.0 * 1024.0),
        ));
        log::info!(
            "level '{level_name}': {} shader entries, {} material keys -> {} batches, {} indices, {} textures uploaded ({} DDS, {:.1} MB, {} compressed, {} mips), {:.1} ms (resolve {:.1}, load {:.1})",
            shader_entries,
            keys.len(),
            batches.len(),
            indices.len(),
            textures.len(),
            decoded_files,
            decoded_bytes as f64 / (1024.0 * 1024.0),
            compressed_files,
            total_mips,
            textures_ms,
            resolve_ms,
            parallel_ms
        );
        if unresolved > 0 {
            log::warn!(
                "level '{level_name}': {} of {} material textures unresolved ({} found/decoded, {} missing, {} decode failed, {} without shader) — missing-base materials draw the shared stub with their lightmap/blend kept, shader-less ones the plain stub",
                unresolved,
                keys.len(),
                found,
                missing,
                failed_keys,
                no_material
            );
        }
    }
    let textures_total_ms = t5.elapsed().as_secs_f64() * 1000.0;
    debug_assert!(!textures.is_empty() || batches.is_empty());
    // Primary texture: the largest decoded one (single-texture fallback).
    let mut primary = 0usize;
    let mut primary_area = 0u64;
    for (i, t) in textures.iter().enumerate() {
        let area = t.width as u64 * t.height as u64;
        if area > primary_area {
            primary_area = area;
            primary = i;
        }
    }
    // Keep an index into the existing payload for the NPC fallback.
    let primary_clone_bytes = 0u64;
    texture_read::report_cache();
    let textures_payload_bytes: u64 = textures.iter().map(|t| t.data.len() as u64).sum();
    report.push(format!(
        "material copies: primary texture clone {:.2} MB, texture payload {:.2} MB, key->group index copies {:.2} MB, group->mesh index copies {:.2} MB, mesh vertices {:.2} MB, mesh indices {:.2} MB",
        primary_clone_bytes as f64 / (1024.0 * 1024.0),
        textures_payload_bytes as f64 / (1024.0 * 1024.0),
        phases.key_group_copy_bytes as f64 / (1024.0 * 1024.0),
        phases.batch_copy_bytes as f64 / (1024.0 * 1024.0),
        (vertices.len() * std::mem::size_of::<f32>()) as f64 / (1024.0 * 1024.0),
        (indices.len() * std::mem::size_of::<u32>()) as f64 / (1024.0 * 1024.0),
    ));

    let mut mesh = WorldMesh { vertices, indices };
    if mesh.is_empty() {
        return Err(format!(
            "level '{level_name}': no drawable geometry decoded ({} vertices, {} indices)",
            mesh.vertex_count(),
            mesh.indices.len()
        ));
    }
    // Water surface height grid (wading slowdown + underwater detail culling).
    let water = WaterField::from_level(&mesh, &batches);
    report.push(water.stats_line());
    log::info!("{}", water.stats_line());
    report.push(format!(
        "world mesh: {} vertices, {} indices ({} triangles) | decode {decode_ms:.1} ms, indices {index_ms:.1} ms, materials {textures_total_ms:.1} ms",
        mesh.vertex_count(),
        mesh.indices.len(),
        mesh.triangle_count()
    ));
    let mesh_aabb = mesh.aabb();
    if let Some(a) = mesh_aabb {
        report.push(format!(
            "  mesh aabb: [{:.1}, {:.1}, {:.1}] .. [{:.1}, {:.1}, {:.1}]",
            a[0], a[1], a[2], a[3], a[4], a[5]
        ));
    }
    drop(material_indices);
    // --- world bounds of the visual table (R-1 frustum culling) ----------
    let mut bounds = match &level_file {
        Some(level) => {
            let t = Instant::now();
            let lb = {
                let _z = gwe_profiler::zone!("assets/load_level/bounds");
                LevelBounds::for_render(level)
            };
            report.push(format!(
                "bounds: {} visuals | {} without usable bounds | {} triangles | {:.1} ms",
                lb.visuals.len(),
                lb.no_bounds_visuals,
                lb.total_triangles,
                t.elapsed().as_secs_f64() * 1000.0
            ));
            lb
        }
        None => LevelBounds::default(),
    };
    let mapped_indices: u64 = visual_draws.iter().map(|v| v.index_count as u64).sum();
    report.push(format!(
        "visual draw map: {} visuals -> {} index ranges covering {} of {} indices in {} batches",
        visual_draws.len(),
        visual_draws.len(),
        mapped_indices,
        mesh.indices.len(),
        batches.len()
    ));
    let indoor_lamps = level_file.map(|level| level.point_lights).unwrap_or_default();

    // --- level.cform (AABB for the camera) ---------------------------------
    let cform_path = format!("levels/{level_name}/level.cform");
    let mut cform_aabb: Option<[f32; 6]> = None;
    let mut collision = None;
    let mut rain_cover = None;
    if root.exists(&cform_path) {
        let t = Instant::now();
        match cancel.read(&root, &cform_path) {
            Ok(bytes) => {
                let t_read = t.elapsed().as_secs_f64() * 1000.0;
                let tp = Instant::now();
                match {
                    let _z = gwe_profiler::zone!("assets/load_level/parse/cform");
                    CformMesh::parse(&bytes)
                } {
                    Ok(cf) => {
                        let a = cf.aabb;
                        let valid = a.iter().all(|v| v.is_finite())
                            && a[3] > a[0]
                            && a[4] > a[1]
                            && a[5] > a[2];
                        report.push(format!(
                            "{cform_path}: {} bytes (read {t_read:.1} ms, parse {:.1} ms) | {} verts, {} faces | aabb [{:.1}, {:.1}, {:.1}] .. [{:.1}, {:.1}, {:.1}]",
                            bytes.len(),
                            tp.elapsed().as_secs_f64() * 1000.0,
                            cf.vertices.len(),
                            cf.faces.len(),
                            a[0], a[1], a[2], a[3], a[4], a[5]
                        ));
                        if valid {
                            cform_aabb = Some(a);
                            let started = Instant::now();
                            // Only authored foliage materials are permeable. Missing
                            // data must not accidentally convert a concrete roof.
                            let table = cancel.read(&root, "gamemtl.xr").ok()
                                .and_then(|bytes| gwe_assets_xray::GameMaterials::parse(&bytes).ok());
                            let foliage = table.as_ref().map(|t| t.foliage_ids()).unwrap_or_default();
                            let water: Vec<_> = table.iter().flat_map(|t| &t.materials).filter_map(|m| {
                                let leaf = m.name.rsplit(['/', '\\']).next()?;
                                (leaf.eq_ignore_ascii_case("water") || leaf.eq_ignore_ascii_case("water_radiation"))
                                    .then(|| u16::try_from(m.id).ok()).flatten()
                            }).collect();
                            let triangles = cf.faces.iter().filter_map(|face| {
                                let [a, b, c] = face.v.map(|i| cf.vertices.get(i as usize));
                                Some(([*a?, *b?, *c?], foliage.contains(&face.material), water.contains(&face.material)))
                            });
                            rain_cover = gwe_render::rain_cover::RainCover::from_surface_triangles(a, triangles);
                            if let Some(cover) = &mut rain_cover {
                                report.push(format!("  snow: {} leaf batches, foliage materials {foliage:?}", foliage_batches.len()));
                                cover.set_foliage_batches(foliage_batches);
                                report.push(format!("ice: water materials {water:?}, shore bytes {}", cover.shore_bytes()));
                                let [x, z] = cover.dimensions();
                                report.push(format!("rain cover: {x}x{z} cells, {:.1} ms bake",
                                    started.elapsed().as_secs_f64() * 1000.0));
                            }
                        } else {
                            report.push("  cform aabb is degenerate — using mesh bounds".to_string());
                        }
                        collision = Some((cf, bytes.len()));
                    }
                    Err(e) => report.push(format!("{cform_path}: parse failed: {e}")),
                }
            }
            Err(e) => report.push(format!("{cform_path}: read failed: {e}")),
        }
    } else {
        report.push(format!("{cform_path}: not present — using mesh bounds"));
    }
    let focus = match (cform_aabb, mesh_aabb) {
        (Some(a), _) => ViewFocus::from_aabb(a),
        (None, Some(a)) => ViewFocus::from_aabb(a),
        _ => ViewFocus::default(),
    };
    report.push(format!(
        "camera focus: center ({:.1}, {:.1}, {:.1}) radius {:.1}",
        focus.center.x, focus.center.y, focus.center.z, focus.radius
    ));

    // --- spawn static objects + debug collider overlay --------------------
    cancel.check()?;
    let registry = registry();
    let catalogue = std::path::Path::new(root_path).join("gamedata/configs/game_maps_single.ltx");
    let underground = std::fs::read(catalogue).is_ok_and(|data| {
        gwe_net_session::player::underground_map(&String::from_utf8_lossy(&data), &level_name)
    });
    let statics_stats = crate::statics::append_to_level(
        &root,
        &registry,
        cancel,
        budget.bias,
        &level_name,
        underground,
        crate::statics::StaticOptions {
            statics: opts.statics,
            prop_doors: opts.prop_doors,
            probe_box: opts.probe_box,
            probe_boxes: opts.probe_boxes,
            draw_colliders: opts.draw_colliders,
            pbr: opts.pbr,
        },
        collision.as_ref().map(|(mesh, _)| mesh),
        [focus.center.x, focus.center.y, focus.center.z],
        &mut mesh,
        &mut textures,
        &mut batches,
        &mut bounds,
        &mut visual_draws,
        &mut report,
    );
    report.push(format!(
        "static pass: {:.1} ms ({} placed objects, {} collider edges, {} new batches)",
        statics_stats.load_ms,
        statics_stats.objects_placed,
        statics_stats.collider_edges,
        statics_stats.batches
    ));
    report.push(format!(
        "level load done: {:.1} ms total (CPU)",
        t_all.elapsed().as_secs_f64() * 1000.0
    ));
    cancel.check()?;
    let geometry = (mesh.vertices.len() + mesh.indices.len()) * 4;
    let texture_bytes: usize = textures.iter().map(|t| t.data.len()).sum();
    let vram = geometry + texture_bytes;
    let collision_bytes = collision.as_ref().map_or(0, |(mesh, _)|
        std::mem::size_of_val(mesh.vertices.as_slice()) + std::mem::size_of_val(mesh.faces.as_slice()));
    let ram = (mesh.vertices.capacity() + mesh.indices.capacity()) * 4
        + textures.iter().map(|t| t.data.capacity()).sum::<usize>()
        + std::mem::size_of_val(batches.as_slice()) + std::mem::size_of_val(bounds.visuals.as_slice())
        + std::mem::size_of_val(visual_draws.as_slice()) + collision_bytes;
    budget.check(ram, vram)?;
    report.push(format!("memory: world geometry={geometry} textures={texture_bytes} cform={collision_bytes} ram={ram}/{} vram={vram}/{} cpu_gpu_payload_overlap={}",
        budget.ram, budget.vram, ram - collision_bytes + vram));
    let npc_openable_doors = if opts.prop_doors {
        crate::moving_prop::npc_openable_doors(&root, statics_stats.spawn.as_ref())
    } else {
        HashSet::new()
    };
    Ok(LevelAssets {
        underground,
        indoor_lamps,
        level_name,
        mesh,
        primary_texture: primary,
        collision,
        registry: Some(registry),
        spawn: statics_stats.spawn,
        npc_openable_doors,
        door_boxes: statics_stats.door_boxes,
        textures,
        batches,
        visuals: visual_draws,
        bounds,
        moving_prop: None,
        static_visuals: statics_stats.spawn_visuals,
        water,
        rain_cover,
        focus,
        report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elem(type_: u8, offset: u16) -> VertexElement {
        VertexElement {
            stream: 0,
            offset,
            type_,
            method: 0,
            usage: 0,
            usage_index: 0,
        }
    }

    #[test]
    fn decode_float3() {
        let raw: Vec<u8> = [1.0f32, -2.5, 3.25]
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let v = decode_element(&raw, &elem(2, 0)).unwrap();
        assert_eq!((v[0], v[1], v[2]), (1.0, -2.5, 3.25));
        assert_eq!(v[3], 1.0);
    }

    #[test]
    fn decode_float2_with_offset() {
        let mut raw = vec![0u8; 8];
        raw.extend_from_slice(&0.25f32.to_le_bytes());
        raw.extend_from_slice(&0.75f32.to_le_bytes());
        let v = decode_element(&raw, &elem(1, 8)).unwrap();
        assert_eq!((v[0], v[1]), (0.25, 0.75));
    }

    #[test]
    fn decode_half_float_2() {
        // 1.0 = 0x3C00, 0.5 = 0x3800
        let raw = [0x00u8, 0x3c, 0x00, 0x38];
        let v = decode_element(&raw, &elem(15, 0)).unwrap();
        assert_eq!((v[0], v[1]), (1.0, 0.5));
    }

    #[test]
    fn decode_rejects_bad_input() {
        // D3DCOLOR is not decoded.
        assert!(decode_element(&[0u8; 16], &elem(4, 0)).is_none());
        // Truncated payload.
        assert!(decode_element(&[0u8; 4], &elem(2, 0)).is_none());
        // Out-of-bounds offset.
        assert!(decode_element(&[0u8; 4], &elem(0, 12)).is_none());
    }

    #[test]
    fn dec3n_decodes_three_signed_10_bit_fields() {
        let dec = |word: u32| {
            let raw = word.to_le_bytes();
            let v = decode_element(&raw, &elem(14, 0)).expect("DEC3N decodes");
            [v[0], v[1], v[2]]
        };
        let field = |v: i32| (v as u32) & 0x3ff;
        let pack = |x: i32, y: i32, z: i32| field(x) | (field(y) << 10) | (field(z) << 20);
        let close = |got: [f32; 3], want: [f32; 3]| {
            for i in 0..3 {
                assert!(
                    (got[i] - want[i]).abs() < 1e-6,
                    "component {i}: {} vs {}",
                    got[i],
                    want[i]
                );
            }
        };
        // Zero and the two ignored top bits.
        close(dec(0), [0.0, 0.0, 0.0]);
        close(dec(0xc000_0000), [0.0, 0.0, 0.0]);
        // Each field independently: 0, ±1, ±511 and the negative boundary
        // -512, which saturates to -1.0.
        for (v, want) in [
            (0, 0.0f32),
            (1, 1.0 / 511.0),
            (-1, -1.0 / 511.0),
            (511, 1.0),
            (-511, -1.0),
            (-512, -1.0),
        ] {
            close(dec(pack(v, 0, 0)), [want, 0.0, 0.0]);
            close(dec(pack(0, v, 0)), [0.0, want, 0.0]);
            close(dec(pack(0, 0, v)), [0.0, 0.0, want]);
            // Bits 30..31 never leak into the fields.
            close(dec(pack(v, 0, 0) | 0xc000_0000), [want, 0.0, 0.0]);
        }
        // Every single bit of the 32-bit word.
        for shift in 0..32u32 {
            let got = dec(1u32 << shift);
            for (c, g) in got.iter().enumerate() {
                let in_field = shift >= c as u32 * 10 && shift < c as u32 * 10 + 10;
                assert!(
                    in_field || *g == 0.0,
                    "bit {shift} leaked into component {c}: {g}"
                );
            }
            if shift < 30 {
                let component = (shift / 10) as usize;
                let k = shift % 10;
                // Bit 9 of a field is the sign bit (-512) and saturates to -1.
                let want = if k == 9 {
                    -1.0
                } else {
                    (1u32 << k) as f32 / 511.0
                };
                assert!(
                    (got[component] - want).abs() < 1e-6,
                    "bit {shift}: component {component} {} vs {want}",
                    got[component]
                );
            }
        }
        // Regression words of the old 11:11:10 decoder: `0x800` used to decode
        // exactly like `0` (it is bit 1 of Y -> 2/511) and `0x3ff` used to
        // give X = 2.0019 (it is X = -1/511, the old X field took 11 bits).
        close(dec(0x800), [0.0, 2.0 / 511.0, 0.0]);
        close(dec(0x3ff), [-1.0 / 511.0, 0.0, 0.0]);
        // Mixed words.
        close(dec(pack(-512, 511, 1)), [-1.0, 1.0, 1.0 / 511.0]);
        close(dec(pack(-1, -512, 511) | 0xc000_0000), [-1.0 / 511.0, -1.0, 1.0]);
        close(dec(pack(511, -1, -512)), [1.0, -1.0 / 511.0, -1.0]);
    }

    #[test]
    fn interval_subtraction() {
        assert_eq!(subtract_intervals(&[], 3, 12), vec![(3, 12)]);
        assert_eq!(subtract_intervals(&[(0, 6)], 3, 12), vec![(6, 12)]);
        assert_eq!(subtract_intervals(&[(0, 12)], 3, 12), Vec::new());
        assert_eq!(
            subtract_intervals(&[(0, 4), (8, 10)], 0, 12),
            vec![(4, 8), (10, 12)]
        );
    }

    #[test]
    fn interval_insert_merges() {
        let mut c = Vec::new();
        insert_interval(&mut c, 6, 9);
        insert_interval(&mut c, 0, 3);
        insert_interval(&mut c, 2, 7);
        assert_eq!(c, vec![(0, 9)]);
    }

    #[test]
    fn stub_texture_is_a_valid_neutral_image() {
        let t = stub_texture();
        assert!(t.is_valid());
        assert_eq!(t.data.len(), (t.width * t.height * 4) as usize);
        // Every pixel is the same neutral grey with full alpha.
        for px in t.data.chunks_exact(4) {
            assert_eq!(px[0], px[1]);
            assert_eq!(px[1], px[2]);
            assert_eq!(px[3], 255);
        }
    }

    /// Builds a legacy DXT1 (BC1) DDS file: 4-byte magic + 124-byte header +
    /// `payload`.
    pub(super) fn synthetic_dxt1_dds(width: u32, height: u32, mip_count: u32, payload: &[u8]) -> Vec<u8> {
        let mut b = Vec::with_capacity(128 + payload.len());
        b.extend_from_slice(b"DDS ");
        b.extend_from_slice(&124u32.to_le_bytes()); // dwSize
        b.extend_from_slice(&0x0002_1007u32.to_le_bytes()); // CAPS|HEIGHT|WIDTH|PIXELFORMAT|MIPMAPCOUNT
        b.extend_from_slice(&height.to_le_bytes());
        b.extend_from_slice(&width.to_le_bytes());
        b.extend_from_slice(&(payload.len() as u32).to_le_bytes()); // pitch/linear size
        b.extend_from_slice(&0u32.to_le_bytes()); // depth
        b.extend_from_slice(&mip_count.to_le_bytes());
        for _ in 0..11 {
            b.extend_from_slice(&0u32.to_le_bytes()); // reserved1
        }
        // DDS_PIXELFORMAT
        b.extend_from_slice(&32u32.to_le_bytes());
        b.extend_from_slice(&4u32.to_le_bytes()); // DDPF_FOURCC
        b.extend_from_slice(b"DXT1");
        for _ in 0..5 {
            b.extend_from_slice(&0u32.to_le_bytes()); // bit count + masks
        }
        b.extend_from_slice(&0x0040_1008u32.to_le_bytes()); // caps: COMPLEX|TEXTURE|MIPMAP
        b.extend_from_slice(&0u32.to_le_bytes()); // caps2
        b.extend_from_slice(&0u32.to_le_bytes()); // caps3
        b.extend_from_slice(&0u32.to_le_bytes()); // caps4
        b.extend_from_slice(&0u32.to_le_bytes()); // reserved2
        b.extend_from_slice(payload);
        b
    }

    #[test]
    fn payload_budget_accepts_boundary_rejects_each_excess() {
        let b = WorldBudget { ram: 80, vram: 60, bias: 0 };
        assert!(b.check(80, 60).is_ok());
        assert!(b.check(81, 60).is_err());
        assert!(b.check(80, 61).is_err());
    }

    #[test]
    fn mip_bias_keeps_aligned_tail_and_exact_bytes() {
        let payload = (0u8..56).collect::<Vec<_>>();
        let bytes = synthetic_dxt1_dds(8, 8, 4, &payload);
        let parsed = parse_dds_biased(&bytes, 20).unwrap();
        let tex = parsed.texture;
        assert!(tex.is_valid());
        assert_eq!((tex.width, tex.height, tex.mips), (4, 4, 3));
        assert_eq!(tex.data[..], payload[32..]);
        let base = synthetic_dxt1_dds(8, 8, 1, &payload[..32]);
        let tex = parse_dds_biased(&base, 1).unwrap().texture;
        assert_eq!((tex.width, tex.height, tex.mips), (4, 4, 3));
        assert!(tex.is_valid());
    }

    #[test]
    fn parse_dds_texture_keeps_bc_blocks_and_mip_chain() {
        // 8x8 DXT1: base 4 blocks (32 bytes) + 4x4 mip (8 bytes).
        let mut payload = vec![0u8; 32];
        for (i, v) in payload.iter_mut().enumerate() {
            *v = i as u8;
        }
        payload.extend_from_slice(&[0xAA; 8]);
        let bytes = synthetic_dxt1_dds(8, 8, 2, &payload);
        let p = parse_dds_texture(&bytes).expect("parse BC1 dds");
        let (tex, desc) = (&p.texture, &p.format_desc);
        assert!(desc.contains("DXT1"), "desc: {desc}");
        assert_eq!(tex.format, WorldTextureFormat::Bc1);
        assert_eq!((tex.width, tex.height), (8, 8));
        assert_eq!(tex.mips, 2);
        assert_eq!(tex.data.len(), 32 + 8);
        assert_eq!(&tex.data[..32], &payload[..32]);
        assert_eq!(&tex.data[32..], &[0xAA; 8]);
        assert!(tex.is_valid());
        assert_eq!(tex.mip(1), Some((4, 4, 32..40)));
        assert!(!p.no_mip_bc, "declared 2 mips: nothing generated");
        assert_eq!(p.generated_mips, 0);
    }

    #[test]
    fn parse_dds_texture_generates_mip_chain_for_no_mip_bc() {
        // 8x8 DXT1 that stores only its base level (`mip_count() == 1`):
        // levels 1..3 (4x4, 2x2, 1x1; 8 bytes each) are generated (BC1).
        let mut payload = vec![0u8; 32];
        for (i, v) in payload.iter_mut().enumerate() {
            *v = (i * 7) as u8;
        }
        let bytes = synthetic_dxt1_dds(8, 8, 1, &payload);
        let p = parse_dds_texture(&bytes).expect("parse no-mip BC1 dds");
        let tex = &p.texture;
        assert!(p.no_mip_bc, "single-level BC file must be detected");
        assert_eq!(p.generated_mips, 3, "4x4 + 2x2 + 1x1 generated");
        assert_eq!(p.generated_bytes, 3 * 8);
        assert_eq!(tex.format, WorldTextureFormat::Bc1);
        assert_eq!(tex.mips, 4);
        assert_eq!(tex.data.len(), 32 + 24);
        assert!(tex.is_valid(), "generated chain must match the packed size");
        assert_eq!(&tex.data[..32], &payload[..]);
        assert_eq!(tex.mip(1).map(|m| (m.0, m.1)), Some((4, 4)));
        assert_eq!(tex.mip(3).map(|m| (m.0, m.1)), Some((1, 1)));
        assert_eq!(tex.mip(4), None);
        // A 1x1 BC1 cannot have mips: nothing is generated, still valid.
        let tiny = synthetic_dxt1_dds(1, 1, 1, &[0u8; 8]);
        let tp = parse_dds_texture(&tiny).expect("1x1 BC1");
        assert_eq!(tp.generated_mips, 0);
        assert_eq!(tp.texture.mips, 1);
        assert!(tp.texture.is_valid());
        // A file that already stores its chain keeps it untouched.
        let mut two = payload.clone();
        two.extend_from_slice(&[0x55; 8]);
        let bytes2 = synthetic_dxt1_dds(8, 8, 2, &two);
        let p2 = parse_dds_texture(&bytes2).expect("2-mip BC1");
        assert_eq!(p2.texture.mips, 2);
        assert_eq!(p2.generated_mips, 0);
        assert!(!p2.no_mip_bc);
        assert_eq!(&p2.texture.data[..40], &two[..]);
    }

    #[test]
    fn parse_dds_texture_rejects_truncated_and_unsupported() {
        // Declared 3 mips but only the base level fits: mips are cut to what
        // the file holds (base only) instead of failing.
        let mut payload = vec![0u8; 32];
        payload.extend_from_slice(&[1u8; 8]);
        let bytes = synthetic_dxt1_dds(8, 8, 3, &payload);
        let cut = parse_dds_texture(&bytes).expect("cut chain still loads");
        assert_eq!(cut.texture.mips, 2);
        assert!(cut.texture.is_valid());
        assert!(!cut.no_mip_bc, "declared chain (3) is not a no-mip file");
        // No pixel payload at all -> error.
        let empty = synthetic_dxt1_dds(8, 8, 1, &[]);
        assert!(parse_dds_texture(&empty).is_err());
        // Not a DDS -> error.
        assert!(parse_dds_texture(b"not a dds").is_err());
    }

    fn test_shader_entries() -> Vec<gwe_assets_xray::LevelShader> {
        vec![
            gwe_assets_xray::LevelShader::parse(0, ""),
            gwe_assets_xray::LevelShader::parse(1, "default/crete\\crete_a,lmap#1_1"),
            gwe_assets_xray::LevelShader::parse(2, "def_vertex/mtl\\tile_b"),
            gwe_assets_xray::LevelShader::parse(3, "default/lmap#2_1"),
        ]
    }

    fn test_visual(
        shader_id: u16,
        index_base: u32,
        index_count: u32,
    ) -> gwe_assets_xray::LevelVisual {
        use gwe_assets_xray::ogf::OgfBufferRef;
        use gwe_assets_xray::{OgfFile, OgfGeomContainer};
        gwe_assets_xray::LevelVisual {
            vtype: 1,
            shader_id,
            vertex_count: 3,
            index_count,
            container: Some(OgfGeomContainer {
                vertex: OgfBufferRef {
                    id: 0,
                    base: 0,
                    count: 6,
                },
                index: OgfBufferRef {
                    id: 0,
                    base: index_base,
                    count: index_count,
                },
            }),
            swi_count: 0,
            ogf: OgfFile::default(),
        }
    }

    #[test]
    fn material_keys_come_from_the_shader_base_texture() {
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            ..Default::default()
        };
        let key = |id: u16| {
            let v = test_visual(id, 0, 3);
            visual_material_key(&level, &v)
        };
        assert_eq!(key(1).as_deref(), Some("crete\\crete_a"));
        assert_eq!(key(2).as_deref(), Some("mtl\\tile_b"));
        // Reserved entry 0, missing entries and lightmap-only entries have no
        // usable base texture and fall back to the shared stub.
        assert_eq!(key(0), None);
        assert_eq!(key(3), None);
        assert_eq!(key(99), None);
    }

    #[test]
    fn tree_budget_and_malformed_references_fail_before_reserving() {
        let mut vertices = Vec::new();
        assert!(reserve_geometry(&mut vertices, 65_536 * 4096, 3, MAX_GEOMETRY_BYTES).is_err());
        assert!(reserve_geometry(&mut vertices, 1, 3, 64).is_err());
        assert!(reserve_geometry(&mut vertices, u64::MAX, 0, u64::MAX).is_err());
        assert_eq!(vertices.capacity(), 0);

        let mut visual = test_visual(0, 0, 3);
        visual.vtype = mt_type::MT_TREE_ST;
        let level = LevelFile { visuals: vec![visual; 4096], ..Default::default() };
        let mut geom = LevelGeom::default();
        let slots = [Some(VbSlot { base: 0, count: 6 })];
        let result = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut Vec::new());
        assert!(result.unwrap().buckets.is_empty());
        assert_eq!(vertices.capacity(), 0);
        geom.index_buffers.push(gwe_assets_xray::GeomIndexBuffer {
            index_count: 3,
            raw: vec![0, 0, 1, 0, 6, 0],
        });
        let result = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut Vec::new());
        assert!(result.is_err());
        assert_eq!(vertices.capacity(), 0);
    }

    #[test]
    fn indices_are_grouped_by_material_without_losing_triangles() {
        // One VB slot (6 vertices) and two index buffers: ib0 has two
        // triangles, visuals reference the same range twice (duplicate).
        let geom = LevelGeom {
            vertex_buffers: Vec::new(),
            index_buffers: vec![
                gwe_assets_xray::GeomIndexBuffer {
                    index_count: 6,
                    raw: [0u16, 1, 2, 1, 2, 0]
                        .iter()
                        .flat_map(|i| i.to_le_bytes())
                        .collect(),
                },
                gwe_assets_xray::GeomIndexBuffer {
                    index_count: 6,
                    raw: [0u16, 2, 1, 0, 1, 2]
                        .iter()
                        .flat_map(|i| i.to_le_bytes())
                        .collect(),
                },
            ],
            ..Default::default()
        };
        let slots = vec![Some(VbSlot {
            base: 100,
            count: 6,
        })];
        let mut visuals = vec![
            // shader 1 (crete_a): ib0 triangle 0
            test_visual(1, 0, 3),
            // shader 2 (tile_b): ib0 triangle 1
            test_visual(2, 3, 3),
            // shader 2 again: same range as the very first visual -> skipped
            test_visual(2, 0, 3),
            // shader 0 (no shader): ib1 triangle 0 -> stub bucket
            test_visual(0, 0, 3),
        ];
        // Point the last visual at ib1 through a different container index.
        visuals[3].container.as_mut().unwrap().index.id = 1;
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals,
            ..Default::default()
        };
        let mut report = Vec::new();
        let mut vertices: Vec<f32> = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        let buckets = &build.buckets;
        let stats = &build.stats;
        assert_eq!(stats.emitted_indices, 9, "three triangles emitted");
        assert_eq!(
            buckets[&"crete\\crete_a|lm=lmap#1_1".to_string()],
            vec![100, 101, 102]
        );
        assert_eq!(buckets[&"mtl\\tile_b".to_string()], vec![101, 102, 100]);
        // ib1 triangle [0,2,1] belongs to the visuals without a shader ("").
        assert_eq!(buckets[&String::new()], vec![100, 102, 101]);
        let total: usize = buckets.values().map(|v| v.len()).sum();
        assert_eq!(total as u64, stats.emitted_indices);
        // One span per visual that emitted triangles: the duplicate (visual 2
        // re-references visual 0's range) emits nothing and has no span.
        let spans: Vec<(u32, &str, u32, u32)> = build
            .spans
            .iter()
            .map(|s| (s.visual, s.key.as_str(), s.offset, s.count))
            .collect();
        assert_eq!(
            spans,
            vec![
                (0, "crete\\crete_a|lm=lmap#1_1", 0, 3),
                (1, "mtl\\tile_b", 0, 3),
                (3, "", 0, 3),
            ]
        );
    }

    #[test]
    fn visual_spans_map_onto_merged_identity_batches() {
        // Same material keys as `load` (sorted): "" < crete < tile_b. The ""
        // and crete keys share texture identity "a" ("" occupies the first
        // 3 indices of the group, crete starts at offset 3); tile_b is the
        // own identity "b".
        let key_names: Vec<String> = vec![
            String::new(),
            "crete\\crete_a".to_string(),
            "mtl\\tile_b".to_string(),
        ];
        let keys: Vec<&String> = key_names.iter().collect();
        let key_offsets = vec![0u32, 3, 0];
        let key_identities = vec!["a".to_string(), "a".to_string(), "b".to_string()];
        let mut identity_final: HashMap<String, (u16, u32)> = HashMap::new();
        identity_final.insert("b".to_string(), (0u16, 0u32));
        identity_final.insert("a".to_string(), (1u16, 100u32));
        let spans = vec![
            VisualSpan {
                visual: 3,
                key: String::new(),
                offset: 0,
                count: 6,
            },
            VisualSpan {
                visual: 0,
                key: "crete\\crete_a".to_string(),
                offset: 3,
                count: 9,
            },
            VisualSpan {
                visual: 1,
                key: "mtl\\tile_b".to_string(),
                offset: 0,
                count: 3,
            },
            // Unknown key: skipped, never panics.
            VisualSpan {
                visual: 4,
                key: "missing".to_string(),
                offset: 0,
                count: 3,
            },
        ];
        let draws = build_visual_draws(
            &spans,
            &keys,
            &key_offsets,
            &key_identities,
            &identity_final,
        );
        // Sorted by visual id; absolute index ranges in the merged IB.
        assert_eq!(
            draws,
            vec![
                VisualDrawRef {
                    visual: 0,
                    batch: 1,
                    index_start: 100 + 3 + 3,
                    index_count: 9,
                },
                VisualDrawRef {
                    visual: 1,
                    batch: 0,
                    index_start: 0,
                    index_count: 3,
                },
                VisualDrawRef {
                    visual: 3,
                    batch: 1,
                    index_start: 100,
                    index_count: 6,
                },
            ]
        );
        assert_eq!(draws[0].index_end(), 115);
        // Adjacent ranges in batch 1: visual 3 [100,106) and visual 0 [106,115).
        assert_eq!(draws[2].index_end(), draws[0].index_start);
    }

    /// Real-level check of the visual -> segment map: the ranges cover every
    /// index of the merged IB exactly once (no gaps/overlaps inside a batch)
    /// and point inside their material batch. Skipped without game data.
    fn check_real_level_draw_map(name: &str) {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT).exists() {
            eprintln!("skip: {ROOT} is not present");
            return;
        }
        if !std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join(name)
            .join("level")
            .exists()
        {
            eprintln!("skip: level '{name}' is not present");
            return;
        }
        let a = load(ROOT, Some(name)).unwrap_or_else(|e| panic!("load {name}: {e}"));
        assert!(!a.batches.is_empty(), "{name}: no batches");
        assert!(!a.visuals.is_empty(), "{name}: visual draw map is empty");
        assert!(
            a.bounds.visuals.len() >= a.visuals.len(),
            "{name}: bounds {} < mapped visuals {}",
            a.bounds.visuals.len(),
            a.visuals.len()
        );
        assert_eq!(a.bounds.no_bounds_visuals, 0, "{name}: every visual has bounds");
        assert!(
            a.visuals.windows(2).all(|w| w[0].visual < w[1].visual),
            "{name}: visuals sorted and unique"
        );
        let total: u64 = a.visuals.iter().map(|v| v.index_count as u64).sum();
        assert_eq!(
            total,
            a.mesh.indices.len() as u64,
            "{name}: visual ranges must cover the merged IB exactly once"
        );
        assert!(
            a.visuals.iter().all(|v| (v.visual as usize) < a.bounds.visuals.len()),
            "{name}: visual ids inside the bounds table"
        );
        let mut per_batch: Vec<Vec<(u32, u32)>> = vec![Vec::new(); a.batches.len()];
        for v in &a.visuals {
            let b = &a.batches[v.batch as usize];
            assert!(v.index_count > 0 && v.index_count % 3 == 0, "{name}: visual {} count {}", v.visual, v.index_count);
            assert!(v.index_start % 3 == 0, "{name}: visual {} start {}", v.visual, v.index_start);
            assert!(
                v.index_start >= b.index_start && v.index_end() <= b.index_start + b.index_count,
                "{name}: visual {} range {}..{} outside batch {} ({}..{})",
                v.visual,
                v.index_start,
                v.index_end(),
                v.batch,
                b.index_start,
                b.index_start + b.index_count
            );
            per_batch[v.batch as usize].push((v.index_start, v.index_end()));
        }
        for (bi, ranges) in per_batch.iter_mut().enumerate() {
            ranges.sort_unstable();
            let b = &a.batches[bi];
            let mut cur = b.index_start;
            for &(s, e) in ranges.iter() {
                assert_eq!(s, cur, "{name}: batch {bi} gap/overlap at {s} (expected {cur})");
                cur = e;
            }
            assert_eq!(
                cur,
                b.index_start + b.index_count,
                "{name}: batch {bi} tail not covered"
            );
        }
        eprintln!(
            "{name}: {} visuals mapped over {} batches, {} indices",
            a.visuals.len(),
            a.batches.len(),
            total
        );
    }

    #[test]
    fn real_level_visual_draw_map_matches_index_buffer() {
        check_real_level_draw_map("factory");
        check_real_level_draw_map("labx8");
    }

    #[test]
    fn exact_duplicate_triangles_are_dropped_inside_a_material() {
        // One visual, one IB range holding the same triangle twice (identical
        // vertex indices) in the same material bucket -> emitted once.
        let geom = LevelGeom {
            vertex_buffers: Vec::new(),
            index_buffers: vec![gwe_assets_xray::GeomIndexBuffer {
                index_count: 6,
                raw: [0u16, 1, 2, 0, 1, 2]
                    .iter()
                    .flat_map(|i| i.to_le_bytes())
                    .collect(),
            }],
            ..Default::default()
        };
        let slots = vec![Some(VbSlot {
            base: 10,
            count: 6,
        })];
        let mut visuals = vec![test_visual(2, 0, 6)];
        visuals[0].vtype = 0;
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals,
            ..Default::default()
        };
        let mut report = Vec::new();
        let mut vertices: Vec<f32> = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert_eq!(build.stats.emitted_indices, 3, "one triangle emitted");
        assert_eq!(build.stats.duplicate_triangles, 1);
        assert_eq!(build.buckets[&"mtl\\tile_b".to_string()], vec![10, 11, 12]);
        assert_eq!(build.spans.len(), 1);
        assert_eq!(build.spans[0].count, 3);
        assert!(report.iter().any(|l| l.contains("duplicate triangles deduplicated: 1")));
    }

    #[test]
    fn same_index_range_with_different_vertex_base_or_material_is_not_covered() {
        use gwe_assets_xray::ogf::OgfBufferRef;
        // One VB slot and one IB range [0,1,2]. Two visuals reference the
        // same VB/IB pair and the same absolute index range with different
        // container vertex bases: the indices map to different vertices, so
        // both must be emitted.
        let geom = LevelGeom {
            index_buffers: vec![gwe_assets_xray::GeomIndexBuffer {
                index_count: 6,
                raw: [0u16, 1, 2, 0, 1, 2]
                    .iter()
                    .flat_map(|i| i.to_le_bytes())
                    .collect(),
            }],
            ..Default::default()
        };
        let slots = vec![Some(VbSlot {
            base: 100,
            count: 12,
        })];
        let mut a = test_visual(2, 0, 3);
        a.vtype = 0;
        let mut b = test_visual(2, 0, 3);
        b.vtype = 0;
        b.container.as_mut().unwrap().vertex = OgfBufferRef {
            id: 0,
            base: 3,
            count: 3,
        };
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals: vec![a, b],
            ..Default::default()
        };
        let mut vertices: Vec<f32> = Vec::new();
        let mut report = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert_eq!(
            build.buckets[&"mtl\\tile_b".to_string()],
            vec![100, 101, 102, 103, 104, 105],
            "both vertex slices are emitted"
        );
        assert_eq!(build.stats.emitted_indices, 6);
        assert_eq!(build.stats.duplicate_ranges, 0);

        // Same vertex base and index range, different materials: each
        // material bucket gets its own copy of the range.
        let mut c = test_visual(1, 0, 3);
        c.vtype = 0;
        let mut d = test_visual(2, 0, 3);
        d.vtype = 0;
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals: vec![c, d],
            ..Default::default()
        };
        let mut vertices: Vec<f32> = Vec::new();
        let mut report = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert_eq!(
            build.buckets[&"crete\\crete_a|lm=lmap#1_1".to_string()],
            vec![100, 101, 102]
        );
        assert_eq!(
            build.buckets[&"mtl\\tile_b".to_string()],
            vec![100, 101, 102]
        );
        assert_eq!(build.stats.emitted_indices, 6);
        assert_eq!(build.stats.duplicate_ranges, 0);
    }

    #[test]
    fn triangle_dedup_preserves_winding_and_emitted_order() {
        // Same triangle with opposite winding is distinct geometry and kept;
        // a cyclic repeat of the same winding is a duplicate and dropped; the
        // emitted order is the source order (never sorted).
        let geom = LevelGeom {
            index_buffers: vec![gwe_assets_xray::GeomIndexBuffer {
                index_count: 12,
                raw: [2u16, 0, 1, 1, 2, 0, 0, 2, 1]
                    .iter()
                    .flat_map(|i| i.to_le_bytes())
                    .collect(),
            }],
            ..Default::default()
        };
        let slots = vec![Some(VbSlot {
            base: 10,
            count: 6,
        })];
        let visual = test_visual(2, 0, 9);
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals: vec![visual],
            ..Default::default()
        };
        let mut vertices: Vec<f32> = Vec::new();
        let mut report = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert_eq!(
            build.buckets[&"mtl\\tile_b".to_string()],
            vec![12, 10, 11, 10, 12, 11],
            "cyclic duplicate dropped, winding/order preserved"
        );
        assert_eq!(build.stats.emitted_indices, 6);
        assert_eq!(build.stats.duplicate_triangles, 1);
    }

    #[test]
    fn progressive_window_vertex_bound_is_checked_instead_of_the_whole_vb() {
        use gwe_assets_xray::ogf::{FSlideWindow, FSlideWindowItem};
        use gwe_assets_xray::ogf::mt_type;
        // IB: [0,1,2, 0,1,3, 0,1,2]; the VB slot holds 6 vertices, so local
        // index 3 is inside the VB but outside a 3-vertex slide window.
        let geom = LevelGeom {
            index_buffers: vec![gwe_assets_xray::GeomIndexBuffer {
                index_count: 9,
                raw: [0u16, 1, 2, 0, 1, 3, 0, 1, 2]
                    .iter()
                    .flat_map(|i| i.to_le_bytes())
                    .collect(),
            }],
            ..Default::default()
        };
        let slots = vec![Some(VbSlot {
            base: 10,
            count: 6,
        })];
        let make = |sw: Vec<FSlideWindow>| {
            let mut v = test_visual(2, 0, 9);
            v.vtype = mt_type::MT_PROGRESSIVE;
            v.swi_count = sw.len();
            v.ogf.swi = Some(FSlideWindowItem {
                reserved: [0; 4],
                sw,
            });
            v
        };
        let bad = FSlideWindow {
            offset: 3,
            num_tris: 1,
            num_verts: 3,
        };
        let good = FSlideWindow {
            offset: 0,
            num_tris: 1,
            num_verts: 3,
        };
        // Bad first window (its triangle references vertex 3) is skipped, the
        // valid second window is emitted; the whole container is never used.
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals: vec![make(vec![bad, good])],
            ..Default::default()
        };
        let mut vertices: Vec<f32> = Vec::new();
        let mut report = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert_eq!(
            build.buckets[&"mtl\\tile_b".to_string()],
            vec![10, 11, 12]
        );
        assert_eq!(build.stats.emitted_indices, 3);
        assert_eq!(build.stats.swi_windows_skipped, 1);
        assert_eq!(build.stats.swi_rejected, 0);
        assert!(report
            .iter()
            .any(|l| l.contains("slide windows skipped: 1")));
        // Only the bad window: the visual is refused, never drawn whole.
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals: vec![make(vec![bad])],
            ..Default::default()
        };
        let mut vertices: Vec<f32> = Vec::new();
        let mut report = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert!(build.buckets.get(&"mtl\\tile_b".to_string()).is_none());
        assert_eq!(build.stats.emitted_indices, 0);
        assert_eq!(build.stats.swi_rejected, 1);
        assert_eq!(build.stats.invalid, 1);
        assert!(report.iter().any(|l| l.contains("slide windows rejected: 1")));
        assert!(report.iter().any(|l| l.contains("swi rejected: visual 0")));
    }

    fn test_elem(offset: u16, type_: u8, usage: u8, usage_index: u8) -> gwe_assets_xray::VertexElement {
        gwe_assets_xray::VertexElement {
            stream: 0,
            offset,
            type_,
            method: 0,
            usage,
            usage_index,
        }
    }

    #[test]
    fn vertex_light_preserves_rgb_and_never_replaces_lightmap_uv() {
        let mut vb = GeomVertexBuffer {
            decl: vec![test_elem(0, 2, 0, 0), test_elem(12, 4, 10, 0)],
            vertex_count: 1,
            vertex_size: 20,
            raw: vec![0; 20],
        };
        let decode = |vb: &GeomVertexBuffer| {
            let mut out = Vec::new();
            decode_one_vertex_buffer(0, "test", vb, &mut out).unwrap().unwrap();
            [out[8], out[9]]
        };
        assert_eq!(decode(&vb), [0.0, -65536.0]);
        vb.raw[12..16].copy_from_slice(&[0x12, 0x34, 0x56, 0xff]);
        assert_eq!(decode(&vb), [0x123456 as f32, -65536.0]);
        vb.raw[12..16].fill(255);
        assert_eq!(decode(&vb), [16777215.0, -65536.0]);
        vb.decl.push(test_elem(16, 6, 5, 1));
        vb.raw[16..18].copy_from_slice(&(-16384i16).to_le_bytes());
        assert_eq!(decode(&vb), [-0.5, 0.0]);
        vb.decl.truncate(1);
        assert_eq!(decode(&vb), [0.0, 0.0]);
    }

    #[test]
    fn packed_vertex_attributes_decode_like_xray() {
        // One 32-byte vertex (factory decl):
        //   pos FLOAT3 @0, normal D3DCOLOR @12, tangent D3DCOLOR @16,
        //   binormal D3DCOLOR @20, TEXCOORD0 SHORT2 @24, TEXCOORD1 SHORT2 @28.
        let mut raw = vec![0u8; 32];
        raw[0..4].copy_from_slice(&1.0f32.to_le_bytes());
        raw[4..8].copy_from_slice(&2.0f32.to_le_bytes());
        raw[8..12].copy_from_slice(&3.0f32.to_le_bytes());
        // Normal up in packed D3DCOLOR (B, G, R, A): r = 128, g = 255, b = 128.
        raw[12] = 128;
        raw[13] = 255;
        raw[14] = 128;
        raw[15] = 64; // hemi occlusion (alpha)
        // Tangent alpha = fractional U offset (128/255), binormal alpha = 0.
        raw[19] = 128;
        raw[23] = 0;
        // Base UV SHORT2: x = 655, y = -512.
        raw[24..26].copy_from_slice(&655i16.to_le_bytes());
        raw[26..28].copy_from_slice(&(-512i16).to_le_bytes());
        // Lightmap UV SHORT2: x = 16384, y = -8192.
        raw[28..30].copy_from_slice(&16384i16.to_le_bytes());
        raw[30..32].copy_from_slice(&(-8192i16).to_le_bytes());
        let geom = LevelGeom {
            vertex_buffers: vec![gwe_assets_xray::GeomVertexBuffer {
                decl: vec![
                    test_elem(0, 2, 0, 0),  // POSITION FLOAT3
                    test_elem(12, 4, 3, 0), // NORMAL D3DCOLOR
                    test_elem(16, 4, 6, 0), // TANGENT D3DCOLOR
                    test_elem(20, 4, 7, 0), // BINORMAL D3DCOLOR
                    test_elem(24, 6, 5, 0), // TEXCOORD0 SHORT2
                    test_elem(28, 6, 5, 1), // TEXCOORD1 SHORT2 (lmap)
                ],
                vertex_count: 1,
                vertex_size: 32,
                raw,
            }],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let mut report = Vec::new();
        let slots = decode_vertex_buffers("test", &geom, false, &mut vertices, &mut report)
            .expect("valid buffer decodes");
        assert_eq!(slots.len(), 1);
        assert!(slots[0].is_some());
        assert_eq!(vertices.len(), WORLD_VERTEX_FLOATS);
        assert_eq!(&vertices[0..3], &[1.0, 2.0, 3.0]);
        // unpack_tc_base: (short + tangent_alpha) * 32 / 32768 = / 1024.
        let u = (655.0 + 128.0 / 255.0) * 32.0 / 32768.0;
        let v = (-512.0 + 0.0) * 32.0 / 32768.0;
        assert!((vertices[3] - u).abs() < 1e-5, "uv.x {} vs {u}", vertices[3]);
        assert!((vertices[4] - v).abs() < 1e-5, "uv.y {} vs {v}", vertices[4]);
        // unpack_normal: 2 * (r,g,b) - 1.
        let r = 128.0 / 255.0 * 2.0 - 1.0;
        let g = 255.0 / 255.0 * 2.0 - 1.0;
        let b = 128.0 / 255.0 * 2.0 - 1.0;
        assert!((vertices[5] - r).abs() < 1e-5);
        assert!((vertices[6] - g).abs() < 1e-5);
        assert!((vertices[7] - b).abs() < 1e-5);
        // unpack_tc_lmap: short / 32768.
        assert!((vertices[8] - 0.5).abs() < 1e-6);
        assert!((vertices[9] + 0.25).abs() < 1e-6);
        assert!(report.iter().any(|l| l.contains("TEXCOORD1")));

        // A buffer without TEXCOORD1 still decodes, with zero lm_uv.
        let mut geom2 = geom.clone();
        geom2.vertex_buffers[0].decl.pop();
        let mut vertices2 = Vec::new();
        let slots2 =
            decode_vertex_buffers("test", &geom2, false, &mut vertices2, &mut Vec::new())
                .expect("valid buffer decodes");
        assert!(slots2[0].is_some());
        assert_eq!(&vertices2[8..10], &[0.0, 0.0]);
    }

    #[test]
    fn mu_model_short4_uv_and_bx4_normals_decode_like_xray_tree_shader() {
        // `mu_model_decl` (VB 0..3 in factory): pos FLOAT3 @0, NORMAL/TANGENT/
        // BINORMAL D3DCOLOR @12/16/20, TEXCOORD0 SHORT4 @24 (no TEXCOORD1).
        let mut raw = vec![0u8; 32];
        raw[0..4].copy_from_slice(&1.5f32.to_le_bytes());
        raw[4..8].copy_from_slice(&2.5f32.to_le_bytes());
        raw[8..12].copy_from_slice(&3.5f32.to_le_bytes());
        // Normal packed as `unpack_bx4` (4v - 2): v = 0.75 -> up.
        raw[12] = 128; // B -> z
        raw[13] = 191; // G -> y
        raw[14] = 128; // R -> x
        raw[15] = 255;
        // Tangent/binormal alpha must NOT offset the SHORT4 UV.
        raw[19] = 128;
        raw[23] = 200;
        // SHORT4 tc: x = 1024 -> u = 0.5, y = 2048 -> v = 1.0 (short * 16/32768).
        raw[24..26].copy_from_slice(&1024i16.to_le_bytes());
        raw[26..28].copy_from_slice(&2048i16.to_le_bytes());
        raw[28..30].copy_from_slice(&1234i16.to_le_bytes());
        raw[30..32].copy_from_slice(&5678i16.to_le_bytes());
        let geom = LevelGeom {
            vertex_buffers: vec![gwe_assets_xray::GeomVertexBuffer {
                decl: vec![
                    test_elem(0, 2, 0, 0),
                    test_elem(12, 4, 3, 0),
                    test_elem(16, 4, 6, 0),
                    test_elem(20, 4, 7, 0),
                    test_elem(24, 7, 5, 0), // TEXCOORD0 SHORT4
                ],
                vertex_count: 1,
                vertex_size: 32,
                raw,
            }],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let slots = decode_vertex_buffers("test", &geom, false, &mut vertices, &mut Vec::new())
            .expect("valid buffer decodes");
        assert!(slots[0].is_some());
        assert_eq!(vertices.len(), WORLD_VERTEX_FLOATS);
        assert_eq!(&vertices[0..3], &[1.5, 2.5, 3.5]);
        assert!((vertices[3] - 0.5).abs() < 1e-5, "u {}", vertices[3]);
        assert!((vertices[4] - 1.0).abs() < 1e-5, "v {}", vertices[4]);
        let e = 1.0 / 255.0;
        assert!((vertices[5] - (128.0 * e * 4.0 - 2.0)).abs() < 1e-5);
        assert!((vertices[6] - (191.0 * e * 4.0 - 2.0)).abs() < 1e-5);
        assert!((vertices[7] - (128.0 * e * 4.0 - 2.0)).abs() < 1e-5);
        assert_eq!(&vertices[8..10], &[0.0, 0.0]);
    }

    #[test]
    fn seasonal_leaf_textures_exclude_non_deciduous_factory_cards() {
        for name in [
            r"trees\trees_dub",
            "textures/trees/trees_orex.dds",
            r"Textures\Trees\TREES_VETKAGREEN3.DDS",
        ] {
            assert!(is_seasonal_leaf_texture(name), "{name}");
        }
        for name in [
            r"trees\trees_elka",
            r"trees\trees_kamysh_cop",
            r"trees\trees_sosna_low",
            r"trees\trees_vetkabig",
            r"trees\trees_vetkasux2",
            r"trees\trees_dub_dry",
            r"trees\trees_dub_bark",
            r"other\trees_dub",
        ] {
            assert!(!is_seasonal_leaf_texture(name), "{name}");
        }
    }

    #[test]
    fn winter_leaf_profiles_distinguish_trees_shrubs_and_lods() {
        use gwe_render::WinterLeaves::*;
        assert_eq!(winter_leaf_profile(r"Textures\Trees\trees_atp_birch_branch_green.DDS"), Tree);
        assert_eq!(winter_leaf_profile("trees/trees_a_bush"), Shrub);
        assert_eq!(winter_leaf_profile("lod/lod_trees_trees_dub"), Distant);
        assert_eq!(winter_leaf_profile("trees/trees_atp_birch_bark2"), None);
        assert_eq!(winter_leaf_profile("trees/trees_atp_birch_branch_dead"), None);
        assert_eq!(winter_leaf_profile("lod/lod_trees_trees_kamysh1"), None);
    }

    #[test]
    fn blend_modes_classify_xray_shaders() {
        use WorldBlendMode::*;
        for (name, want) in [
            ("default", Opaque),
            ("def_shaders\\def_vertex", Opaque),
            ("def_shaders\\def_objects_lod", Opaque),
            ("flora\\trunk_wave", Opaque),
            ("selflight", Opaque),
            ("details\\lod", Opaque),
            ("levels\\la14_rostok_factory_earth", Opaque),
            ("def_shaders\\def_trans", AlphaBlend),
            ("def_shaders\\def_trans_v", AlphaBlend),
            ("effects\\water", AlphaBlend),
            ("effects\\wallmarkblend", AlphaBlend),
            ("effects\\wallmarkmult", AlphaBlend),
            ("def_shaders\\def_aref", AlphaTest),
            ("def_shaders\\def_aref_v", AlphaTest),
            ("flora\\leaf_wave", AlphaTest),
            ("effects\\glow", Additive),
            ("effects\\lightplanes", Additive),
        ] {
            assert_eq!(blend_mode_of_shader(name), want, "shader {name}");
        }
    }

    #[test]
    fn material_spec_adds_lightmap_and_blend_from_shader_entry() {
        use gwe_assets_xray::LevelShader;
        let level = LevelFile {
            shader_entries: vec![
                LevelShader::parse(0, ""),
                LevelShader::parse(1, "default/crete\\crete_a,lmap#1_1,lmap#1_2"),
                LevelShader::parse(2, "effects\\water/water\\water_water"),
                LevelShader::parse(3, "def_shaders\\def_aref/mtl\\fence_a,lmap#2_1"),
                LevelShader::parse(
                    4,
                    "levels\\la14_rostok_factory_earth/terrain\\terrain_la_metal-works,terrain\\terrain_la_metal-works_lm",
                ),
                LevelShader::parse(5, "effects\\glow/glow\\glow_orange"),
                LevelShader::parse(6, "def_shaders\\def_aref/water\\water_pool1,lmap#2_1"),
            ],
            ..Default::default()
        };
        let spec = |id: u16| visual_material_spec(&level, &test_visual(id, 0, 3));
        let s1 = spec(1).expect("default with lmap");
        assert_eq!(s1.base, "crete\\crete_a");
        assert_eq!(s1.lightmap, "lmap#1_1", "first lmap page only (_2 is hemi)");
        assert_eq!(s1.hemi, "lmap#1_2", "second page = hemi / sun mask");
        assert!(!s1.lightmap_base_uv);
        assert_eq!(s1.blend, WorldBlendMode::Opaque);
        assert_eq!(s1.key(), "crete\\crete_a|lm=lmap#1_1");
        // Water: alpha blend, no lightmap.
        let s2 = spec(2).expect("water");
        assert_eq!(s2.blend, WorldBlendMode::AlphaBlend);
        assert_eq!(s2.lightmap, "");
        assert!(s2.water, "effects\\water is classified as a water surface");
        assert_eq!(s2.key(), "water\\water_water|water|bl=blend");
        // `def_aref` pools are NOT water (A/B: water flag stays false).
        let pool = spec(6).expect("pool");
        assert!(!pool.water, "def_aref water_pool1 stays an alpha-test material");
        // Alpha-test keeps its lightmap and gets the blend suffix.
        let s3 = spec(3).expect("aref");
        assert_eq!(s3.blend, WorldBlendMode::AlphaTest);
        assert_eq!(s3.hemi, "lmap#2_2");
        assert_eq!(s3.key(), "mtl\\fence_a|lm=lmap#2_1|bl=aref");
        // Terrain: second texture is the terrain lightmap, base-UV sampled.
        let s4 = spec(4).expect("terrain");
        assert_eq!(s4.lightmap, "terrain\\terrain_la_metal-works_lm");
        assert_eq!(s4.hemi, "", "terrain lightmap has no hemi page");
        assert!(s4.lightmap_base_uv);
        assert_eq!(s4.key(), "terrain\\terrain_la_metal-works|lm=terrain\\terrain_la_metal-works_lm|lmuv");
        // Additive with no lightmap.
        let s5 = spec(5).expect("glow");
        assert_eq!(s5.blend, WorldBlendMode::Additive);
        assert_eq!(s5.key(), "glow\\glow_orange|bl=additive");
        // Empty / reserved / lmap-only entries have no material.
        assert!(spec(0).is_none());
        assert!(spec(99).is_none());
        let lmap_only = LevelFile {
            shader_entries: vec![LevelShader::parse(0, ""), LevelShader::parse(1, "default/lmap#2_1")],
            ..Default::default()
        };
        assert!(visual_material_spec(&lmap_only, &test_visual(1, 0, 3)).is_none());
    }

    /// Real-level material check: batches carry valid lightmap / detail slots
    /// drawn from the uploaded texture list, and both levels actually use
    /// the X-Ray material features (lmap, detail, blend modes).
    fn check_real_level_materials(name: &str) {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join(name)
            .join("level")
            .exists()
        {
            eprintln!("skip: level '{name}' is not present");
            return;
        }
        let a = load(ROOT, Some(name)).unwrap_or_else(|e| panic!("load {name}: {e}"));
        let tex_count = a.textures.len();
        let mut lmap = 0u32;
        let mut detail = 0u32;
        let mut lm_base = 0u32;
        let mut blends = [0u32; 4];
        for (bi, b) in a.batches.iter().enumerate() {
            assert!(b.is_valid_for(a.mesh.indices.len(), tex_count), "{name}: batch {bi} base texture out of range");
            assert!(b.has_valid_slots(tex_count), "{name}: batch {bi} material slots out of range");
            assert!(b.detail_scale.is_finite() && b.detail_scale >= 0.0);
            if b.lightmap != WORLD_NO_TEXTURE {
                lmap += 1;
                if b.lightmap_base_uv {
                    lm_base += 1;
                }
            }
            if b.detail != WORLD_NO_TEXTURE {
                detail += 1;
                assert!(b.detail_scale > 0.0, "{name}: detail batch {bi} without scale");
            }
            blends[match b.blend {
                WorldBlendMode::Opaque => 0,
                WorldBlendMode::AlphaTest => 1,
                WorldBlendMode::AlphaBlend => 2,
                WorldBlendMode::Additive => 3,
            }] += 1;
        }
        eprintln!(
            "{name}: {} batches | lmap {} (base-uv {}), detail {}, blends {:?} | {} textures",
            a.batches.len(),
            lmap,
            lm_base,
            detail,
            blends,
            tex_count
        );
        assert!(lmap > 0, "{name}: no lightmapped batches");
        assert!(detail > 0, "{name}: no detail batches");
        assert!(blends[1] > 0, "{name}: no alpha-test batches");
        assert!(blends[2] > 0, "{name}: no alpha-blend batches");
        assert_eq!(a.underground, name == "labx8", "{name}: wrong climate for physics");
        if name == "factory" {
            assert!(blends[3] > 0, "factory: no additive (glow) batches");
            assert!(lm_base > 0, "factory: no terrain (base-UV lightmap) batches");
            assert!(a.batches.iter().any(|b| b.seasonal_leaves));
            assert!(a.batches.iter().filter(|b| b.seasonal_leaves)
                .all(|b| b.blend == WorldBlendMode::AlphaTest));
        }
    }

    #[test]
    fn real_level_materials_use_lightmap_detail_and_blends() {
        check_real_level_materials("factory");
        check_real_level_materials("labx8");
    }

    /// Plan 64 M1: the load report carries the additive material phase
    /// breakdown (THM/dependencies, tables, grouping, batches, draw map, DDS
    /// load) and the copy inventory, while the existing report lines the log
    /// parsers read are unchanged.
    #[test]
    fn real_level_report_has_material_phase_breakdown() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level")
            .exists()
        {
            eprintln!("skip: level 'factory' is not present");
            return;
        }
        let a = load(ROOT, Some("factory")).expect("load factory");
        let phases = a
            .report
            .iter()
            .find(|l| l.starts_with("material phases:"))
            .unwrap_or_else(|| panic!("no material phases line in {:?}", a.report));
        for needle in [
            "base resolve",
            "dependencies",
            "tables",
            "grouping",
            "batches",
            "draw map",
            "DDS load",
            "other",
            "index copies",
        ] {
            assert!(
                phases.contains(needle),
                "material phases line lacks '{needle}': {phases}"
            );
        }
        let copies = a
            .report
            .iter()
            .find(|l| l.starts_with("material copies:"))
            .unwrap_or_else(|| panic!("no material copies line in {:?}", a.report));
        assert!(copies.contains("primary texture clone"), "{copies}");
        assert!(copies.contains("key->group index copies"), "{copies}");
        eprintln!("{phases}");
        eprintln!("{copies}");
        for prefix in [
            "textures: ",
            "bc mips: ",
            "material features: ",
            "world mesh: ",
            "level load done: ",
        ] {
            assert!(
                a.report.iter().any(|l| l.starts_with(prefix)),
                "existing report line '{prefix}' is missing"
            );
        }
        // The sub-phases add up inside the measured materials phase.
        let value_after = |line: &str, tag: &str| -> f64 {
            let rest = line.split(tag).nth(1).unwrap_or("");
            let digits: String = rest
                .chars()
                .skip_while(|c| c.is_whitespace())
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            digits.parse::<f64>().unwrap_or(-1.0)
        };
        let total = value_after(phases, "of ");
        let other = value_after(phases, "other ");
        assert!(total > 0.0, "{phases}");
        assert!(other >= 0.0 && other <= total, "{phases}");
        let mesh_line = a
            .report
            .iter()
            .find(|l| l.starts_with("world mesh:"))
            .expect("world mesh line");
        let materials_total = value_after(mesh_line, "materials ");
        assert!(
            materials_total + 0.05 >= total,
            "{mesh_line} vs {phases}"
        );
    }

    /// Wave 20B: the real levels flag exactly their `effects\water` material
    /// as water (one batch per level; `def_aref\water\water_pool1` puddles
    /// stay alpha-test materials).
    #[test]
    fn real_levels_mark_exactly_one_water_batch() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        for name in ["factory", "labx8"] {
            if !std::path::Path::new(ROOT)
                .join("gamedata")
                .join("levels")
                .join(name)
                .join("level")
                .exists()
            {
                eprintln!("skip: level '{name}' is not present");
                continue;
            }
            let a = load(ROOT, Some(name)).unwrap_or_else(|e| panic!("load {name}: {e}"));
            let water: Vec<&MaterialBatch> = a.batches.iter().filter(|b| b.water).collect();
            assert_eq!(water.len(), 1, "{name}: expected exactly one water material batch");
            let b = water[0];
            assert_eq!(b.blend, WorldBlendMode::AlphaBlend, "{name}: water is alpha-blended");
            assert!(b.index_count > 0, "{name}: empty water batch");
            assert!(
                (b.texture as usize) < a.textures.len(),
                "{name}: water texture index out of range"
            );
            // The `def_aref` water pools are not water: no alpha-test batch is flagged.
            assert!(
                a.batches.iter().all(|b| !(b.water && b.blend == WorldBlendMode::AlphaTest)),
                "{name}: alpha-test puddles must not be water"
            );
            eprintln!("{name}: water batch indices {} + {}", b.index_start, b.index_count);
        }
    }

    // --- wave 22: stub materials keep their spec, terrain detail, trees ---

    #[test]
    fn missing_base_keeps_material_spec_on_the_stub() {
        // Alpha-blended, lightmapped material whose base texture is missing:
        // the stub identity keeps lightmap + hemi + blend and differs from
        // the key of a resolved material and from other specs.
        let ab = MaterialSpec {
            base: "mtl\\mtl_grid".to_string(),
            lightmap: "lmap#1_1".to_string(),
            hemi: "lmap#1_2".to_string(),
            lightmap_base_uv: false,
            blend: WorldBlendMode::AlphaBlend,
            foliage: false,
            water: false,
        };
        let suffix = stub_identity_suffix(&ab, "lmap#1_1", "lmap#1_2");
        assert_eq!(suffix, "|stub|lmap#1_1|lmap#1_2|bl=blend");
        let full = format!("{}{}", ab.base, suffix);
        assert_ne!(full, ab.key(), "stub identity differs from the resolved key");
        // Opaque without lightmap: plain suffix; different specs differ.
        let opaque = MaterialSpec {
            base: "mtl\\mtl_grid".to_string(),
            blend: WorldBlendMode::Opaque,
            ..ab.clone()
        };
        assert_eq!(stub_identity_suffix(&opaque, "", ""), "|stub");
        let at = MaterialSpec {
            blend: WorldBlendMode::AlphaTest,
            ..opaque.clone()
        };
        assert_ne!(
            stub_identity_suffix(&opaque, "", ""),
            stub_identity_suffix(&at, "", "")
        );
        let water = MaterialSpec {
            water: true,
            ..opaque.clone()
        };
        assert_eq!(stub_identity_suffix(&water, "", ""), "|stub|water");
        let terrain = MaterialSpec {
            lightmap_base_uv: true,
            ..ab.clone()
        };
        assert!(stub_identity_suffix(&terrain, "terrain\\x_lm", "").contains("|lmuv"));
        // A lightmap that is missing from disk is not kept (empty key).
        assert_eq!(stub_identity_suffix(&ab, "", "lmap#1_2"), "|stub|bl=blend");
    }

    #[test]
    fn stub_texture_prefers_the_placeholder_file_when_present() {
        let file = WorldTexture::rgba8(4, 4, vec![10, 20, 30, 255].repeat(16));
        let mut textures = Vec::new();
        let mut stub = None;
        let i = stub_texture_index(&mut textures, &mut stub, Some(&file));
        assert_eq!((i, textures.len()), (0, 1));
        assert_eq!((textures[0].width, textures[0].height), (4, 4));
        // Cached on second use, even without the file.
        let j = stub_texture_index(&mut textures, &mut stub, None);
        assert_eq!((i, j, textures.len()), (0, 0, 1));
        // Without the file the neutral 8x8 grey image is used.
        let mut t2 = Vec::new();
        let mut s2 = None;
        let k = stub_texture_index(&mut t2, &mut s2, None);
        assert_eq!((t2[k as usize].width, t2[k as usize].height), (8, 8));
    }

    #[test]
    fn missing_material_report_groups_keys_and_ranks_emitted_triangles() {
        let report = missing_material_report(vec![
            ("roof".into(), 5),
            ("wall".into(), 3),
            ("floor".into(), 5),
            ("wall".into(), 4),
        ]);
        assert!(report[0].contains(
            "4 material keys / 3 base names not in gamedata: wall, floor, roof — 17 triangles"
        ));
        assert_eq!(
            report[1],
            "missing base DDS [keys/triangles]: wall [2/7], floor [1/5], roof [1/5]"
        );
    }

    #[test]
    fn missing_material_report_bounds_warning_and_inventory_separately() {
        let report = missing_material_report((1..=65).map(|i| (format!("base{i}"), i)).collect());
        assert!(report[0].contains("base54 (+53 more)"));
        assert!(report.iter().any(|line| line.contains("base2 [1/2]")));
        assert!(!report.iter().any(|line| line.contains("base1 [")));
        assert!(report.last().unwrap().ends_with("1 more omitted"));
    }

    #[test]
    fn missing_material_decode_counts_keys_without_dependencies_or_shaderless_entries() {
        let base = |path: &str| {
            Some(ResolvedMaterial {
                texture_path: Some(path.into()),
                exists: true,
                ..Default::default()
            })
        };
        let resolved = [
            base("Wall.dds"),
            base("wall.dds"),
            base("tile.dds"),
            Some(ResolvedMaterial::default()),
            None,
        ];
        let positions = HashMap::from([
            ("wall.dds".into(), 0),
            ("tile.dds".into(), 1),
            ("bump.dds".into(), 2),
        ]);
        let textures = [None, Some(0), None];
        assert_eq!(failed_base_keys(&resolved, &positions, &textures), 2);
        assert_eq!(failed_base_keys(&resolved[2..], &positions, &textures), 0);
    }

    /// Real-level check of the missing-base materials: the report lists the
    /// missing base names (bounded) and the stub batches keep their blend
    /// mode / lightmap instead of collapsing into the empty opaque identity.
    fn check_real_level_missing_materials(name: &str) {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join(name)
            .join("level")
            .exists()
        {
            eprintln!("skip: level '{name}' is not present");
            return;
        }
        let a = load(ROOT, Some(name)).unwrap_or_else(|e| panic!("load {name}: {e}"));
        let Some(missing_line) = a
            .report
            .iter()
            .find(|l| l.contains("missing material textures:"))
        else {
            assert_ne!(
                name, "factory",
                "factory has missing material textures (33 base names), none reported"
            );
            eprintln!("{name}: no missing material textures");
            return;
        };
        assert!(
            missing_line.contains("base names not in gamedata: "),
            "{name}: {missing_line}"
        );
        // Bounded list: at most 12 names plus the "(+N more)" marker.
        assert!(missing_line.contains("more)") || missing_line.matches(", ").count() < 12);
        let stub_set: HashSet<u32> = a
            .textures
            .iter()
            .enumerate()
            .filter(|(_, t)| t.width == 8 && t.height == 8 && !t.format.is_compressed())
            .map(|(i, _)| i as u32)
            .collect();
        assert!(!stub_set.is_empty(), "{name}: no 8x8 grey stub uploaded");
        let stub_batches: Vec<&MaterialBatch> = a
            .batches
            .iter()
            .filter(|b| stub_set.contains(&b.texture))
            .collect();
        let blend_kept = stub_batches
            .iter()
            .filter(|b| b.blend != WorldBlendMode::Opaque)
            .count();
        let lm_kept = stub_batches
            .iter()
            .filter(|b| b.lightmap != WORLD_NO_TEXTURE)
            .count();
        eprintln!(
            "{name}: {} batches, {} stub batches ({} non-opaque blend, {} lightmapped) | {missing_line}",
            a.batches.len(),
            stub_batches.len(),
            blend_kept,
            lm_kept
        );
        assert!(blend_kept > 0, "{name}: missing-base materials lost their blend mode");
        assert!(lm_kept > 0, "{name}: missing-base materials lost their lightmap");
        assert!(
            a.batches.len() < 1200,
            "{name}: batch count grew past the budget: {}",
            a.batches.len()
        );
    }

    #[test]
    fn real_level_missing_materials_keep_blend_and_lightmap() {
        check_real_level_missing_materials("factory");
        check_real_level_missing_materials("labx8");
    }

    #[test]
    fn fallback_terrain_grain_stays_subcentimeter() {
        let meters_per_texel = 600.0 / (512.0 * TERRAIN_DETAIL_SCALE);
        assert!(meters_per_texel < 0.01);
    }

    /// Real-level terrain detail check: terrain batches (`levels\\*`,
    /// `lightmap_base_uv`) carry a tiling detail map with the terrain scale,
    /// even though the original level ships no THM for its terrain texture.
    fn check_real_level_terrain_detail(name: &str) {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join(name)
            .join("level")
            .exists()
        {
            eprintln!("skip: level '{name}' is not present");
            return;
        }
        let a = load(ROOT, Some(name)).unwrap_or_else(|e| panic!("load {name}: {e}"));
        let terrain: Vec<&MaterialBatch> = a.batches.iter().filter(|b| b.lightmap_base_uv).collect();
        if terrain.is_empty() {
            assert_ne!(name, "factory", "factory has terrain (levels\\\\*) batches");
            eprintln!("{name}: no terrain batches");
            return;
        }
        let detailed: Vec<&&MaterialBatch> = terrain
            .iter()
            .filter(|b| b.detail != WORLD_NO_TEXTURE)
            .collect();
        for b in &detailed {
            assert_eq!(b.detail_scale, TERRAIN_DETAIL_SCALE, "{name}: terrain detail scale");
            let t = &a.textures[b.detail as usize];
            assert_eq!((t.width, t.height), (512, 512), "{name}: terrain detail texture size");
            // Keep the nearby asphalt grain below 1 cm per texel over
            // a 600 m UV span without increasing texture resolution.
            if name == "factory" {
                let density = t.width as f32 * b.detail_scale / 600.0;
                assert!(density >= 100.0, "factory: only {density:.1} detail texels/m");
            }
        }
        eprintln!(
            "{name}: {} terrain batches, {} with detail (scale {})",
            terrain.len(),
            detailed.len(),
            TERRAIN_DETAIL_SCALE
        );
        assert!(!detailed.is_empty(), "{name}: terrain has no detail map");
    }

    #[test]
    fn real_level_terrain_gets_detail() {
        check_real_level_terrain_detail("factory");
        check_real_level_terrain_detail("labx8");
    }

    /// Real-level check of the instanced trees: every `MT_TREE_ST` /
    /// `MT_TREE_PM` visual of the level table has its own draw record in
    /// world space (baked with its `OGF_TREEDEF2` transform), none is
    /// deduplicated away, and the baked bbox reproduces the `OGF_HEADER`
    /// world box (`cull.rs` no longer needs always-visible boxes).
    #[test]
    fn real_level_tree_instances_are_baked_and_mapped() {
        use gwe_assets_xray::ogf::mt_type;
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        if !std::path::Path::new(ROOT)
            .join("gamedata")
            .join("levels")
            .join("factory")
            .join("level")
            .exists()
        {
            eprintln!("skip: level 'factory' is not present");
            return;
        }
        let a = load(ROOT, Some("factory")).unwrap_or_else(|e| panic!("load factory: {e}"));
        let is_tree = |b: &gwe_assets_xray::VisualBounds| {
            b.vtype == mt_type::MT_TREE_ST || b.vtype == mt_type::MT_TREE_PM
        };
        let trees = a.bounds.visuals.iter().filter(|b| is_tree(b)).count();
        assert!(trees > 3000, "factory: expected >3000 tree visuals, got {trees}");
        let mapped: HashSet<u32> = a.visuals.iter().map(|v| v.visual).collect();
        let missing: Vec<u32> = a
            .bounds
            .visuals
            .iter()
            .filter(|b| is_tree(b) && !mapped.contains(&b.visual))
            .map(|b| b.visual)
            .collect();
        assert!(
            missing.is_empty(),
            "factory: {} tree visuals without a draw record (first {:?})",
            missing.len(),
            &missing[..missing.len().min(8)]
        );
        // Every mapped tree visual draws geometry and sits in a real batch.
        let tree_draws = a
            .visuals
            .iter()
            .filter(|v| is_tree(&a.bounds.visuals[v.visual as usize]));
        let mut count = 0u32;
        for d in tree_draws {
            assert!(d.index_count > 0 && d.index_count % 3 == 0, "tree visual {} count {}", d.visual, d.index_count);
            assert!((d.batch as usize) < a.batches.len());
            count += 1;
        }
        assert_eq!(count as usize, trees, "every tree visual has exactly one draw");
        // The report states the baked instances and that the baked bboxes
        // match the world OGF_HEADER boxes.
        let line = a
            .report
            .iter()
            .find(|l| l.contains("tree instances:"))
            .unwrap_or_else(|| panic!("factory: no tree instance report line"));
        eprintln!("factory: {trees} tree visuals | {line}");
        assert!(line.contains(" 0 without usable transform"), "{line}");
        assert!(line.contains(" 0 bbox mismatches"), "{line}");
    }

    /// Real-level SWI check (G2): every progressive and `MT_TREE_PM` visual
    /// of `factory` / `labx8` gets a validated slide window, no visual is
    /// rejected for a bad window, and none of them loses its draw record.
    #[test]
    fn real_level_swi_windows_are_validated_without_rejections() {
        use gwe_assets_xray::ogf::mt_type;
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        for name in ["factory", "labx8"] {
            if !std::path::Path::new(ROOT)
                .join("gamedata")
                .join("levels")
                .join(name)
                .join("level")
                .exists()
            {
                eprintln!("skip: level '{name}' is not present");
                continue;
            }
            let a = load(ROOT, Some(name)).unwrap_or_else(|e| panic!("load {name}: {e}"));
            let line = a
                .report
                .iter()
                .find(|l| l.contains("slide windows rejected:"))
                .unwrap_or_else(|| panic!("{name}: no slide window report line"));
            assert!(
                line.contains("slide windows rejected: 0"),
                "{name}: {line}"
            );
            assert!(
                line.contains("slide windows skipped: 0"),
                "{name}: {line}"
            );
            assert!(
                !a.report.iter().any(|l| l.contains("swi rejected:")),
                "{name}: unexpected SWI rejections: {:?}",
                a.report
                    .iter()
                    .filter(|l| l.contains("swi rejected:"))
                    .collect::<Vec<_>>()
            );
            let is_windowed = |b: &gwe_assets_xray::VisualBounds| {
                b.vtype == mt_type::MT_PROGRESSIVE || b.vtype == mt_type::MT_TREE_PM
            };
            let windowed: Vec<u32> = a
                .bounds
                .visuals
                .iter()
                .filter(|b| is_windowed(b))
                .map(|b| b.visual)
                .collect();
            assert!(!windowed.is_empty(), "{name}: no windowed visuals");
            let mapped: HashSet<u32> = a.visuals.iter().map(|v| v.visual).collect();
            let missing: Vec<u32> = windowed
                .iter()
                .copied()
                .filter(|v| !mapped.contains(v))
                .collect();
            assert!(
                missing.is_empty(),
                "{name}: {} windowed visuals without a draw (first {:?})",
                missing.len(),
                &missing[..missing.len().min(8)]
            );
            eprintln!(
                "{name}: {} progressive/tree-PM visuals mapped with validated windows | {line}",
                windowed.len()
            );
        }
    }

    // --- Plan 86 M1: vertex buffer decoder robustness ----------------------

    /// FLOAT3 position @0 + FLOAT2 UV @12 + FLOAT3 normal @20 = 32 B records.
    fn float_vb_decl() -> Vec<VertexElement> {
        vec![
            test_elem(0, 2, 0, 0),  // POSITION FLOAT3
            test_elem(12, 1, 5, 0), // TEXCOORD0 FLOAT2
            test_elem(20, 2, 3, 0), // NORMAL FLOAT3
        ]
    }

    type FloatVertex = ([f32; 3], [f32; 2], [f32; 3]);

    fn sample_vertex(i: usize) -> FloatVertex {
        let f = i as f32;
        (
            [f, f * 2.0 + 1.0, f * f + 0.5],
            [f * 0.25 + 0.5, f * 0.5 + 0.125],
            [f * 0.125 - 1.0, 1.0, 0.5 - f * 0.0625],
        )
    }

    fn float_vb(vertices: &[FloatVertex]) -> GeomVertexBuffer {
        let mut raw = Vec::with_capacity(vertices.len() * 32);
        for (p, uv, n) in vertices {
            for v in [p[0], p[1], p[2], uv[0], uv[1], n[0], n[1], n[2]] {
                raw.extend_from_slice(&v.to_le_bytes());
            }
        }
        GeomVertexBuffer {
            decl: float_vb_decl(),
            vertex_count: vertices.len() as u32,
            vertex_size: 32,
            raw,
        }
    }

    fn expected_floats(v: &FloatVertex) -> [f32; 10] {
        [
            v.0[0], v.0[1], v.0[2], v.1[0], v.1[1], v.2[0], v.2[1], v.2[2], 0.0, 0.0,
        ]
    }

    /// Overwrites one float component of vertex `index` in the raw record.
    fn corrupt_vertex(vb: &mut GeomVertexBuffer, index: usize, byte_offset: usize, value: f32) {
        let at = index * vb.vertex_size as usize + byte_offset;
        vb.raw[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn damaged_vertex_buffer_is_rejected_atomically_with_diagnostics() {
        let clean: Vec<FloatVertex> = (0..5).map(sample_vertex).collect();
        // (semantic label, byte offset of the corrupted component).
        let fields = [("POSITION0", 4usize), ("TEXCOORD0", 12), ("NORMAL0", 28)];
        for (label, byte_off) in fields {
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                // First, middle and last vertex of the buffer.
                for index in [0usize, 2, 4] {
                    let mut vb = float_vb(&clean);
                    corrupt_vertex(&mut vb, index, byte_off, bad);
                    let geom = LevelGeom {
                        vertex_buffers: vec![float_vb(&clean), vb],
                        ..Default::default()
                    };
                    // Lenient mode: the clean buffer is published untouched,
                    // the damaged one is rolled back to a `None` slot.
                    let mut vertices = Vec::new();
                    let mut report = Vec::new();
                    let slots =
                        decode_vertex_buffers("factory", &geom, false, &mut vertices, &mut report)
                            .expect("lenient mode keeps loading");
                    assert_eq!(slots.len(), 2);
                    let keep = slots[0].expect("clean buffer");
                    assert_eq!((keep.base, keep.count), (0, 5));
                    assert!(
                        slots[1].is_none(),
                        "{label}@{index} {bad}: damaged buffer must be rejected"
                    );
                    assert_eq!(
                        vertices.len(),
                        5 * WORLD_VERTEX_FLOATS,
                        "no vertex of the damaged buffer is published"
                    );
                    for (i, want) in clean.iter().enumerate() {
                        let got =
                            &vertices[i * WORLD_VERTEX_FLOATS..(i + 1) * WORLD_VERTEX_FLOATS];
                        assert_eq!(got, &expected_floats(want), "clean vertex {i} changed");
                    }
                    // The diagnostic names buffer, vertex, semantic and level.
                    let line = report
                        .iter()
                        .find(|l| l.contains("vertex buffer #1"))
                        .unwrap_or_else(|| panic!("no diagnostic line: {report:?}"));
                    assert!(line.contains("level 'factory'"), "{line}");
                    assert!(
                        line.contains(&format!("vertex {index} {label}")),
                        "{line}"
                    );
                    assert!(line.contains("non-finite"), "{line}");
                    assert!(report.iter().any(|l| l.contains("vertex buffers rejected")));
                    // Strict mode turns the same rejection into a load error.
                    let mut vertices = Vec::new();
                    let mut report = Vec::new();
                    let err =
                        decode_vertex_buffers("factory", &geom, true, &mut vertices, &mut report)
                            .expect_err("strict mode rejects the level");
                    assert!(err.contains("vertex buffer #1"), "{err}");
                    assert!(err.contains("level 'factory'"), "{err}");
                    assert!(
                        err.contains(&format!("vertex {index} {label}")),
                        "{err}"
                    );
                    assert_eq!(
                        vertices.len(),
                        5 * WORLD_VERTEX_FLOATS,
                        "the rejected buffer left no partial vertices behind"
                    );
                }
            }
        }
    }

    #[test]
    fn short_and_misaligned_vertex_records_are_rejected() {
        let clean: Vec<FloatVertex> = (0..3).map(sample_vertex).collect();
        // (a) Short record: four vertices declared, only three records present.
        let mut short = float_vb(&(0..4).map(sample_vertex).collect::<Vec<_>>());
        short.raw.truncate(3 * 32);
        let geom = LevelGeom {
            vertex_buffers: vec![float_vb(&clean), short],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let mut report = Vec::new();
        let slots = decode_vertex_buffers("labx8", &geom, false, &mut vertices, &mut report)
            .expect("lenient mode keeps loading");
        assert!(slots[0].is_some());
        assert!(slots[1].is_none(), "short record must be rejected");
        assert_eq!(
            vertices.len(),
            3 * WORLD_VERTEX_FLOATS,
            "no partial buffer published, base stays contiguous"
        );
        let line = report
            .iter()
            .find(|l| l.contains("vertex buffer #1"))
            .unwrap_or_else(|| panic!("no diagnostic line: {report:?}"));
        assert!(line.contains("level 'labx8'"), "{line}");
        assert!(line.contains("short vertex data"), "{line}");
        let err = decode_vertex_buffers("labx8", &geom, true, &mut Vec::new(), &mut Vec::new())
            .expect_err("strict mode rejects the level");
        assert!(err.contains("short vertex data"), "{err}");
        assert!(err.contains("level 'labx8'"), "{err}");

        // (b) Declaration element past the end of the record: stride 32 but
        // TEXCOORD0 FLOAT2 moved to offset 28..36.
        let mut misaligned = float_vb(&clean);
        misaligned.decl[1] = test_elem(28, 1, 5, 0);
        let geom = LevelGeom {
            vertex_buffers: vec![float_vb(&clean), misaligned],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let mut report = Vec::new();
        let slots = decode_vertex_buffers("fake_start", &geom, false, &mut vertices, &mut report)
            .expect("lenient mode keeps loading");
        assert!(slots[0].is_some());
        assert!(slots[1].is_none(), "element outside the stride must be rejected");
        assert_eq!(vertices.len(), 3 * WORLD_VERTEX_FLOATS);
        let line = report
            .iter()
            .find(|l| l.contains("vertex buffer #1"))
            .unwrap_or_else(|| panic!("no diagnostic line: {report:?}"));
        assert!(line.contains("TEXCOORD0"), "{line}");
        assert!(line.contains("exceeds the vertex stride 32"), "{line}");
        assert!(line.contains("level 'fake_start'"), "{line}");
        let err =
            decode_vertex_buffers("fake_start", &geom, true, &mut Vec::new(), &mut Vec::new())
                .expect_err("strict mode rejects the level");
        assert!(err.contains("TEXCOORD0"), "{err}");
        assert!(err.contains("level 'fake_start'"), "{err}");

        // (c) Two clean buffers: the second one starts at a nonzero base and
        // both decode to their exact attributes.
        let geom = LevelGeom {
            vertex_buffers: vec![float_vb(&clean), float_vb(&clean)],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let slots = decode_vertex_buffers("factory", &geom, false, &mut vertices, &mut Vec::new())
            .expect("clean buffers decode");
        let first = slots[0].expect("first buffer");
        let second = slots[1].expect("second buffer");
        assert_eq!((first.base, first.count), (0, 3));
        assert_eq!((second.base, second.count), (3, 3), "nonzero base");
        assert_eq!(vertices.len(), 6 * WORLD_VERTEX_FLOATS);
        for (i, want) in clean.iter().chain(clean.iter()).enumerate() {
            let got = &vertices[i * WORLD_VERTEX_FLOATS..(i + 1) * WORLD_VERTEX_FLOATS];
            assert_eq!(got, &expected_floats(want), "vertex {i}");
        }

        // (d) An element with an unsupported declaration type is decoded
        // with its default value — it is not damaged data.
        let mut unknown_uv = float_vb(&clean);
        unknown_uv.decl[1] = test_elem(28, 99, 5, 0);
        let geom = LevelGeom {
            vertex_buffers: vec![unknown_uv],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let slots = decode_vertex_buffers("factory", &geom, false, &mut vertices, &mut Vec::new())
            .expect("unsupported declaration type is not damage");
        assert!(slots[0].is_some());
        assert_eq!(vertices.len(), 3 * WORLD_VERTEX_FLOATS);
        for (i, v) in clean.iter().enumerate() {
            let got = &vertices[i * WORLD_VERTEX_FLOATS..(i + 1) * WORLD_VERTEX_FLOATS];
            let want = [
                v.0[0], v.0[1], v.0[2], 0.0, 0.0, v.2[0], v.2[1], v.2[2], 0.0, 0.0,
            ];
            assert_eq!(got, &want, "unsupported UV declaration keeps the zero default");
        }
    }

    #[test]
    fn surviving_triangles_keep_attributes_and_bounds_after_rejection() {
        // VB0: 6 clean vertices; VB1: the same with vertex 3 = NaN.
        // Each index buffer holds the triangles [0,1,2] and [3,4,5]; visual 0
        // draws VB0/IB0, visual 1 draws the damaged VB1/IB1.
        let clean: Vec<FloatVertex> = (0..6).map(sample_vertex).collect();
        let mut bad_vb = float_vb(&clean);
        corrupt_vertex(&mut bad_vb, 3, 0, f32::NAN);
        let tris: Vec<[u16; 3]> = vec![[0, 1, 2], [3, 4, 5]];
        let ib_raw: Vec<u8> = tris.iter().flatten().flat_map(|i| i.to_le_bytes()).collect();
        let ib = gwe_assets_xray::GeomIndexBuffer {
            index_count: 6,
            raw: ib_raw,
        };
        let geom = LevelGeom {
            vertex_buffers: vec![float_vb(&clean), bad_vb],
            index_buffers: vec![ib.clone(), ib],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let mut report = Vec::new();
        let slots = decode_vertex_buffers("factory", &geom, false, &mut vertices, &mut report)
            .expect("lenient mode keeps loading");
        assert!(slots[0].is_some());
        assert!(slots[1].is_none());
        let mut visuals = vec![test_visual(1, 0, 3), test_visual(2, 3, 3)];
        visuals[1].container.as_mut().unwrap().vertex.id = 1;
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals,
            ..Default::default()
        };
        let mut report = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert_eq!(build.stats.emitted_indices, 3, "only the clean visual emits");
        assert_eq!(
            build.stats.invalid, 1,
            "the damaged visual is rejected, not remapped"
        );
        let bucket: Vec<u32> = build.buckets.values().flatten().copied().collect();
        assert_eq!(bucket, vec![0, 1, 2]);
        // The surviving triangle reads its true vertices: full attribute set.
        for &vi in &bucket {
            let i = vi as usize;
            let got = &vertices[i * WORLD_VERTEX_FLOATS..(i + 1) * WORLD_VERTEX_FLOATS];
            assert_eq!(got, &expected_floats(&clean[i]), "vertex {vi}");
        }
        // AABB of the surviving triangle equals the expected box.
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        for &vi in &bucket {
            let p = clean[vi as usize].0;
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        let mut got_lo = [f32::INFINITY; 3];
        let mut got_hi = [f32::NEG_INFINITY; 3];
        for &vi in &bucket {
            let base = vi as usize * WORLD_VERTEX_FLOATS;
            for k in 0..3 {
                got_lo[k] = got_lo[k].min(vertices[base + k]);
                got_hi[k] = got_hi[k].max(vertices[base + k]);
            }
        }
        assert_eq!(got_lo, lo);
        assert_eq!(got_hi, hi);
        assert_eq!(lo, [0.0, 1.0, 0.5]);
        assert_eq!(hi, [2.0, 5.0, 4.5]);
        assert!(vertices.iter().all(|v| v.is_finite()));
    }

    #[test]
    fn a_shared_vertex_between_two_visuals_is_never_remapped() {
        // One 4-vertex VB and one IB with triangles [0,1,2] and [1,2,3]:
        // vertices 1 and 2 are shared by both visuals.
        let clean: Vec<FloatVertex> = (0..4).map(sample_vertex).collect();
        let tris: Vec<[u16; 3]> = vec![[0, 1, 2], [1, 2, 3]];
        let ib_raw: Vec<u8> = tris.iter().flatten().flat_map(|i| i.to_le_bytes()).collect();
        let ib = gwe_assets_xray::GeomIndexBuffer {
            index_count: 6,
            raw: ib_raw,
        };
        let visuals = || {
            let mut v = vec![test_visual(1, 0, 3), test_visual(1, 3, 3)];
            for vi in &mut v {
                vi.container.as_mut().unwrap().vertex.count = 4;
            }
            v
        };
        let level = LevelFile {
            shader_entries: test_shader_entries(),
            visuals: visuals(),
            ..Default::default()
        };
        // Clean buffer: both visuals emit and read the shared vertices as is.
        let geom = LevelGeom {
            vertex_buffers: vec![float_vb(&clean)],
            index_buffers: vec![ib.clone()],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let slots = decode_vertex_buffers("factory", &geom, false, &mut vertices, &mut Vec::new())
            .expect("clean buffer decodes");
        let mut report = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert_eq!(build.stats.emitted_indices, 6);
        assert_eq!(build.stats.invalid, 0);
        let bucket: Vec<u32> = build.buckets.values().flatten().copied().collect();
        assert_eq!(bucket, vec![0, 1, 2, 1, 2, 3]);
        for (i, want) in clean.iter().enumerate() {
            let got = &vertices[i * WORLD_VERTEX_FLOATS..(i + 1) * WORLD_VERTEX_FLOATS];
            assert_eq!(got, &expected_floats(want), "vertex {i}");
        }
        // Shared vertex 1 = +Inf: the whole buffer is rejected, neither
        // visual emits a triangle and no shifted vertex is left behind.
        let mut bad_vb = float_vb(&clean);
        corrupt_vertex(&mut bad_vb, 1, 4, f32::INFINITY);
        let geom = LevelGeom {
            vertex_buffers: vec![bad_vb],
            index_buffers: vec![ib],
            ..Default::default()
        };
        let mut vertices = Vec::new();
        let mut report = Vec::new();
        let slots = decode_vertex_buffers("factory", &geom, false, &mut vertices, &mut report)
            .expect("lenient mode keeps loading");
        assert!(slots[0].is_none());
        assert!(vertices.is_empty(), "rejected buffer leaves no vertices");
        let line = report
            .iter()
            .find(|l| l.contains("vertex buffer #0"))
            .unwrap_or_else(|| panic!("no diagnostic line: {report:?}"));
        assert!(line.contains("level 'factory'"), "{line}");
        assert!(line.contains("vertex 1 POSITION0"), "{line}");
        let mut report = Vec::new();
        let build = build_indices_by_material(&geom, &level, &slots, &mut vertices, &mut report).unwrap();
        assert_eq!(build.stats.emitted_indices, 0);
        assert_eq!(
            build.stats.invalid, 2,
            "both visuals sharing the damaged buffer are invalid"
        );
        assert!(build.buckets.values().all(|b| b.is_empty()));
    }

    /// Real shipped levels decode every vertex buffer cleanly: strict
    /// geometry mode accepts all of them and no vertex is non-finite
    /// (plan 86 M1). Skipped without game data.
    #[test]
    fn real_level_vertex_buffers_decode_cleanly() {
        const ROOT: &str = r"D:\Games\GlobalWarRust";
        let mut checked = 0;
        for name in ["factory", "fake_start", "labx8"] {
            let path = std::path::Path::new(ROOT)
                .join("gamedata")
                .join("levels")
                .join(name)
                .join("level.geom");
            let Ok(bytes) = std::fs::read(&path) else {
                eprintln!("skip: {} is not present", path.display());
                continue;
            };
            let geom = LevelGeom::parse(&bytes)
                .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()));
            let mut vertices = Vec::new();
            let mut report = Vec::new();
            let slots = decode_vertex_buffers(name, &geom, true, &mut vertices, &mut report)
                .unwrap_or_else(|e| {
                    panic!("{name}: strict geometry rejected a shipped level: {e}")
                });
            assert_eq!(slots.len(), geom.vertex_buffers.len());
            assert_eq!(vertices.len() % WORLD_VERTEX_FLOATS, 0);
            assert!(
                vertices.iter().all(|v| v.is_finite()),
                "{name}: non-finite vertex published"
            );
            let decoded: u32 = slots.iter().flatten().map(|s| s.count).sum();
            let declared: u64 = geom
                .vertex_buffers
                .iter()
                .map(|b| b.vertex_count as u64)
                .sum();
            eprintln!(
                "{name}: {} buffers, {} declared vertices, {decoded} decoded",
                slots.len(),
                declared
            );
            assert!(decoded > 0, "{name}: no vertex decoded");
            checked += 1;
        }
        assert!(checked > 0, "no real level.geom found under {ROOT}");
    }
}
