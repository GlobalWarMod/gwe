//! Level container readers:
//!
//! * `level.geom` — `fsL_*` chunk container with vertex buffers (D3D9 vertex
//!   declarations + raw vertices), index buffers and slide windows
//!   (`Layers/xrRender_R2/r2_loader.cpp`: `LoadBuffers`, `LoadSWIs`);
//! * `level` — `fsL_HEADER`/`fsL_SHADERS`/`fsL_VISUALS`/`fsL_PORTALS`/
//!   `fsL_LIGHT_DYNAMIC`/`fsL_GLOWS`/`fsL_SECTORS` chunk container; visuals are
//!   OGF chunk streams referencing the shared VB/IB by container id;
//! * `level.cform` — `hdrCFORM` + `Fvector[]` vertices + `CDB::TRI[]` faces
//!   (`xrCDB/xrArea.cpp`, `Common/LevelStructure.hpp`);
//! * `level.ai` — `hdrNODES` header of the AI graph;
//! * `level.game` — patrol path / rpoint chunk container (`Common/LevelGameDef.h`);
//! * `level.spawn` — flat chunk list, one spawn entity per chunk
//!   (`xrServer_perform_sls_default.cpp`).

use std::collections::BTreeMap;

use crate::chunk::{read_chunks_lenient, ChunkInfo, Cursor};
use crate::error::{XrayError, XrayResult};
use crate::ogf::{mt_type, mt_type_name, FSlideWindowItem, OgfFile, OgfGeomContainer};

/// `fsL_*` chunk ids (`Common/LevelStructure.hpp`).
pub mod level_chunk {
    pub const FS_L_HEADER: u32 = 1;
    pub const FS_L_SHADERS: u32 = 2;
    pub const FS_L_VISUALS: u32 = 3;
    pub const FS_L_PORTALS: u32 = 4;
    pub const FS_L_LIGHT_DYNAMIC: u32 = 6;
    pub const FS_L_GLOWS: u32 = 7;
    pub const FS_L_SECTORS: u32 = 8;
    pub const FS_L_VB: u32 = 9;
    pub const FS_L_IB: u32 = 10;
    pub const FS_L_SWIS: u32 = 11;
}

/// `fsP_*` sector sub-chunk ids.
pub mod sector_chunk {
    pub const FS_P_PORTALS: u32 = 1;
    pub const FS_P_ROOT: u32 = 2;
}

/// `WAY_*` / `POINT_*` chunk ids (`Common/LevelGameDef.h`).
pub mod game_def {
    pub const WAY_BASE: u32 = 0x1000;
    pub const WAY_PATROLPATH_CHUNK: u32 = 0x1000;
    pub const WAYOBJECT_CHUNK_VERSION: u32 = 0x0001;
    pub const WAYOBJECT_CHUNK_POINTS: u32 = 0x0002;
    pub const WAYOBJECT_CHUNK_LINKS: u32 = 0x0003;
    pub const WAYOBJECT_CHUNK_TYPE: u32 = 0x0004;
    pub const WAYOBJECT_CHUNK_NAME: u32 = 0x0005;
    pub const POINT_BASE: u32 = 0x2000;
    pub const RPOINT_CHUNK: u32 = 0x2000;
    pub const WAYOBJECT_VERSION: u16 = 0x0013;
}

// ---------------------------------------------------------------------------
// level.geom
// ---------------------------------------------------------------------------

/// D3D9 vertex declaration element (`D3DVERTEXELEMENT9`, 8 bytes).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VertexElement {
    pub stream: u16,
    pub offset: u16,
    pub type_: u8,
    pub method: u8,
    pub usage: u8,
    pub usage_index: u8,
}

impl VertexElement {
    pub fn is_end(&self) -> bool {
        self.stream == 0xff
    }

    /// Size in bytes of the element type (`D3DDECLTYPE_*`).
    pub fn type_size(&self) -> u32 {
        match self.type_ {
            0 => 4,  // FLOAT1
            1 => 8,  // FLOAT2
            2 => 12, // FLOAT3
            3 => 16, // FLOAT4
            4 => 4,  // D3DCOLOR
            5 => 4,  // UBYTE4
            6 => 4,  // SHORT2
            7 => 8,  // SHORT4
            8 => 4,  // UBYTE4N
            9 => 4,  // SHORT2N
            10 => 8, // SHORT4N
            11 => 4, // USHORT2N
            12 => 8, // USHORT4N
            13 => 4, // UDEC3
            14 => 4, // DEC3N
            15 => 4, // FLOAT16_2
            16 => 8, // FLOAT16_4
            _ => 0,  // UNUSED
        }
    }

    /// `D3DDECLUSAGE_*` name.
    pub fn usage_name(&self) -> &'static str {
        match self.usage {
            0 => "POSITION",
            1 => "BLENDWEIGHT",
            2 => "BLENDINDICES",
            3 => "NORMAL",
            4 => "PSIZE",
            5 => "TEXCOORD",
            6 => "TANGENT",
            7 => "BINORMAL",
            8 => "TESSFACTOR",
            9 => "POSITIONT",
            10 => "COLOR",
            11 => "FOG",
            12 => "DEPTH",
            13 => "SAMPLE",
            _ => "?",
        }
    }
}

/// One vertex buffer of `level.geom` (`fsL_VB`).
#[derive(Debug, Clone, Default)]
pub struct GeomVertexBuffer {
    pub decl: Vec<VertexElement>,
    pub vertex_count: u32,
    pub vertex_size: u32,
    pub raw: Vec<u8>,
}

/// One index buffer of `level.geom` (`fsL_IB`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeomIndexBuffer {
    pub index_count: u32,
    pub raw: Vec<u8>,
}

/// Parsed `level.geom`.
#[derive(Debug, Clone, Default)]
pub struct LevelGeom {
    /// `fsL_HEADER`: `(XRLC_version, XRLC_quality)`.
    pub header: Option<(u16, u16)>,
    pub chunks: Vec<ChunkInfo>,
    pub vertex_buffers: Vec<GeomVertexBuffer>,
    pub index_buffers: Vec<GeomIndexBuffer>,
    /// `fsL_SWIS`: slide-window items (one per visual id / LOD set).
    pub swis: Vec<FSlideWindowItem>,
    pub warnings: Vec<String>,
}

