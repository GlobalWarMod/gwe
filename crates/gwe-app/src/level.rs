//! Real game-data loading for the `gwe` app.
//!
//! Opens a `gamedata` root through `gwe-assets`, reads a level
//! (`levels/<level>/level.geom`, `level.cform` and the `level` visual table),
//! groups the level geometry into per-material batches (one batch per base
//! texture, resolved through [`MaterialResolver`]) and converts everything
//! into the plain CPU payloads `gwe-render` consumes ([`WorldMesh`],
//! [`WorldTexture`], [`MaterialBatch`]). `gwe-render` itself never sees the
//! asset layer.

use std::collections::HashMap;
use std::time::Instant;

use gwe_assets::AssetRoot;
use gwe_assets_xray::{
    generate_bc_mips, is_lightmap_name, CformMesh, DdsFile, DdsFormatClass, GeomVertexBuffer,
    LevelBounds, LevelFile, LevelGeom, LevelVisual, MaterialResolver, ResolvedMaterial, SectorGraph,
    VertexElement,
};
use gwe_render::{
    MaterialBatch, ViewFocus, WorldMesh, WorldTexture, WorldTextureFormat, WORLD_VERTEX_FLOATS,
};
use rayon::prelude::*;

/// Everything the renderer needs for one real level, already decoded on CPU.
pub struct LevelAssets {
    pub level_name: String,
    pub mesh: WorldMesh,
    /// Primary (largest decoded) material texture; the single-texture fallback
    /// used by consumers that only need one texture (e.g. the NPC skin
    /// fallback).
    pub texture: WorldTexture,
    /// Material textures, indexed by [`MaterialBatch::texture`].
    pub textures: Vec<WorldTexture>,
    /// Material draw ranges of [`LevelAssets::mesh`], one per base texture.
    pub batches: Vec<MaterialBatch>,
    /// Per-visual index ranges of [`LevelAssets::mesh`] (`R-1` culling): one
    /// record per `level` visual that emitted triangles, sorted by `visual`
    /// id (== index into `bounds.visuals`). Empty when the level table was
    /// unusable and the VB/IB pairing fallback supplied the geometry.
    pub visuals: Vec<VisualDrawRef>,
    /// World-space bounds + sectors of the `level` visual table (index ==
    /// visual id); empty (`Default`) for the VB/IB pairing fallback.
    pub bounds: LevelBounds,
    /// Sector / portal graph of the `level` sector table (portal culling,
    /// `cull.rs`); empty (`Default`) for the VB/IB pairing fallback.
    pub sectors: SectorGraph,
    pub focus: ViewFocus,
    /// Human readable load report (one line per step, with timings in ms).
    pub report: Vec<String>,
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
#[derive(Clone, Copy)]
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

/// Decodes one vertex element (all `D3DDECLTYPE_*` variants used by X-Ray
/// level vertex declarations) into up to 4 floats. Returns `false` for
/// unsupported/unused types (the caller then keeps default values).
fn decode_element(raw: &[u8], elem: &VertexElement) -> Option<[f32; 4]> {
    let mut out = [0.0f32, 0.0, 0.0, 1.0];
    let off = elem.offset as usize;
    let size = elem.type_size() as usize;
    if size == 0 || off + size > raw.len() {
        return None;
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
            // DEC3N (signed 11:11:10 normalized)
            let packed = f(0).to_bits();
            let x = (packed as i32) << 21 >> 21;
            let y = ((packed as i32) << 10) >> 22;
            let z = ((packed as i32) << 0) >> 22;
            out[0] = x as f32 / 511.0;
            out[1] = y as f32 / 511.0;
            out[2] = z as f32 / 511.0;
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
        _ => return None,
    }
    if out.iter().any(|v| !v.is_finite()) {
        return None;
    }
    Some(out)
}

/// Decodes all vertex buffers of `level.geom` into the interleaved
/// `pos(3) uv(2) normal(3)` layout used by the scene pipeline.
fn decode_vertex_buffers(
    geom: &LevelGeom,
    vertices: &mut Vec<f32>,
    report: &mut Vec<String>,
) -> Vec<Option<VbSlot>> {
    let mut slots: Vec<Option<VbSlot>> = Vec::with_capacity(geom.vertex_buffers.len());
    let mut skipped = 0u32;
    // Normals/uvs missing from a declaration fall back to these constants.
    const DEFAULT_NORMAL: [f32; 3] = [0.0, 1.0, 0.0];
    for vb in &geom.vertex_buffers {
        let stride = vb.vertex_size as usize;
        let count = vb.vertex_count as usize;
        let pos_e = element_at(vb, 0, 0);
        let nrm_e = element_at(vb, 3, 0);
        let uv_e = element_at(vb, 5, 0);
        let Some(pos_e) = pos_e else {
            skipped += 1;
            slots.push(None);
            continue;
        };
        if pos_e.stream != 0 || stride == 0 || vb.raw.len() < stride * count {
            skipped += 1;
            slots.push(None);
            continue;
        }
        let base = (vertices.len() / WORLD_VERTEX_FLOATS) as u32;
        vertices.resize(vertices.len() + count * WORLD_VERTEX_FLOATS, 0.0);
        let mut written = 0u32;
        for i in 0..count {
            let raw = &vb.raw[i * stride..i * stride + stride];
            let Some(pos) = decode_element(raw, &pos_e) else {
                continue;
            };
            let nrm = nrm_e
                .and_then(|e| decode_element(raw, &e))
                .map(|v| [v[0], v[1], v[2]])
                .unwrap_or(DEFAULT_NORMAL);
            let uv = uv_e
                .and_then(|e| decode_element(raw, &e))
                .map(|v| [v[0], v[1]])
                .unwrap_or([0.0, 0.0]);
            let off = ((base + written) as usize) * WORLD_VERTEX_FLOATS;
            let dst = &mut vertices[off..off + WORLD_VERTEX_FLOATS];
            dst[0] = pos[0];
            dst[1] = pos[1];
            dst[2] = pos[2];
            dst[3] = uv[0];
            dst[4] = uv[1];
            dst[5] = nrm[0];
            dst[6] = nrm[1];
            dst[7] = nrm[2];
            written += 1;
        }
        if written == 0 {
            skipped += 1;
            slots.push(None);
            continue;
        }
        slots.push(Some(VbSlot {
            base,
            count: written,
        }));
    }
    if skipped > 0 {
        report.push(format!(
            "  vertex buffers skipped (no usable declaration): {skipped} of {}",
            geom.vertex_buffers.len()
        ));
    }
    slots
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
}

/// Indices one `level` visual emitted into its material bucket: `[offset,
/// offset + count)` of bucket `key` (before the buckets are merged by
/// texture identity into the final index buffer).
struct VisualSpan {
    visual: u32,
    key: String,
    offset: u32,
    count: u32,
}

/// Result of [`build_indices_by_material`]: merged buckets per material key,
/// the per-visual emitted spans inside those buckets and the conversion
/// statistics.
struct MaterialBuild {
    buckets: HashMap<String, Vec<u32>>,
    spans: Vec<VisualSpan>,
    stats: VisualStats,
}

/// Material key of one visual: the base texture name of its `level` shader
/// table entry (`None` for missing/empty entries and for pure lightmap
/// entries — those visuals are drawn with the shared neutral stub texture).
fn visual_material_key(level: &LevelFile, visual: &LevelVisual) -> Option<String> {
    let shader = level.shader(visual.shader_id)?;
    let tex = shader.texture.trim();
    if tex.is_empty() || is_lightmap_name(tex) {
        return None;
    }
    Some(tex.to_owned())
}

/// Builds the merged world index buffers grouped by material: every `level`
/// visual contributes its index range, re-based onto the VB slot it
/// references, into the bucket of its base texture (the empty key holds
/// visuals without a usable shader, drawn with the shared stub texture).
///
/// Visuals may reference overlapping index ranges of the same VB/IB pair
/// (duplicated/instanced visuals); every (vb, ib) index range is emitted only
/// once so no triangle is drawn repeatedly — the emitted piece belongs to the
/// material of the first visual that covers it. Visuals are visited in table
/// order, so the emitted triangles (and their order inside one material) are
/// exactly those of the former single-material path.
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
    report: &mut Vec<String>,
) -> MaterialBuild {
    let mut buckets: HashMap<String, Vec<u32>> = HashMap::new();
    let mut spans: Vec<VisualSpan> = Vec::new();
    let mut st = VisualStats::default();
    // (vb_id, ib_id) -> covered index intervals of that IB.
    let mut coverage: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
    // shader_id -> material key (`None` = no usable base texture).
    let mut material_of: HashMap<u16, Option<String>> = HashMap::new();
    for (vi, visual) in level.visuals.iter().enumerate() {
        let Some(c) = visual.container else {
            st.no_container += 1;
            continue;
        };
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
        let ib_count = ib.index_count as usize;
        let start = c.index.base as usize;
        if start >= ib_count {
            st.invalid += 1;
            continue;
        }
        let avail = (ib_count - start).min(c.index.count as usize);
        let count = avail - avail % 3;
        if count == 0 {
            st.invalid += 1;
            continue;
        }
        let end = start + count;
        if end
            .checked_mul(2)
            .map(|v| v > ib.raw.len())
            .unwrap_or(true)
        {
            st.invalid += 1;
            continue;
        }
        st.requested_indices += count as u64;

        let covered = coverage.entry((vb_id, ib_id)).or_default();
        let pieces = subtract_intervals(covered, start, end);
        if pieces.is_empty() {
            st.duplicate_ranges += 1;
        }
        insert_interval(covered, start, end);
        if !pieces.is_empty() {
            let key = material_of
                .entry(visual.shader_id)
                .or_insert_with(|| visual_material_key(level, visual))
                .clone()
                .unwrap_or_default();
            let bucket = buckets.entry(key.clone()).or_default();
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
                    let a = u16::from_le_bytes([tri[0], tri[1]]) as u32 + vbase;
                    let b = u16::from_le_bytes([tri[2], tri[3]]) as u32 + vbase;
                    let cc = u16::from_le_bytes([tri[4], tri[5]]) as u32 + vbase;
                    if a < slot.count && b < slot.count && cc < slot.count {
                        bucket.push(slot.base + a);
                        bucket.push(slot.base + b);
                        bucket.push(slot.base + cc);
                        st.emitted_indices += 3;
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
        "  visual index ranges: requested {}, emitted {} (overlapping/duplicate ranges skipped: {}, dropped triangles: {})",
        st.requested_indices, st.emitted_indices, st.duplicate_ranges, st.dropped_triangles
    ));
    MaterialBuild {
        buckets,
        spans,
        stats: st,
    }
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

/// Fallback: pair each vertex buffer with the index buffer of the same id and
/// use the whole buffers (used when the `level` visual table is unusable).
fn build_indices_from_pairs(geom: &LevelGeom, slots: &[Option<VbSlot>]) -> Vec<u32> {
    let mut indices: Vec<u32> = Vec::new();
    for (id, ib) in geom.index_buffers.iter().enumerate() {
        let Some(Some(slot)) = slots.get(id) else {
            continue;
        };
        for tri in ib.raw.chunks_exact(6) {
            let a = u16::from_le_bytes([tri[0], tri[1]]) as u32;
            let b = u16::from_le_bytes([tri[2], tri[3]]) as u32;
            let cc = u16::from_le_bytes([tri[4], tri[5]]) as u32;
            if a < slot.count && b < slot.count && cc < slot.count {
                indices.push(slot.base + a);
                indices.push(slot.base + b);
                indices.push(slot.base + cc);
            }
        }
    }
    indices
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

/// Index of the shared stub texture, created on first use.
fn stub_texture_index(textures: &mut Vec<WorldTexture>, stub: &mut Option<u32>) -> u32 {
    if let Some(i) = *stub {
        return i;
    }
    let i = textures.len() as u32;
    textures.push(stub_texture());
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
    let bytes = root.read(path).map_err(|e| format!("read: {e}"))?;
    parse_dds_texture(&bytes)
}

/// Parses one DDS buffer into a [`WorldTexture`] (see [`load_texture`]).
fn parse_dds_texture(bytes: &[u8]) -> Result<ParsedTexture, String> {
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
        let mut data = Vec::with_capacity(chain.total_bytes);
        for m in &chain.mips {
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
        let mut mips = chain.mips.len() as u32;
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

/// Loads a whole level (geometry, material textures + batches, camera focus)
/// from an asset root.
pub fn load(root_path: &str, level_arg: Option<&str>) -> Result<LevelAssets, String> {
    let t_all = Instant::now();
    let root = AssetRoot::open(root_path).map_err(|e| e.to_string())?;
    let mut report = Vec::new();
    report.push(format!("asset root: {}", root.root_path().display()));

    let level_name = pick_level(&root, level_arg)?;
    report.push(format!("level: {level_name}"));

    // --- level.geom --------------------------------------------------------
    let geom_path = format!("levels/{level_name}/level.geom");
    let t0 = Instant::now();
    let geom_bytes = root
        .read(&geom_path)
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
    let level_file = match root.read(&level_path) {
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
            Err(e) => {
                report.push(format!("level: parse failed ({e}) — falling back to VB/IB pairing"));
                None
            }
        },
        Err(e) => {
            report.push(format!("level: not readable ({e}) — falling back to VB/IB pairing"));
            None
        }
    };

    // --- convert to the renderer's world mesh ------------------------------
    let t3 = Instant::now();
    let mut vertices: Vec<f32> =
        Vec::with_capacity(geom.total_vertices() as usize * WORLD_VERTEX_FLOATS);
    let slots = {
        let _z = gwe_profiler::zone!("assets/load_level/convert/vertices");
        decode_vertex_buffers(&geom, &mut vertices, &mut report)
    };
    let decode_ms = t3.elapsed().as_secs_f64() * 1000.0;

    // --- indices, grouped by material (base texture) ------------------------
    let t4 = Instant::now();
    let mut material_indices: HashMap<String, Vec<u32>> = HashMap::new();
    let mut visual_spans: Vec<VisualSpan> = Vec::new();
    let visual_draws: Vec<VisualDrawRef>;
    let mut visual_emitted: u64 = 0;
    if let Some(level) = &level_file {
        let _z = gwe_profiler::zone!("assets/load_level/convert/indices");
        let build = build_indices_by_material(&geom, level, &slots, &mut report);
        material_indices = build.buckets;
        visual_spans = build.spans;
        visual_emitted = build.stats.emitted_indices;
    }
    if material_indices.values().all(|v| v.is_empty()) {
        let _z = gwe_profiler::zone!("assets/load_level/convert/indices_pairs");
        report.push("  no indices from visuals — pairing VB[i] with IB[i] directly".to_string());
        let idx = build_indices_from_pairs(&geom, &slots);
        if !idx.is_empty() {
            material_indices.clear();
            material_indices.insert(String::new(), idx);
        }
    }
    let index_ms = t4.elapsed().as_secs_f64() * 1000.0;

    // --- material batches: one batch per texture -----------------------------
    // Materials sharing one texture (including every material whose texture is
    // not installed, all of which use the shared stub) are merged into a
    // single batch, so the level is drawn with one draw call per texture.
    let t5 = Instant::now();
    let mut indices: Vec<u32> = Vec::new();
    let mut textures: Vec<WorldTexture> = Vec::new();
    let mut batches: Vec<MaterialBatch> = Vec::new();
    {
        let _z = gwe_profiler::zone!("assets/load_level/textures");
        let resolver = MaterialResolver::new(&root);
        let mut stub: Option<u32> = None;
        // Deterministic material order (the hash map iteration is not).
        let mut keys: Vec<&String> = material_indices
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, _)| k)
            .collect();
        keys.sort();
        // Texture identity -> indices of all material keys using it. `""` is
        // the shared stub; everything else is the lowercase virtual path of
        // the DDS file (two names may resolve to one file).
        let mut identity_texture: HashMap<String, u32> = HashMap::new();
        let mut identity_indices: HashMap<String, Vec<u32>> = HashMap::new();
        let mut decoded_files = 0u32;
        let mut decoded_bytes: u64 = 0;
        let mut compressed_files = 0u32;
        let mut total_mips = 0u32;
        let mut found = 0u32;
        let mut missing = 0u32;
        let mut decode_failed = 0u32;
        let mut no_material = 0u32;
        let mut formats: HashMap<String, u32> = HashMap::new();
        // BC1..BC5 files that stored only their base level: how many, how
        // many mip levels were generated, their payload (VRAM) and CPU time.
        let mut bc_no_mip = 0u32;
        let mut bc_gen_mips = 0u32;
        let mut bc_gen_bytes = 0u64;
        let mut bc_gen_ms = 0.0f64;

        // --- resolve every material key in parallel -------------------------
        let t_resolve = Instant::now();
        let resolved: Vec<Option<ResolvedMaterial>> = {
            let _zr = gwe_profiler::zone!("assets/load_level/resolve");
            keys.par_iter()
                .map(|k| {
                    if k.is_empty() {
                        None
                    } else {
                        Some(resolver.resolve(k, &level_name))
                    }
                })
                .collect()
        };
        let resolve_ms = t_resolve.elapsed().as_secs_f64() * 1000.0;

        // Unique DDS files in first-occurrence order (identity = lowercase
        // virtual path; `""` selects the shared stub).
        let mut unique_paths: Vec<(String, String)> = Vec::new();
        let mut unique_pos: HashMap<String, usize> = HashMap::new();
        let mut key_identity: Vec<String> = Vec::with_capacity(keys.len());
        for (ki, key) in keys.iter().enumerate() {
            let identity = if key.is_empty() {
                no_material += 1;
                String::new()
            } else {
                match resolved[ki].as_ref() {
                    Some(r) if r.exists => match &r.texture_path {
                        Some(path) => {
                            found += 1;
                            let lower = path.to_ascii_lowercase();
                            if !unique_pos.contains_key(&lower) {
                                unique_pos.insert(lower.clone(), unique_paths.len());
                                unique_paths.push((lower.clone(), path.clone()));
                            }
                            lower
                        }
                        None => {
                            missing += 1;
                            String::new()
                        }
                    },
                    _ => {
                        missing += 1;
                        String::new()
                    }
                }
            };
            key_identity.push(identity);
        }

        // --- load the unique DDS files in parallel: BC files are copied as
        // GPU blocks (with their mip chain), unpacked ones decoded to RGBA8 --
        let t_parallel = Instant::now();
        let mut loaded: Vec<Result<ParsedTexture, String>> = {
            let _zd = gwe_profiler::zone!("assets/load_level/decode");
            unique_paths
                .par_iter()
                .map(|(_, path)| load_texture(&root, path))
                .collect()
        };
        let parallel_ms = t_parallel.elapsed().as_secs_f64() * 1000.0;

        let mut unique_texture: Vec<Option<u32>> = vec![None; unique_paths.len()];
        // Offset of each key's indices inside its texture identity group.
        let mut key_offsets: Vec<u32> = Vec::with_capacity(keys.len());
        for (ki, key) in keys.iter().enumerate() {
            let identity = key_identity[ki].clone();
            let tex_index = if identity.is_empty() {
                stub_texture_index(&mut textures, &mut stub)
            } else {
                let pos = unique_pos[&identity];
                if let Some(ti) = unique_texture[pos] {
                    ti
                } else {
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
                            ti
                        }
                        Err(e) => {
                            decode_failed += 1;
                            if decode_failed <= 3 {
                                report.push(format!(
                                    "  texture decode failed: '{key}' -> {}: {e}",
                                    unique_paths[pos].1
                                ));
                            }
                            stub_texture_index(&mut textures, &mut stub)
                        }
                    }
                }
            };
            identity_texture.entry(identity.clone()).or_insert(tex_index);
            let group = identity_indices.entry(identity).or_default();
            key_offsets.push(group.len() as u32);
            group.extend_from_slice(&material_indices[key.as_str()]);
        }
        // Largest batches first (early Z), then by texture identity.
        let mut identities: Vec<(String, u32)> = identity_indices
            .iter()
            .map(|(id, v)| (id.clone(), v.len() as u32))
            .collect();
        identities.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        // Texture identity -> (batch index, base of its indices in `indices`).
        let mut identity_final: HashMap<String, (u16, u32)> = HashMap::new();
        for (identity, count) in &identities {
            let tex_index = identity_texture.get(identity).copied().unwrap_or(0);
            let start = indices.len() as u32;
            if batches.len() > u16::MAX as usize {
                return Err(format!(
                    "level '{level_name}': too many material batches for the visual draw map"
                ));
            }
            let batch_index = batches.len() as u16;
            indices.extend_from_slice(&identity_indices[identity]);
            batches.push(MaterialBatch {
                index_start: start,
                index_count: *count,
                texture: tex_index,
            });
            identity_final.insert(identity.clone(), (batch_index, start));
        }
        visual_draws = build_visual_draws(
            &visual_spans,
            &keys,
            &key_offsets,
            &key_identity,
            &identity_final,
        );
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
            "materials: {} shader entries ({} non-empty), {} material keys -> {} batches (one per texture), {} indices (single-material visual path emitted {})",
            shader_entries,
            shader_valid,
            keys.len(),
            batches.len(),
            indices.len(),
            visual_emitted
        ));
        report.push(format!(
            "textures: {} uploaded ({} DDS files, {:.1} MB payload, {} compressed, {} mips) for {} material keys — {} found, {} missing, {} decode failed, {} without shader/texture -> shared stub | formats [{}] | resolve {:.1} ms (par), load {:.1} ms (par), resolve+load+upload {:.1} ms",
            textures.len(),
            decoded_files,
            decoded_bytes as f64 / (1024.0 * 1024.0),
            compressed_files,
            total_mips,
            keys.len(),
            found,
            missing,
            decode_failed,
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
        let unresolved = missing + decode_failed + no_material;
        if unresolved > 0 {
            log::warn!(
                "level '{level_name}': {} of {} material textures unresolved ({} found/decoded, {} missing, {} decode failed, {} without shader) — the shared neutral stub is drawn for them",
                unresolved,
                keys.len(),
                found,
                missing,
                decode_failed,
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
    let texture = textures.get(primary).cloned().unwrap_or_else(stub_texture);

    let mesh = WorldMesh { vertices, indices };
    if mesh.is_empty() {
        return Err(format!(
            "level '{level_name}': no drawable geometry decoded ({} vertices, {} indices)",
            mesh.vertex_count(),
            mesh.indices.len()
        ));
    }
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
    drop(geom);
    drop(material_indices);
    // --- world bounds of the visual table (R-1 frustum culling) ----------
    let bounds = match &level_file {
        Some(level) => {
            let t = Instant::now();
            let lb = {
                let _z = gwe_profiler::zone!("assets/load_level/bounds");
                LevelBounds::compute(level)
            };
            report.push(format!(
                "bounds: {} visuals, {} sectors | {} without usable bounds, {} sectorless, {} shared | {} triangles | {:.1} ms",
                lb.visuals.len(),
                lb.sectors.len(),
                lb.no_bounds_visuals,
                lb.sectorless_visuals,
                lb.shared_visuals,
                lb.total_triangles,
                t.elapsed().as_secs_f64() * 1000.0
            ));
            lb
        }
        None => LevelBounds::default(),
    };
    // --- sector / portal graph of the level (portal culling) --------------
    let sectors = match &level_file {
        Some(level) => {
            let t = Instant::now();
            let g = {
                let _z = gwe_profiler::zone!("assets/load_level/sectors");
                SectorGraph::build(level, &bounds)
            };
            report.push(format!(
                "sector graph: {} sectors, {} portals ({} valid, {} degenerate, {} bad sector refs), {} sectorless visuals, {} components, {} isolated | {:.3} ms",
                g.stats.sectors,
                g.stats.portals,
                g.stats.valid_portals,
                g.stats.degenerate_portals,
                g.stats.bad_sector_portals,
                g.stats.sectorless_visuals,
                g.stats.components,
                g.stats.isolated_sectors,
                t.elapsed().as_secs_f64() * 1000.0
            ));
            g
        }
        None => SectorGraph::default(),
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
    drop(level_file);

    // --- level.cform (AABB for the camera) ---------------------------------
    let cform_path = format!("levels/{level_name}/level.cform");
    let mut cform_aabb: Option<[f32; 6]> = None;
    if root.exists(&cform_path) {
        let t = Instant::now();
        match root.read(&cform_path) {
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
                        } else {
                            report.push("  cform aabb is degenerate — using mesh bounds".to_string());
                        }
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

    report.push(format!(
        "level load done: {:.1} ms total (CPU)",
        t_all.elapsed().as_secs_f64() * 1000.0
    ));
    Ok(LevelAssets {
        level_name,
        mesh,
        texture,
        textures,
        batches,
        visuals: visual_draws,
        bounds,
        sectors,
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
    fn synthetic_dxt1_dds(width: u32, height: u32, mip_count: u32, payload: &[u8]) -> Vec<u8> {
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
        let build = build_indices_by_material(&geom, &level, &slots, &mut report);
        let buckets = &build.buckets;
        let stats = &build.stats;
        assert_eq!(stats.emitted_indices, 9, "three triangles emitted");
        assert_eq!(buckets[&"crete\\crete_a".to_string()], vec![100, 101, 102]);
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
                (0, "crete\\crete_a", 0, 3),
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
}
