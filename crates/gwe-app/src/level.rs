//! Real game-data loading for the `gwe` app.
//!
//! Opens a `gamedata` root through `gwe-assets`, reads a level
//! (`levels/<level>/level.geom`, `level.cform` and the `level` visual table)
//! plus a real DDS texture, and converts them into the plain CPU payloads
//! `gwe-render` consumes ([`WorldMesh`], [`WorldTexture`]). `gwe-render` itself
//! never sees the asset layer.

use std::collections::HashMap;
use std::time::Instant;

use gwe_assets::AssetRoot;
use gwe_assets_xray::{
    CformMesh, DdsFile, GeomVertexBuffer, LevelFile, LevelGeom, VertexElement,
};
use gwe_render::{ViewFocus, WorldMesh, WorldTexture, WORLD_VERTEX_FLOATS};

/// Everything the renderer needs for one real level, already decoded on CPU.
pub struct LevelAssets {
    pub level_name: String,
    pub mesh: WorldMesh,
    pub texture: WorldTexture,
    pub focus: ViewFocus,
    /// Human readable load report (one line per step, with timings in ms).
    pub report: Vec<String>,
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

/// Builds the merged world mesh: every `level` visual contributes its index
/// range, re-based onto the VB slot it references.
///
/// Visuals may reference overlapping index ranges of the same VB/IB pair
/// (duplicated/instanced visuals); every (vb, ib) index range is emitted only
/// once so no triangle is drawn repeatedly.
fn build_indices_from_visuals(
    geom: &LevelGeom,
    level: &LevelFile,
    slots: &[Option<VbSlot>],
    report: &mut Vec<String>,
) -> (Vec<u32>, VisualStats) {
    let mut indices: Vec<u32> = Vec::with_capacity(geom.total_indices().min(u32::MAX as u64) as usize);
    let mut st = VisualStats::default();
    // (vb_id, ib_id) -> covered index intervals of that IB.
    let mut coverage: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
    for visual in &level.visuals {
        let Some(c) = visual.container else {
            st.no_container += 1;
            continue;
        };
        let vb_id = c.vertex.id as usize;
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
                if a < slot.count && b < slot.count && cc < slot.count {
                    indices.push(slot.base + a);
                    indices.push(slot.base + b);
                    indices.push(slot.base + cc);
                    st.emitted_indices += 3;
                } else {
                    st.dropped_triangles += 1;
                }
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
    (indices, st)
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

/// Finds and decodes the first usable real DDS texture of the root.
fn find_texture(root: &AssetRoot, report: &mut Vec<String>) -> Result<(WorldTexture, String), String> {
    const DIRS: [&str; 6] = [
        "textures/crete",
        "textures/mtl",
        "textures/detail",
        "textures/terrain",
        "textures/item",
        "textures",
    ];
    let mut candidates: Vec<String> = Vec::new();
    for dir in DIRS {
        let Ok(entries) = root.list_dir(dir) else {
            continue;
        };
        for name in entries {
            if name.ends_with('/') {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if !lower.ends_with(".dds") {
                continue;
            }
            if lower.starts_with('$')
                || lower.contains("_bump")
                || lower.contains("lmap")
                || lower.contains("lods")
                || lower.contains("_nm")
                || lower.contains("_det")
                || lower.contains("water")
                || lower.contains("sky")
            {
                continue;
            }
            let path = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            if !candidates.contains(&path) {
                candidates.push(path);
            }
        }
    }
    if candidates.is_empty() {
        return Err("no .dds candidates found under textures/".to_string());
    }
    let mut tried = 0u32;
    let mut skipped_flat = 0u32;
    let mut skipped_bad = 0u32;
    for path in candidates.iter().take(96) {
        tried += 1;
        let Ok(bytes) = root.read(path) else {
            skipped_bad += 1;
            continue;
        };
        let t = Instant::now();
        let Ok(dds) = DdsFile::parse(&bytes) else {
            skipped_bad += 1;
            continue;
        };
        let (w, h) = (dds.width(), dds.height());
        let Some(rgba) = dds.rgba8.as_ref() else {
            skipped_bad += 1;
            continue;
        };
        if w == 0 || h == 0 || w > 4096 || h > 4096 || rgba.len() != (w as usize) * (h as usize) * 4 {
            skipped_bad += 1;
            continue;
        }
        // Reject flat (single colour) images: they would make the screenshot
        // statistics meaningless.
        let mut min_l = 255u8;
        let mut max_l = 0u8;
        for px in rgba.chunks_exact(4).step_by(7) {
            let l = ((px[0] as u32 * 77 + px[1] as u32 * 150 + px[2] as u32 * 29) >> 8) as u8;
            min_l = min_l.min(l);
            max_l = max_l.max(l);
        }
        if max_l.saturating_sub(min_l) < 8 {
            skipped_flat += 1;
            continue;
        }
        let decode_ms = t.elapsed().as_secs_f64() * 1000.0;
        report.push(format!(
            "texture: {path} — {}x{} {} ({} bytes file, rgba8 {} bytes, decode {:.1} ms){}",
            w,
            h,
            dds.format_desc,
            bytes.len(),
            rgba.len(),
            decode_ms,
            dds.decode_note
                .as_ref()
                .map(|n| format!(" note: {n}"))
                .unwrap_or_default()
        ));
        report.push(format!(
            "  texture candidates tried: {tried} of {} (bad {skipped_bad}, flat {skipped_flat})",
            candidates.len()
        ));
        return Ok((
            WorldTexture {
                width: w,
                height: h,
                rgba8: rgba.clone(),
            },
            path.clone(),
        ));
    }
    Err(format!(
        "no decodable non-flat DDS among {} candidates (bad {skipped_bad}, flat {skipped_flat})",
        candidates.len()
    ))
}

/// Loads a whole level (geometry + texture + camera focus) from an asset root.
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

    let t4 = Instant::now();
    let mut indices = Vec::new();
    if let Some(level) = &level_file {
        let _z = gwe_profiler::zone!("assets/load_level/convert/indices");
        let (idx, _stats) = build_indices_from_visuals(&geom, level, &slots, &mut report);
        indices = idx;
    }
    if indices.is_empty() {
        let _z = gwe_profiler::zone!("assets/load_level/convert/indices_pairs");
        report.push("  no indices from visuals — pairing VB[i] with IB[i] directly".to_string());
        indices = build_indices_from_pairs(&geom, &slots);
    }
    let index_ms = t4.elapsed().as_secs_f64() * 1000.0;

    let mesh = WorldMesh { vertices, indices };
    if mesh.is_empty() {
        return Err(format!(
            "level '{level_name}': no drawable geometry decoded ({} vertices, {} indices)",
            mesh.vertex_count(),
            mesh.indices.len()
        ));
    }
    report.push(format!(
        "world mesh: {} vertices, {} indices ({} triangles) | decode {decode_ms:.1} ms, indices {index_ms:.1} ms",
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

    // --- texture -----------------------------------------------------------
    let (texture, _tex_path) = {
        let _z = gwe_profiler::zone!("assets/load_level/texture");
        find_texture(&root, &mut report)?
    };

    report.push(format!(
        "level load done: {:.1} ms total (CPU)",
        t_all.elapsed().as_secs_f64() * 1000.0
    ));
    Ok(LevelAssets {
        level_name,
        mesh,
        texture,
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
}