impl LevelGeom {
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let _z = gwe_profiler::zone!("assets/parse/level.geom");
        let (chunks, tail_err) = read_chunks_lenient(data);
        let mut out = LevelGeom {
            chunks: chunks.clone(),
            ..Default::default()
        };
        if let Some(e) = tail_err {
            out.warnings.push(format!("chunk stream: {e}"));
        }
        for ch in &chunks {
            if ch.compressed {
                out.warnings.push(format!("chunk 0x{:X} is compressed (skipped)", ch.id));
                continue;
            }
            let payload = &data[ch.offset..ch.end()];
            match ch.id {
                level_chunk::FS_L_HEADER => {
                    if payload.len() >= 4 {
                        out.header = Some((
                            u16::from_le_bytes([payload[0], payload[1]]),
                            u16::from_le_bytes([payload[2], payload[3]]),
                        ));
                    }
                }
                level_chunk::FS_L_VB => {
                    out.vertex_buffers = parse_vb_chunk(payload)?;
                }
                level_chunk::FS_L_IB => {
                    out.index_buffers = parse_ib_chunk(payload)?;
                }
                level_chunk::FS_L_SWIS => {
                    let mut cur = Cursor::new(payload);
                    let item_count = cur.u32()?;
                    if item_count as usize > 1_000_000 {
                        return Err(XrayError::invalid(
                            "level.geom swis",
                            format!("swi item count {item_count} is too large"),
                        ));
                    }
                    for _ in 0..item_count {
                        let mut reserved = [0u32; 4];
                        for r in &mut reserved {
                            *r = cur.u32()?;
                        }
                        let count = cur.u32()?;
                        let need = count as usize * 8;
                        if cur.remaining() < need {
                            return Err(XrayError::truncated("level.geom swi", need, cur.remaining()));
                        }
                        let mut sw = Vec::with_capacity(count as usize);
                        for _ in 0..count {
                            let offset = cur.u32()?;
                            let num_tris = cur.u16()?;
                            let num_verts = cur.u16()?;
                            sw.push(crate::ogf::FSlideWindow {
                                offset,
                                num_tris,
                                num_verts,
                            });
                        }
                        out.swis.push(FSlideWindowItem { reserved, sw });
                    }
                }
                level_chunk::FS_L_SHADERS | level_chunk::FS_L_VISUALS | level_chunk::FS_L_PORTALS
                | level_chunk::FS_L_LIGHT_DYNAMIC | level_chunk::FS_L_GLOWS | level_chunk::FS_L_SECTORS => {
                    // These belong to the `level` file, not `level.geom`; keep silent.
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// Total vertex count over all vertex buffers.
    pub fn total_vertices(&self) -> u64 {
        self.vertex_buffers.iter().map(|b| b.vertex_count as u64).sum()
    }

    /// Total index count over all index buffers.
    pub fn total_indices(&self) -> u64 {
        self.index_buffers.iter().map(|b| b.index_count as u64).sum()
    }
}

fn parse_vertex_decl(cur: &mut Cursor<'_>) -> XrayResult<(Vec<VertexElement>, u32)> {
    let mut decl = Vec::new();
    let mut vertex_size = 0u32;
    for _ in 0..66 {
        if cur.remaining() < 8 {
            return Err(XrayError::truncated("vertex decl", 8, cur.remaining()));
        }
        let e = VertexElement {
            stream: cur.u16()?,
            offset: cur.u16()?,
            type_: cur.u8()?,
            method: cur.u8()?,
            usage: cur.u8()?,
            usage_index: cur.u8()?,
        };
        if e.is_end() {
            decl.push(e);
            break;
        }
        let end = e.offset as u32 + e.type_size();
        if e.stream == 0 && end > vertex_size {
            vertex_size = end;
        }
        decl.push(e);
        if decl.len() >= 65 && !e.is_end() {
            return Err(XrayError::invalid("vertex decl", "no D3DDECL_END terminator"));
        }
    }
    Ok((decl, vertex_size))
}

fn parse_vb_chunk(payload: &[u8]) -> XrayResult<Vec<GeomVertexBuffer>> {
    let mut cur = Cursor::new(payload);
    let count = cur.u32()?;
    if count as usize > 100_000 {
        return Err(XrayError::invalid(
            "level.geom vb",
            format!("vertex buffer count {count} is too large"),
        ));
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let (decl, vertex_size) = parse_vertex_decl(&mut cur)?;
        let vertex_count = cur.u32()?;
        if vertex_size == 0 {
            // Declaration without usable elements: cannot advance reliably.
            return Err(XrayError::invalid("level.geom vb", "zero vertex size"));
        }
        let bytes = vertex_count as u64 * vertex_size as u64;
        if bytes > usize::MAX as u64 || cur.remaining() < bytes as usize {
            return Err(XrayError::truncated("level.geom vb data", bytes as usize, cur.remaining()));
        }
        let raw = cur.read_bytes(bytes as usize)?.to_vec();
        out.push(GeomVertexBuffer {
            decl,
            vertex_count,
            vertex_size,
            raw,
        });
    }
    Ok(out)
}

fn parse_ib_chunk(payload: &[u8]) -> XrayResult<Vec<GeomIndexBuffer>> {
    let mut cur = Cursor::new(payload);
    let count = cur.u32()?;
    if count as usize > 100_000 {
        return Err(XrayError::invalid(
            "level.geom ib",
            format!("index buffer count {count} is too large"),
        ));
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let index_count = cur.u32()?;
        let bytes = index_count as u64 * 2;
        if bytes > usize::MAX as u64 || cur.remaining() < bytes as usize {
            return Err(XrayError::truncated("level.geom ib data", bytes as usize, cur.remaining()));
        }
        let raw = cur.read_bytes(bytes as usize)?.to_vec();
        out.push(GeomIndexBuffer { index_count, raw });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// `level` file (shaders, visuals, sectors, portals, lights, glows)
// ---------------------------------------------------------------------------

/// One sector of `fsL_SECTORS`.
#[derive(Debug, Clone, Default)]
pub struct LevelSector {
    /// Root visual id (`fsP_Root`).
    pub root_id: u32,
    /// Portal ids (`fsP_Portals`, u16 array).
    pub portal_ids: Vec<u16>,
}

/// One portal of `fsL_PORTALS` (`CPortal::level_portal_data_t`,
/// `xrRender/r__sector.h`): two sectors and the polygon (up to 6 vertices)
/// separating them. Stored as a fixed 80-byte record: `u16 sector_front`,
/// `u16 sector_back`, `Fvector vertices[6]`, `u32 count`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LevelPortal {
    /// Sector in front of the polygon (`sector_front`).
    pub sector_front: u16,
    /// Sector behind the polygon (`sector_back`).
    pub sector_back: u16,
    /// Polygon vertices as stored; only `vertex_count` entries are valid.
    pub vertices: [[f32; 3]; 6],
    /// `svector<Fvector, 6>::count` (clamped to 6).
    pub vertex_count: u8,
    /// Polygon centre (mean of the valid vertices).
    pub center: [f32; 3],
    /// Bounding sphere radius around `center`.
    pub radius: f32,
}

impl LevelPortal {
    /// File layout size of one portal record (`sizeof(level_portal_data_t)`).
    pub const RECORD_SIZE: usize = 80;

    /// Valid polygon vertices.
    pub fn polygon(&self) -> &[[f32; 3]] {
        &self.vertices[..self.vertex_count as usize]
    }

    /// Parses `CPortal::level_portal_data_t` records; returns the portals that
    /// fit completely plus diagnostics for malformed ones.
    pub fn parse_chunk(payload: &[u8]) -> (Vec<LevelPortal>, Vec<String>) {
        let mut out = Vec::with_capacity(payload.len() / Self::RECORD_SIZE);
        let mut warnings = Vec::new();
        let count = payload.len() / Self::RECORD_SIZE;
        if payload.len() % Self::RECORD_SIZE != 0 {
            warnings.push(format!(
                "portals: {} trailing bytes after {count} records",
                payload.len() % Self::RECORD_SIZE
            ));
        }
        for i in 0..count {
            let rec = &payload[i * Self::RECORD_SIZE..(i + 1) * Self::RECORD_SIZE];
            let sector_front = u16::from_le_bytes([rec[0], rec[1]]);
            let sector_back = u16::from_le_bytes([rec[2], rec[3]]);
            let mut vertices = [[0.0f32; 3]; 6];
            for (k, v) in vertices.iter_mut().enumerate() {
                let o = 4 + k * 12;
                *v = [
                    f32::from_le_bytes(rec[o..o + 4].try_into().unwrap()),
                    f32::from_le_bytes(rec[o + 4..o + 8].try_into().unwrap()),
                    f32::from_le_bytes(rec[o + 8..o + 12].try_into().unwrap()),
                ];
            }
            let stored = u32::from_le_bytes(rec[76..80].try_into().unwrap());
            let vertex_count = if stored as usize > 6 {
                warnings.push(format!("portal {i}: vertex count {stored} > 6 (clamped)"));
                6
            } else {
                stored as u8
            };
            let n = vertex_count as usize;
            let mut sum = [0.0f32; 3];
            let mut finite = true;
            for v in vertices.iter().take(n) {
                for k in 0..3 {
                    if !v[k].is_finite() {
                        finite = false;
                    }
                    sum[k] += v[k];
                }
            }
            let center = if n > 0 && finite {
                [sum[0] / n as f32, sum[1] / n as f32, sum[2] / n as f32]
            } else {
                [0.0; 3]
            };
            let mut radius = 0.0f32;
            if finite {
                for v in vertices.iter().take(n) {
                    let d = [v[0] - center[0], v[1] - center[1], v[2] - center[2]];
                    radius = radius.max((d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt());
                }
            }
            out.push(LevelPortal {
                sector_front,
                sector_back,
                vertices,
                vertex_count,
                center,
                radius,
            });
        }
        (out, warnings)
    }
}

/// One visual of `fsL_VISUALS` (an OGF chunk stream that references shared
/// VB/IB through `OGF_GCONTAINER`).
#[derive(Debug, Clone)]
pub struct LevelVisual {
    pub vtype: u8,
    pub shader_id: u16,
    pub vertex_count: u32,
    pub index_count: u32,
    pub container: Option<OgfGeomContainer>,
    pub swi_count: usize,
    /// Parsed OGF (kept for textures / bbox / fastpath).
    pub ogf: OgfFile,
}
impl LevelVisual {
    pub fn type_name(&self) -> &'static str {
        mt_type_name(self.vtype)
    }

    /// Active (drawable) index range of this visual inside the index buffer
    /// its container references: `(index_base, index_count)` relative to the
    /// referenced IB.
    ///
    /// `MT_PROGRESSIVE` visuals (`vtype == 2`) store every LOD level of the
    /// geometry stacked inside their container range as slide windows
    /// (`OGF_SWIDATA` / [`crate::ogf::FSlideWindow`]); X-Ray draws only one
    /// window per visual (`FProgressive::Render` uses `iBase + SW.offset`,
    /// `SW.num_tris * 3`). The full container range of such a visual
    /// therefore repeats the same surfaces many times (z-fighting and
    /// massive overdraw if drawn whole). This returns the nearest /
    /// highest-detail window (`sw[0]`, X-Ray `LOD = 1`) when the visual has
    /// slide-window data and the window fits the container; otherwise the
    /// full container range.
    pub fn active_index_range(&self) -> Option<(u32, u32)> {
        let c = self.container?;
        if self.vtype == mt_type::MT_PROGRESSIVE {
            if let Some(sw) = self
                .ogf
                .swi
                .as_ref()
                .and_then(|s| s.sw.first())
            {
                let count = sw.num_tris as u64 * 3;
                if sw.num_tris > 0
                    && sw.offset as u64 + count <= c.index.count as u64
                    && (sw.num_verts as u32) <= c.vertex.count
                {
                    if let Some(base) = c.index.base.checked_add(sw.offset) {
                        return Some((base, count as u32));
                    }
                    return None;
                }
            }
        }
        Some((c.index.base, c.index.count))
    }

    /// Slide window of a `MT_TREE_PM` visual: the SWI item its
    /// `OGF_SWICONTAINER` chunk references in `level.geom`'s `fsL_SWIS`
    /// table (`FTreeVisual_PM::Load` → `getSWI(id)`, `Render` →
    /// `sw[lod]`). Returns the nearest (highest-detail) window `sw[0]` when
    /// it fits the container's index/vertex range.
    pub fn tree_swi_window(&self, geom: &LevelGeom) -> Option<crate::ogf::FSlideWindow> {
        if self.vtype != mt_type::MT_TREE_PM {
            return None;
        }
        let c = self.container?;
        let swi = geom.swis.get(self.ogf.swicontainer? as usize)?;
        let sw = *swi.sw.first()?;
        let count = sw.num_tris as u64 * 3;
        if sw.num_tris == 0
            || sw.offset as u64 + count > c.index.count as u64
            || sw.num_verts as u32 > c.vertex.count
        {
            return None;
        }
        Some(sw)
    }

    /// Active index range inside `geom`'s index buffers: like
    /// [`LevelVisual::active_index_range`], and additionally trims
    /// `MT_TREE_PM` visuals to their nearest slide window from `level.geom`
    /// (`OGF_SWICONTAINER` → `swis[id].sw[0]`). Without usable SWI data the
    /// full container range is returned.
    pub fn active_index_range_in(&self, geom: &LevelGeom) -> Option<(u32, u32)> {
        if let Some(sw) = self.tree_swi_window(geom) {
            let base = self.container?.index.base.checked_add(sw.offset)?;
            return Some((base, sw.num_tris as u32 * 3));
        }
        self.active_index_range()
    }
}

/// Whether a texture name from a shader texture list is a lightmap entry
/// (`lmap#<sector>_<n>`; the old single-lmap `lmap#` also matches).
pub fn is_lightmap_name(name: &str) -> bool {
    name.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("lmap#"))
}

/// One entry of the `fsL_SHADERS` table (`CRender::level_Load`).
///
/// The chunk stores one Z-string per entry: `"<shader>/<texture>[,<texture>...]"`
/// where `<shader>` is the blender/engine shader name (`default`,
/// `def_shaders\def_vertex`, ...) and the texture list holds the base texture
/// followed by the lightmaps (`lmap#<sector>_<n>`) and other extra slots.
/// Entry `0` is the reserved empty string (`Shaders[0]` is never created).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LevelShader {
    /// Position in the table; visuals reference it through `ogf_header.shader_id`.
    pub id: u16,
    /// Raw entry string as stored (empty for the reserved entry 0).
    pub raw: String,
    /// Engine shader / blender name (left of the first `/`).
    pub name: String,
    /// First texture of the list (the base diffuse texture), without extension.
    pub texture: String,
    /// Full texture list as written (base texture first).
    pub textures: Vec<String>,
    /// Lightmap entries (`lmap#*`) of the list, in order.
    pub lightmaps: Vec<String>,
}

impl LevelShader {
    /// Parse one raw table string (without the trailing NUL).
    pub fn parse(id: u16, raw: &str) -> Self {
        let raw = raw.trim_end_matches('\0');
        let (name, tlist) = match raw.find('/') {
            Some(pos) => (&raw[..pos], &raw[pos + 1..]),
            None => (raw, ""),
        };
        let textures: Vec<String> = tlist
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_owned())
            .collect();
        let texture = textures.first().cloned().unwrap_or_default();
        let lightmaps = textures
            .iter()
            .filter(|t| is_lightmap_name(t))
            .cloned()
            .collect();
        Self {
            id,
            raw: raw.to_owned(),
            name: name.trim().to_owned(),
            texture,
            textures,
            lightmaps,
        }
    }

    /// Whether this is the reserved empty entry (no shader).
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// Extra (non-base, non-lightmap) texture slots, e.g. detail maps.
    pub fn extra_textures(&self) -> Vec<&str> {
        self.textures
            .iter()
            .skip(1)
            .filter(|t| !is_lightmap_name(t))
            .map(|t| t.as_str())
            .collect()
    }
}

/// Shared VB/IB slice (`OGF_GCONTAINER`) of one visual inside a material group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterialRange {
    /// Index into `LevelFile::visuals`.
    pub visual: usize,
    /// Container slice in `level.geom` (`vertex`/`index` ids, base and count).
    pub container: OgfGeomContainer,
}

/// All visuals that share one `shader_id`, with the totals a renderer batches by.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MaterialGroup {
    /// `ogf_header.shader_id` shared by the visuals of this group.
    pub shader_id: u16,
    /// Table entry (`level.shader(shader_id)`); `None` for the reserved entry 0
    /// and for out-of-range ids.
    pub shader: Option<LevelShader>,
    /// Shader name copied out of `shader` (`""` when unknown).
    pub shader_name: String,
    /// Base texture name copied out of `shader` (`""` when unknown).
    pub texture: String,
    /// Indices into `LevelFile::visuals`.
    pub visuals: Vec<usize>,
    /// Sum of `visual.vertex_count` over the group.
    pub vertex_count: u64,
    /// Sum of `visual.index_count` over the group.
    pub index_count: u64,
    /// Shared-buffer slices of the visuals that have a `GCONTAINER`.
    pub ranges: Vec<MaterialRange>,
}

impl MaterialGroup {
    pub fn visual_count(&self) -> usize {
        self.visuals.len()
    }

    /// Triangles drawn by the group (`index_count / 3`).
    pub fn triangle_count(&self) -> u64 {
        self.index_count / 3
    }

    /// Whether the group resolved to a table entry (not the reserved id 0).
    pub fn has_shader(&self) -> bool {
        self.shader.is_some()
    }
}

/// Parsed `level` file.
#[derive(Debug, Clone, Default)]
pub struct LevelFile {
    pub header: Option<(u16, u16)>,
    pub chunks: Vec<ChunkInfo>,
    pub shader_count: u32,
    /// Shader entries as written: `"name/params"`.
    pub shaders: Vec<String>,
    /// Parsed shader table: one entry per stored string, `id` == index (so
    /// `shader_entries[id]` matches `ogf_header.shader_id`); reserved entry 0 included.
    pub shader_entries: Vec<LevelShader>,
    pub visuals: Vec<LevelVisual>,
    pub sectors: Vec<LevelSector>,
    /// Parsed `fsL_PORTALS` records (`CPortal::level_portal_data_t`).
    pub portals: Vec<LevelPortal>,
    pub portals_len: Option<usize>,
    pub light_dynamic_len: Option<usize>,
    pub glows_len: Option<usize>,
    pub warnings: Vec<String>,
}

impl LevelFile {
    /// Parse the `level` file. Visuals are parsed as OGF streams with depth 0.
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let _z = gwe_profiler::zone!("assets/parse/level");
        let (chunks, tail_err) = read_chunks_lenient(data);
        let mut out = LevelFile {
            chunks: chunks.clone(),
            ..Default::default()
        };
        if let Some(e) = tail_err {
            out.warnings.push(format!("chunk stream: {e}"));
        }
        for ch in &chunks {
            if ch.compressed {
                out.warnings.push(format!("chunk 0x{:X} is compressed (skipped)", ch.id));
                continue;
            }
            let payload = &data[ch.offset..ch.end()];
            match ch.id {
                level_chunk::FS_L_HEADER => {
                    if payload.len() >= 4 {
                        out.header = Some((
                            u16::from_le_bytes([payload[0], payload[1]]),
                            u16::from_le_bytes([payload[2], payload[3]]),
                        ));
                    }
                }
                level_chunk::FS_L_SHADERS => {
                    let mut cur = Cursor::new(payload);
                    let count = cur.u32()?;
                    out.shader_count = count;
                    let mut i = 0u32;
                    while i < count && !cur.is_empty() {
                        match cur.string_z() {
                            Ok(s) => out.shaders.push(s),
                            Err(_) => {
                                out.warnings.push(format!("shaders: string {i} truncated"));
                                break;
                            }
                        }
                        i += 1;
                    }
                    let entries: Vec<LevelShader> = out
                        .shaders
                        .iter()
                        .enumerate()
                        .map(|(n, raw)| LevelShader::parse(u16::try_from(n).unwrap_or(u16::MAX), raw))
                        .collect();
                    out.shader_entries = entries;
                }
                level_chunk::FS_L_VISUALS => {
                    let (vis_chunks, vis_tail) = read_chunks_lenient(payload);
                    if let Some(e) = vis_tail {
                        out.warnings.push(format!("visuals stream: {e}"));
                    }
                    for vc in &vis_chunks {
                        if vc.compressed {
                            out.warnings.push(format!("visual chunk 0x{:X} compressed (skipped)", vc.id));
                            continue;
                        }
                        let vp = &payload[vc.offset..vc.end()];
                        match OgfFile::parse_depth(vp, 0, 1) {
                            Ok(ogf) => {
                                let mut swi_count = ogf.swi.as_ref().map(|s| s.sw.len()).unwrap_or(0);
                                if swi_count == 0 {
                                    if let Some(fp) = &ogf.fastpath {
                                        swi_count = fp.swi.as_ref().map(|s| s.sw.len()).unwrap_or(0);
                                    }
                                }
                                out.visuals.push(LevelVisual {
                                    vtype: ogf.header.vtype,
                                    shader_id: ogf.header.shader_id,
                                    vertex_count: ogf.vertex_count(),
                                    index_count: ogf.index_count(),
                                    container: ogf.container,
                                    swi_count,
                                    ogf,
                                });
                            }
                            Err(e) => out.warnings.push(format!("visual {}: {e}", vc.id)),
                        }
                    }
                }
                level_chunk::FS_L_SECTORS => {
                    let (sec_chunks, sec_tail) = read_chunks_lenient(payload);
                    if let Some(e) = sec_tail {
                        out.warnings.push(format!("sectors stream: {e}"));
                    }
                    for sc in &sec_chunks {
                        if sc.compressed {
                            continue;
                        }
                        let sp = &payload[sc.offset..sc.end()];
                        let (sub, _) = read_chunks_lenient(sp);
                        let mut sector = LevelSector::default();
                        for s in &sub {
                            if s.compressed {
                                continue;
                            }
                            let d = &sp[s.offset..s.end()];
                            match s.id {
                                sector_chunk::FS_P_PORTALS => {
                                    let n = d.len() / 2;
                                    sector.portal_ids.reserve(n);
                                    for k in 0..n {
                                        sector
                                            .portal_ids
                                            .push(u16::from_le_bytes([d[k * 2], d[k * 2 + 1]]));
                                    }
                                }
                                sector_chunk::FS_P_ROOT => {
                                    if d.len() >= 4 {
                                        sector.root_id = u32::from_le_bytes(d[..4].try_into().unwrap());
                                    }
                                }
                                _ => {}
                            }
                        }
                        out.sectors.push(sector);
                    }
                }
                level_chunk::FS_L_PORTALS => {
                    out.portals_len = Some(payload.len());
                    let (portals, warn) = LevelPortal::parse_chunk(payload);
                    out.portals = portals;
                    out.warnings.extend(warn);
                }
                level_chunk::FS_L_LIGHT_DYNAMIC => out.light_dynamic_len = Some(payload.len()),
                level_chunk::FS_L_GLOWS => out.glows_len = Some(payload.len()),
                _ => {}
            }
        }
        Ok(out)
    }

    /// Total vertices of all visuals.
    pub fn total_vertices(&self) -> u64 {
        self.visuals.iter().map(|v| v.vertex_count as u64).sum()
    }

    /// Total indices of all visuals.
    pub fn total_indices(&self) -> u64 {
        self.visuals.iter().map(|v| v.index_count as u64).sum()
    }

    /// Bounds of every visual (world AABB + sphere, sector, material batch),
    /// computed from the OGF header boxes — index == `LevelFile::visuals`
    /// index. See [`crate::bounds`] for the sector hierarchy and culling.
    pub fn visual_bounds(&self) -> Vec<crate::bounds::VisualBounds> {
        crate::bounds::compute_visual_bounds(self)
    }

    /// Full bounds bundle: per-visual records, per-sector boxes and the
    /// aggregate numbers of the level (see [`crate::bounds::LevelBounds`]).
    pub fn bounds(&self) -> crate::bounds::LevelBounds {
        crate::bounds::LevelBounds::compute(self)
    }

    /// Shader table entry by `shader_id` (`ogf_header.shader_id`).
    /// Returns `None` for out-of-range ids and for the reserved empty entry 0.
    pub fn shader(&self, id: u16) -> Option<&LevelShader> {
        self.shader_entries.get(id as usize).filter(|s| !s.is_empty())
    }

    /// Number of non-empty shader table entries (the reserved id 0 excluded).
    pub fn valid_shader_count(&self) -> usize {
        self.shader_entries.iter().filter(|s| !s.is_empty()).count()
    }

    /// Visuals grouped by `shader_id`, largest index count first (ties: vertex
    /// count, then shader id) — deterministic, ready for per-material batching.
    ///
    /// Visuals whose `shader_id` is the reserved entry 0 or out of range are
    /// grouped under that id with `shader == None` (normally the `MT_HIERRARHY`
    /// root visuals, which draw no geometry of their own).
    pub fn material_groups(&self) -> Vec<MaterialGroup> {
        let mut index: BTreeMap<u16, usize> = BTreeMap::new();
        let mut groups: Vec<MaterialGroup> = Vec::new();
        for (vi, v) in self.visuals.iter().enumerate() {
            let gi = *index.entry(v.shader_id).or_insert_with(|| {
                let shader = self.shader(v.shader_id).cloned();
                let shader_name = shader.as_ref().map(|s| s.name.clone()).unwrap_or_default();
                let texture = shader.as_ref().map(|s| s.texture.clone()).unwrap_or_default();
                groups.push(MaterialGroup {
                    shader_id: v.shader_id,
                    shader,
                    shader_name,
                    texture,
                    visuals: Vec::new(),
                    vertex_count: 0,
                    index_count: 0,
                    ranges: Vec::new(),
                });
                groups.len() - 1
            });
            let g = &mut groups[gi];
            g.visuals.push(vi);
            g.vertex_count += v.vertex_count as u64;
            g.index_count += v.index_count as u64;
            if let Some(container) = v.container {
                g.ranges.push(MaterialRange { visual: vi, container });
            }
        }
        groups.sort_by(|a, b| {
            b.index_count
                .cmp(&a.index_count)
                .then(b.vertex_count.cmp(&a.vertex_count))
                .then(a.shader_id.cmp(&b.shader_id))
        });
        groups
    }
}

// ---------------------------------------------------------------------------
// level.cform
// ---------------------------------------------------------------------------

/// One collision triangle (`CDB::TRI`): 3 vertex indices + packed flags
/// (`material:14, suppress_shadows:1, suppress_wm:1, sector:16`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CformFace {
    pub v: [u32; 3],
    pub material: u16,
    pub suppress_shadows: bool,
    pub suppress_wm: bool,
    pub sector: u16,
}

/// Parsed `level.cform`: `hdrCFORM` + vertices + faces.
#[derive(Debug, Clone, Default)]
pub struct CformMesh {
    /// `hdrCFORM.version` (`CFORM_CURRENT_VERSION` = 4).
    pub version: u32,
    pub declared_verts: u32,
    pub declared_faces: u32,
    /// `aabb` = `[min.x, min.y, min.z, max.x, max.y, max.z]`.
    pub aabb: [f32; 6],
    pub vertices: Vec<[f32; 3]>,
    pub faces: Vec<CformFace>,
    /// Bytes after the geometry (CDB cache marker, if any).
    pub trailing_bytes: usize,
}

/// Size of `hdrCFORM` as stored (no padding: 4+4+4+24 = 36).
pub const HDR_CFORM_SIZE: usize = 36;

/// `hdrCFORM.version` values this reader accepts. Every GlobalWar level in
/// `D:\Games\GlobalWarRust\gamedata` (factory, labx8, fake_start) is v4
/// (`CFORM_CURRENT_VERSION`); an unknown version is rejected instead of being
/// guessed (plan 55 G3).
pub const CFORM_SUPPORTED_VERSIONS: &[u32] = &[4];

/// Hard cap of the memory one parsed cform may allocate: vertices (12 B each)
/// plus faces (16 B each). Checked with checked arithmetic before any
/// `Vec::with_capacity`.
pub const MAX_CFORM_MEMORY_BYTES: u64 = 512 * 1024 * 1024;

/// Bytes per stored vertex (`Fvector`, 3 x f32).
const CFORM_VERTEX_BYTES: u64 = 12;
/// Bytes per stored face (`CDB::TRI`, 3 x u32 + flags).
const CFORM_FACE_BYTES: u64 = 16;
/// How many offending entries an error message names.
const CFORM_ERROR_SAMPLES: usize = 4;

/// Checks that a `hdrCFORM` AABB is finite and ordered (`min <= max` on every
/// axis). A reversed or NaN box means the header is corrupt.
pub fn validate_cform_aabb(aabb: &[f32; 6]) -> XrayResult<()> {
    if aabb.iter().any(|v| !v.is_finite()) {
        return Err(XrayError::invalid(
            "hdrCFORM",
            format!("non-finite aabb {aabb:?}"),
        ));
    }
    for k in 0..3 {
        if aabb[k] > aabb[k + 3] {
            return Err(XrayError::invalid(
                "hdrCFORM",
                format!(
                    "aabb min {} > max {} on axis {k}",
                    aabb[k],
                    aabb[k + 3]
                ),
            ));
        }
    }
    Ok(())
}

impl CformMesh {
    /// Parses `level.cform`. Rejects with a structured error (and without
    /// allocating): unsupported versions, non-finite or reversed AABB,
    /// declared geometry above [`MAX_CFORM_MEMORY_BYTES`], truncated files,
    /// non-finite vertices and face indices outside the vertex array.
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let _z = gwe_profiler::zone!("assets/parse/cform");
        if data.len() < HDR_CFORM_SIZE {
            return Err(XrayError::truncated("hdrCFORM", HDR_CFORM_SIZE, data.len()));
        }
        let mut cur = Cursor::new(data);
        let version = cur.u32()?;
        if !CFORM_SUPPORTED_VERSIONS.contains(&version) {
            return Err(XrayError::invalid(
                "hdrCFORM",
                format!(
                    "unsupported version {version} (supported: {CFORM_SUPPORTED_VERSIONS:?})"
                ),
            ));
        }
        let declared_verts = cur.u32()?;
        let declared_faces = cur.u32()?;
        let mut aabb = [0f32; 6];
        for f in &mut aabb {
            *f = cur.f32()?;
        }
        validate_cform_aabb(&aabb)?;
        // Declared sizes: checked arithmetic and the memory cap before any
        // allocation, so a corrupt header cannot request a huge buffer.
        let vbytes = u64::from(declared_verts)
            .checked_mul(CFORM_VERTEX_BYTES)
            .ok_or_else(|| XrayError::invalid("hdrCFORM", "vertex byte size overflow"))?;
        let fbytes = u64::from(declared_faces)
            .checked_mul(CFORM_FACE_BYTES)
            .ok_or_else(|| XrayError::invalid("hdrCFORM", "face byte size overflow"))?;
        let total = vbytes
            .checked_add(fbytes)
            .ok_or_else(|| XrayError::invalid("hdrCFORM", "declared size overflow"))?;
        if total > MAX_CFORM_MEMORY_BYTES {
            return Err(XrayError::invalid(
                "hdrCFORM",
                format!(
                    "declared geometry needs {total} bytes ({declared_verts} verts, {declared_faces} faces), cap is {MAX_CFORM_MEMORY_BYTES}"
                ),
            ));
        }
        let vbytes = usize::try_from(vbytes)
            .map_err(|_| XrayError::invalid("hdrCFORM", "vertex byte size exceeds usize"))?;
        let fbytes = usize::try_from(fbytes)
            .map_err(|_| XrayError::invalid("hdrCFORM", "face byte size exceeds usize"))?;
        if cur.remaining() < vbytes {
            return Err(XrayError::truncated("cform vertices", vbytes, cur.remaining()));
        }
        let vraw = cur.read_bytes(vbytes)?;
        let mut vertices = Vec::with_capacity(declared_verts as usize);
        let mut bad_verts = 0usize;
        let mut bad_vert_samples: Vec<u32> = Vec::new();
        for (i, chunk) in vraw.chunks_exact(12).enumerate() {
            let v = [
                f32::from_le_bytes(chunk[0..4].try_into().unwrap()),
                f32::from_le_bytes(chunk[4..8].try_into().unwrap()),
                f32::from_le_bytes(chunk[8..12].try_into().unwrap()),
            ];
            if !(v[0].is_finite() && v[1].is_finite() && v[2].is_finite()) {
                bad_verts += 1;
                if bad_vert_samples.len() < CFORM_ERROR_SAMPLES {
                    bad_vert_samples.push(i as u32);
                }
            }
            vertices.push(v);
        }
        if bad_verts > 0 {
            return Err(XrayError::invalid(
                "cform vertices",
                format!(
                    "{bad_verts} non-finite vertex/vertices (first indices: {bad_vert_samples:?})"
                ),
            ));
        }
        if cur.remaining() < fbytes {
            return Err(XrayError::truncated("cform faces", fbytes, cur.remaining()));
        }
        let fraw = cur.read_bytes(fbytes)?;
        let mut faces = Vec::with_capacity(declared_faces as usize);
        let mut bad_faces = 0usize;
        let mut bad_face_samples: Vec<u32> = Vec::new();
        let nverts = vertices.len();
        for (i, chunk) in fraw.chunks_exact(16).enumerate() {
            let v0 = u32::from_le_bytes(chunk[0..4].try_into().unwrap());
            let v1 = u32::from_le_bytes(chunk[4..8].try_into().unwrap());
            let v2 = u32::from_le_bytes(chunk[8..12].try_into().unwrap());
            let dummy = u32::from_le_bytes(chunk[12..16].try_into().unwrap());
            if v0 as usize >= nverts || v1 as usize >= nverts || v2 as usize >= nverts {
                bad_faces += 1;
                if bad_face_samples.len() < CFORM_ERROR_SAMPLES {
                    bad_face_samples.push(i as u32);
                }
            }
            faces.push(CformFace {
                v: [v0, v1, v2],
                material: (dummy & 0x3fff) as u16,
                suppress_shadows: (dummy >> 14) & 1 != 0,
                suppress_wm: (dummy >> 15) & 1 != 0,
                sector: (dummy >> 16) as u16,
            });
        }
        if bad_faces > 0 {
            return Err(XrayError::invalid(
                "cform faces",
                format!(
                    "{bad_faces} face(s) reference vertices outside 0..{nverts} (first face indices: {bad_face_samples:?})"
                ),
            ));
        }
        let trailing_bytes = cur.remaining();
        Ok(Self {
            version,
            declared_verts,
            declared_faces,
            aabb,
            vertices,
            faces,
            trailing_bytes,
        })
    }
}

// ---------------------------------------------------------------------------
// level.ai (bonus: header only)
// ---------------------------------------------------------------------------

/// `hdrNODES` header of `level.ai` (`Common/LevelStructure.hpp`).
#[derive(Debug, Clone, Default)]
pub struct LevelAiHeader {
    pub version: u32,
    pub vertex_count: u32,
    pub cell_size: f32,
    pub cell_size_y: f32,
    pub aabb: [f32; 6],
    pub file_len: usize,
}

impl LevelAiHeader {
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        if data.len() < 40 {
            return Err(XrayError::truncated("hdrNODES", 40, data.len()));
        }
        let mut cur = Cursor::new(data);
        let version = cur.u32()?;
        let vertex_count = cur.u32()?;
        let cell_size = cur.f32()?;
        let cell_size_y = cur.f32()?;
        let mut aabb = [0f32; 6];
        for f in &mut aabb {
            *f = cur.f32()?;
        }
        Ok(Self {
            version,
            vertex_count,
            cell_size,
            cell_size_y,
            aabb,
            file_len: data.len(),
        })
    }
}

// ---------------------------------------------------------------------------
// level.game (bonus: chunk list + patrol paths)
// ---------------------------------------------------------------------------

/// Parsed `level.game` (patrol paths / rpoints).
#[derive(Debug, Clone, Default)]
pub struct LevelGame {
    pub chunks: Vec<ChunkInfo>,
    /// Patrol path names from `WAY_PATROLPATH_CHUNK` (chunk `0x1000`).
    pub patrol_paths: Vec<String>,
    /// `RPOINT_CHUNK` (chunk `0x2000`) payload length.
    pub rpoints_len: Option<usize>,
    pub warnings: Vec<String>,
}

impl LevelGame {
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let (chunks, tail_err) = read_chunks_lenient(data);
        let mut out = LevelGame {
            chunks: chunks.clone(),
            ..Default::default()
        };
        if let Some(e) = tail_err {
            out.warnings.push(format!("chunk stream: {e}"));
        }
        for ch in &chunks {
            if ch.compressed {
                continue;
            }
            let payload = &data[ch.offset..ch.end()];
            match ch.id {
                game_def::WAY_PATROLPATH_CHUNK => {
                    let (path_chunks, ptail) = read_chunks_lenient(payload);
                    if let Some(e) = ptail {
                        out.warnings.push(format!("patrol paths stream: {e}"));
                    }
                    for pc in &path_chunks {
                        if pc.compressed {
                            continue;
                        }
                        let pdata = &payload[pc.offset..pc.end()];
                        let (obj_chunks, _) = read_chunks_lenient(pdata);
                        for oc in &obj_chunks {
                            if oc.id == game_def::WAYOBJECT_CHUNK_NAME && !oc.compressed {
                                let name_bytes = &pdata[oc.offset..oc.end()];
                                let end = name_bytes
                                    .iter()
                                    .position(|&b| b == 0)
                                    .unwrap_or(name_bytes.len());
                                out.patrol_paths
                                    .push(crate::chunk::bytes_to_string(&name_bytes[..end]));
                            }
                        }
                    }
                }
                game_def::RPOINT_CHUNK => out.rpoints_len = Some(payload.len()),
                _ => {}
            }
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// level.spawn / all.spawn (bonus: chunk/entity summary)
// ---------------------------------------------------------------------------

/// Summary of a `.spawn` file (flat chunk list, one spawn entity per chunk).
#[derive(Debug, Clone, Default)]
pub struct SpawnSummary {
    /// Number of entity chunks (ids `0..n`).
    pub entity_count: usize,
    /// Sum of entity payload sizes.
    pub payload_bytes: u64,
    /// Payload size of the first entity, if any.
    pub first_entity_size: Option<usize>,
    /// Text of the first entity payload prefix (may include section names).
    pub first_entity_preview: String,
    pub warnings: Vec<String>,
}

impl SpawnSummary {
    /// Parse a whole `.spawn` buffer. For the 100+ MB `all.spawn` consider
    /// [`SpawnSummary::parse_prefix`] instead.
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let (chunks, tail_err) = read_chunks_lenient(data);
        let mut out = SpawnSummary {
            entity_count: chunks.len(),
            payload_bytes: chunks.iter().map(|c| c.size as u64).sum(),
            ..Default::default()
        };
        if let Some(e) = tail_err {
            out.warnings.push(format!("chunk stream: {e}"));
        }
        if let Some(c) = chunks.iter().find(|c| c.id == 0) {
            out.first_entity_size = Some(c.size);
            let p = &data[c.offset..c.end()];
            let n = p.len().min(64);
            out.first_entity_preview = p[..n]
                .iter()
                .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
                .collect();
        }
        Ok(out)
    }

    /// Parse a prefix of a large `.spawn` file (e.g. first 4 MB of `all.spawn`):
    /// counts only chunks fully inside the prefix.
    pub fn parse_prefix(prefix: &[u8]) -> Self {
        let mut out = SpawnSummary::default();
        let mut pos = 0usize;
        while pos + 8 <= prefix.len() {
            let id = u32::from_le_bytes(prefix[pos..pos + 4].try_into().unwrap());
            let size = u32::from_le_bytes(prefix[pos + 4..pos + 8].try_into().unwrap()) as usize;
            let data_off = pos + 8;
            if data_off + size > prefix.len() {
                out.warnings.push(format!(
                    "prefix ends inside chunk {id} (needs {size} bytes, prefix has {})",
                    prefix.len() - data_off
                ));
                break;
            }
            if out.first_entity_size.is_none() && id == 0 {
                out.first_entity_size = Some(size);
                let p = &prefix[data_off..data_off + size];
                let n = p.len().min(64);
                out.first_entity_preview = p[..n]
                    .iter()
                    .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
                    .collect();
            }
            out.entity_count += 1;
            out.payload_bytes += size as u64;
            pos = data_off + size;
        }
        out
    }
}

/// `all.spawn` header: chunk 0 holds a `CALifeSpawnHeader`
/// (`alife_spawn_registry_header.cpp`): `u32 version`, `guid[16]`,
/// `graph_guid[16]`, `u32 object_count`, `u32 level_count`.
#[derive(Debug, Clone, Default)]
pub struct AllSpawnHeader {
    pub version: Option<u32>,
    pub object_count: Option<u32>,
    pub level_count: Option<u32>,
    pub guid: [u8; 16],
    pub graph_guid: [u8; 16],
    pub chunks_seen_in_prefix: usize,
}

impl AllSpawnHeader {
    /// Parse the beginning of `all.spawn`: top-level chunks are `1` (data?)…
    /// The header chunk (id 0) is parsed when present.
    pub fn parse_prefix(prefix: &[u8]) -> Self {
        let mut out = AllSpawnHeader::default();
        let (chunks, _) = read_chunks_lenient(prefix);
        out.chunks_seen_in_prefix = chunks.len();
        if let Some(c0) = chunks.iter().find(|c| c.id == 0) {
            let p = &prefix[c0.offset..c0.end()];
            if p.len() >= 4 {
                out.version = Some(u32::from_le_bytes(p[0..4].try_into().unwrap()));
            }
            if p.len() >= 40 {
                out.guid.copy_from_slice(&p[4..20]);
                out.graph_guid.copy_from_slice(&p[20..36]);
                out.object_count = Some(u32::from_le_bytes(p[36..40].try_into().unwrap()));
            }
            if p.len() >= 44 {
                out.level_count = Some(u32::from_le_bytes(p[40..44].try_into().unwrap()));
            }
        }
        out
    }
}

#[cfg(test)]
mod active_range_tests {
    use super::*;
    use crate::ogf::{mt_type, FSlideWindow, FSlideWindowItem, OgfBufferRef, OgfFile, OgfGeomContainer};

    fn visual(vtype: u8, sw: Option<Vec<FSlideWindow>>) -> LevelVisual {
        LevelVisual {
            vtype,
            shader_id: 1,
            vertex_count: 100,
            index_count: 300,
            container: Some(OgfGeomContainer {
                vertex: OgfBufferRef {
                    id: 0,
                    base: 10,
                    count: 40,
                },
                index: OgfBufferRef {
                    id: 0,
                    base: 1000,
                    count: 400,
                },
            }),
            swi_count: sw.as_ref().map_or(0, |s| s.len()),
            ogf: OgfFile {
                swi: sw.map(|sw| FSlideWindowItem {
                    reserved: [0; 4],
                    sw,
                }),
                ..Default::default()
            },
        }
    }

    #[test]
    fn progressive_uses_nearest_lod_window() {
        // Full container 300 indices = all 4 LOD windows stacked; window 0 is
        // the highest detail one at offset 204 (51 tris = 153 indices).
        let sw = vec![
            FSlideWindow {
                offset: 204,
                num_tris: 51,
                num_verts: 40,
            },
            FSlideWindow {
                offset: 0,
                num_tris: 20,
                num_verts: 22,
            },
        ];
        let v = visual(mt_type::MT_PROGRESSIVE, Some(sw));
        assert_eq!(v.active_index_range(), Some((1000 + 204, 153)));
    }

    #[test]
    fn non_progressive_keeps_full_container() {
        let sw = vec![FSlideWindow {
            offset: 0,
            num_tris: 10,
            num_verts: 8,
        }];
        for vtype in [mt_type::MT_NORMAL, mt_type::MT_HIERRARHY] {
            let v = visual(vtype, Some(sw.clone()));
            assert_eq!(v.active_index_range(), Some((1000, 400)));
        }
        // Progressive without slide windows also keeps the full container.
        let v = visual(mt_type::MT_PROGRESSIVE, None);
        assert_eq!(v.active_index_range(), Some((1000, 400)));
    }

    #[test]
    fn progressive_bad_window_falls_back_and_no_container_is_none() {
        // Window does not fit the container range -> full container.
        let sw = vec![FSlideWindow {
            offset: 380,
            num_tris: 30,
            num_verts: 40,
        }];
        let v = visual(mt_type::MT_PROGRESSIVE, Some(sw));
        assert_eq!(v.active_index_range(), Some((1000, 400)));
        // Window needs more vertices than the container slice has -> fallback.
        let sw = vec![FSlideWindow {
            offset: 0,
            num_tris: 10,
            num_verts: 41,
        }];
        let v = visual(mt_type::MT_PROGRESSIVE, Some(sw));
        assert_eq!(v.active_index_range(), Some((1000, 400)));
        // No geometry container -> no range.
        let mut v = visual(mt_type::MT_PROGRESSIVE, None);
        v.container = None;
        assert_eq!(v.active_index_range(), None);
    }

    #[test]
    fn tree_pm_uses_the_geom_swi_window() {
        // `MT_TREE_PM` keeps its slide windows in `level.geom`'s `fsL_SWIS`
        // table: `OGF_SWICONTAINER` selects the item, `sw[0]` is the nearest
        // (highest-detail) window.
        let mut v = visual(mt_type::MT_TREE_PM, None);
        v.ogf.swicontainer = Some(1);
        let geom = LevelGeom {
            swis: vec![
                FSlideWindowItem {
                    reserved: [0; 4],
                    sw: vec![FSlideWindow {
                        offset: 0,
                        num_tris: 10,
                        num_verts: 12,
                    }],
                },
                FSlideWindowItem {
                    reserved: [0; 4],
                    sw: vec![
                        FSlideWindow {
                            offset: 60,
                            num_tris: 20,
                            num_verts: 30,
                        },
                        FSlideWindow {
                            offset: 0,
                            num_tris: 40,
                            num_verts: 40,
                        },
                    ],
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            v.tree_swi_window(&geom),
            Some(FSlideWindow {
                offset: 60,
                num_tris: 20,
                num_verts: 30,
            })
        );
        assert_eq!(v.active_index_range_in(&geom), Some((1000 + 60, 60)));
        // Another SWI item (id 0) selects its own window.
        v.ogf.swicontainer = Some(0);
        assert_eq!(v.active_index_range_in(&geom), Some((1000, 30)));
        // Non-TREE_PM visuals never use the geom SWI.
        let mut st = visual(mt_type::MT_TREE_ST, None);
        st.ogf.swicontainer = Some(1);
        assert_eq!(st.tree_swi_window(&geom), None);
        assert_eq!(st.active_index_range_in(&geom), Some((1000, 400)));
        // Out-of-range SWI id or a window that does not fit the container
        // falls back to the full container range.
        v.ogf.swicontainer = Some(9);
        assert_eq!(v.tree_swi_window(&geom), None);
        assert_eq!(v.active_index_range_in(&geom), Some((1000, 400)));
        v.ogf.swicontainer = None;
        assert_eq!(v.active_index_range_in(&geom), Some((1000, 400)));
        let bad = LevelGeom {
            swis: vec![FSlideWindowItem {
                reserved: [0; 4],
                sw: vec![FSlideWindow {
                    offset: 390,
                    num_tris: 30,
                    num_verts: 40,
                }],
            }],
            ..Default::default()
        };
        v.ogf.swicontainer = Some(0);
        assert_eq!(v.tree_swi_window(&bad), None);
        assert_eq!(v.active_index_range_in(&bad), Some((1000, 400)));
    }
}

/// Plan 55 G3: `level.cform` loader hardening. Synthetic corrupt headers are
/// rejected with a structured error before any allocation.
#[cfg(test)]
mod cform_parse_tests {
    use super::*;

    fn build(version: u32, verts: &[[f32; 3]], faces: &[[u32; 4]], aabb: [f32; 6]) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&version.to_le_bytes());
        d.extend_from_slice(&(verts.len() as u32).to_le_bytes());
        d.extend_from_slice(&(faces.len() as u32).to_le_bytes());
        for f in aabb {
            d.extend_from_slice(&f.to_le_bytes());
        }
        for v in verts {
            for f in *v {
                d.extend_from_slice(&f.to_le_bytes());
            }
        }
        for f in faces {
            for u in *f {
                d.extend_from_slice(&u.to_le_bytes());
            }
        }
        d
    }

    fn ok_mesh() -> Vec<u8> {
        build(
            4,
            &[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            &[[0, 1, 2, 0]],
            [0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
        )
    }

    #[test]
    fn valid_v4_mesh_parses() {
        let m = CformMesh::parse(&ok_mesh()).unwrap();
        assert_eq!(m.version, 4);
        assert_eq!(m.vertices.len(), 3);
        assert_eq!(m.faces.len(), 1);
        assert_eq!(m.trailing_bytes, 0);
    }

    #[test]
    fn truncated_header_and_payload_are_rejected() {
        let data = ok_mesh();
        // Shorter than hdrCFORM.
        let err = CformMesh::parse(&data[..HDR_CFORM_SIZE - 1]).unwrap_err();
        assert!(matches!(err, XrayError::Truncated { .. }), "{err}");
        // Header only: declared vertices are missing.
        let err = CformMesh::parse(&data[..HDR_CFORM_SIZE]).unwrap_err();
        assert!(
            matches!(err, XrayError::Truncated { context: "cform vertices", .. }),
            "{err}"
        );
        // Vertices without the face array.
        let err = CformMesh::parse(&data[..HDR_CFORM_SIZE + 36]).unwrap_err();
        assert!(
            matches!(err, XrayError::Truncated { context: "cform faces", .. }),
            "{err}"
        );
    }

    #[test]
    fn unknown_version_is_rejected() {
        for version in [0u32, 1, 3, 5, 99] {
            let data = build(
                version,
                &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
                &[[0, 1, 2, 0]],
                [0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
            );
            let err = CformMesh::parse(&data).unwrap_err();
            let text = err.to_string();
            assert!(
                matches!(err, XrayError::Invalid { context: "hdrCFORM", .. })
                    && text.contains("unsupported version"),
                "version {version}: {text}"
            );
        }
    }

    #[test]
    fn non_finite_vertex_is_rejected() {
        let data = build(
            4,
            &[[0.0, 0.0, 0.0], [f32::NAN, 0.0, 0.0], [0.0, f32::INFINITY, 1.0]],
            &[[0, 1, 2, 0]],
            [0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
        );
        let err = CformMesh::parse(&data).unwrap_err();
        let text = err.to_string();
        assert!(
            matches!(err, XrayError::Invalid { context: "cform vertices", .. }),
            "{text}"
        );
        assert!(text.contains("2 non-finite"), "{text}");
        assert!(text.contains("[1, 2]"), "{text}");
    }

    #[test]
    fn bad_aabb_is_rejected() {
        // Reversed axis (min > max).
        let data = build(
            4,
            &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            &[[0, 1, 2, 0]],
            [5.0, 0.0, 0.0, 1.0, 1.0, 1.0],
        );
        let err = CformMesh::parse(&data).unwrap_err();
        assert!(matches!(err, XrayError::Invalid { context: "hdrCFORM", .. }), "{err}");
        assert!(err.to_string().contains("axis 0"), "{err}");
        // Non-finite box.
        let data = build(
            4,
            &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            &[[0, 1, 2, 0]],
            [0.0, 0.0, 0.0, f32::NAN, 1.0, 1.0],
        );
        let err = CformMesh::parse(&data).unwrap_err();
        assert!(err.to_string().contains("non-finite aabb"), "{err}");
        // A flat (zero-height) box is ordered and accepted.
        let data = build(
            4,
            &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            &[[0, 1, 2, 0]],
            [0.0, 0.0, 0.0, 1.0, 0.0, 1.0],
        );
        assert!(CformMesh::parse(&data).is_ok());
    }

    #[test]
    fn huge_declared_sizes_are_rejected_before_allocation() {
        // Header claims u32::MAX vertices and faces; the payload is empty.
        let mut data = Vec::new();
        data.extend_from_slice(&4u32.to_le_bytes());
        data.extend_from_slice(&u32::MAX.to_le_bytes());
        data.extend_from_slice(&u32::MAX.to_le_bytes());
        for f in [0.0f32; 6] {
            data.extend_from_slice(&f.to_le_bytes());
        }
        let err = CformMesh::parse(&data).unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, XrayError::Invalid { context: "hdrCFORM", .. }), "{text}");
        assert!(text.contains("cap is"), "{text}");
        // A single over-cap dimension (vertices only) is also rejected.
        let mut data = Vec::new();
        data.extend_from_slice(&4u32.to_le_bytes());
        data.extend_from_slice(&100_000_000u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        for f in [0.0f32; 6] {
            data.extend_from_slice(&f.to_le_bytes());
        }
        let err = CformMesh::parse(&data).unwrap_err();
        assert!(err.to_string().contains("cap is"), "{err}");
    }

    #[test]
    fn out_of_range_face_index_is_rejected() {
        let data = build(
            4,
            &[[0.0; 3], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
            &[[0, 1, 2, 0], [0, 1, 3, 0], [0, 1, 2, 0], [0, 2, 9, 0]],
            [0.0, 0.0, 0.0, 1.0, 1.0, 1.0],
        );
        let err = CformMesh::parse(&data).unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, XrayError::Invalid { context: "cform faces", .. }), "{text}");
        assert!(text.contains("2 face(s)"), "{text}");
        assert!(text.contains("[1, 3]"), "{text}");
    }
}


