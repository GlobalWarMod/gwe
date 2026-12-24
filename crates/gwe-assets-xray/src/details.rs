//! `level.details` reader: detail objects (grass / small decor) and the slot grid.
//!
//! References: `xrRender/DetailFormat.h`, `xrRender/DetailModel.cpp`,
//! `xrRender/DetailManager.cpp`, `xrRender/DetailManager_Decompress.cpp`.
//!
//! The file is a plain X-Ray chunk stream (`u32 id`, `u32 size`, payload) in
//! arbitrary order — the `factory` level keeps the header chunk at the very
//! end of the file:
//!
//! | Chunk | Id | Payload |
//! |---|---|---|
//! | header | 0 | `DetailHeader`, 24 B: `version`, `obj_count`, `offs_x`, `offs_z`, `size_x`, `size_z` |
//! | objects | 1 | `obj_count` sub-chunks; sub-chunk `i` is `CDetail::Load` of model `i` |
//! | slots | 2 | `size_x * size_z` × `DetailSlot` (16 B, bit-packed) |
//!
//! Grid: one slot covers a 2×2 m square, `DETAIL_SLOT_SIZE = 2.0`; slot
//! `(sx, sz)` starts at `((sx - offs_x) * 2, (sz - offs_z) * 2)`. X-Ray groups
//! 4×4 slots into one cache cell (`dm_cache1_count = 4`, 8×8 m).
//!
//! Slot decompression is a deterministic port of
//! `CDetailManager::cache_Decompress` (16×16 Bayer dither built by
//! `bwdithermap(2)`, bilinear palette alpha, one surviving sub-id per sample
//! point). The purpose is instance generation for GPU instancing; see
//! `plans/41-level-details.md`.
//!
//! Deviations from X-Ray (see the notes on [`decompress_slot`]):
//! * the per-slot MSVC LCG `CRandom(0x12071980 ^ (sx * sz))` and the global
//!   `::Random` wave roll are replaced by [`SplitMix64`] streams seeded per
//!   slot (same call order, same numeric ranges);
//! * there is no downward raycast against static geometry: `pos_y` is the
//!   slot's `y_base` (`D.vis.box.vMax.y` start / `y_base` fallback, error
//!   ≤0.2 m + 0.1 m quantization);
//! * `c_rgb` (R1 only) is decoded but ignored, like R2+ does.

use std::sync::OnceLock;

use crate::chunk::{read_chunks_lenient, ChunkInfo, Cursor};
use crate::error::XrayError;

/// Error type of the `level.details` reader (same [`XrayError`] as the other
/// format readers).
pub type DetailsError = XrayError;
/// Result alias for the `level.details` reader.
pub type DetailsResult<T> = Result<T, DetailsError>;

/// `DETAIL_VERSION` (`DetailFormat.h`).
pub const DETAIL_VERSION: u32 = 3;
/// Side of one slot in metres (`DETAIL_SLOT_SIZE`).
pub const DETAIL_SLOT_SIZE: f32 = 2.0;
/// Half a slot (`DETAIL_SLOT_SIZE_2`): slot min → slot centre.
pub const DETAIL_SLOT_SIZE_2: f32 = DETAIL_SLOT_SIZE * 0.5;
/// Slots per cache cell side (`dm_cache1_count`): 4×4 slots = 8×8 m.
pub const DETAIL_CELL_SLOTS: u32 = 4;
/// Cache cell size in metres (`DETAIL_CELL_SLOTS * DETAIL_SLOT_SIZE`).
pub const DETAIL_CELL_SIZE: f32 = DETAIL_SLOT_SIZE * 4.0;
/// Size of `DetailSlot` in bytes.
pub const DETAIL_SLOT_BYTES: usize = 16;
/// Size of `DetailHeader` in bytes.
pub const DETAIL_HEADER_BYTES: usize = 24;
/// Size of one `fvfVertexIn` (`Fvector P` + `u` + `v`) in bytes.
pub const DETAIL_VERTEX_BYTES: usize = 20;
/// Sub-details per slot (`dm_obj_in_slot`).
pub const DETAIL_OBJ_IN_SLOT: usize = 4;
/// `DetailSlot::ID_Empty`: an unused 6-bit model id.
pub const DETAIL_SLOT_ID_EMPTY: u8 = 0x3F;
/// `DO_NO_WAVING` model flag: the detail never sways in the wind.
pub const DO_NO_WAVING: u32 = 0x0001;
/// Top-level chunk id of `DetailHeader`.
pub const CHUNK_HEADER: u32 = 0;
/// Top-level chunk id of the detail models.
pub const CHUNK_OBJECTS: u32 = 1;
/// Top-level chunk id of the slot array.
pub const CHUNK_SLOTS: u32 = 2;
/// Default `r__detail_density`.
pub const DEFAULT_DETAIL_DENSITY: f32 = 0.6;
/// Default `r__detail_height` scale.
pub const DEFAULT_DETAIL_HEIGHT: f32 = 1.0;
/// Lower `r__detail_density` console bound (`xrRender_console.cpp`).
pub const MIN_DETAIL_DENSITY: f32 = 0.1;
/// Upper `r__detail_density` console bound (`xrRender_console.cpp`).
pub const MAX_DETAIL_DENSITY: f32 = 0.99;
/// Dither levels passed to `bwdithermap` (`DetailManager.cpp:41`).
pub const DETAIL_DITHER_LEVELS: i32 = 2;
/// Shader name of blended (alpha-tested grass) detail models.
pub const SHADER_BLEND: &str = "details\\blend";
/// Shader name of solid (`set`) detail models.
pub const SHADER_SET: &str = "details\\set";
/// Texture name shared by all factory detail models (level atlas `build_details.dds`).
pub const TEXTURE_ATLAS: &str = "build_details";

// ---------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------

/// `DetailHeader` chunk (24 bytes): grid origin and size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DetailsHeader {
    /// Always [`DETAIL_VERSION`] (3).
    pub version: u32,
    /// Number of `CDetail` models in the objects chunk.
    pub obj_count: u32,
    /// Slot column index of world `x = 0` (`slot_min_x = (sx - offs_x) * 2`).
    pub offs_x: i32,
    /// Slot row index of world `z = 0`.
    pub offs_z: i32,
    /// Grid columns (slots along X).
    pub size_x: u32,
    /// Grid rows (slots along Z).
    pub size_z: u32,
}

impl DetailsHeader {
    /// Parse the 24-byte `DetailHeader` payload.
    pub fn parse(bytes: &[u8]) -> DetailsResult<Self> {
        if bytes.len() < DETAIL_HEADER_BYTES {
            return Err(XrayError::truncated(
                "details header",
                DETAIL_HEADER_BYTES,
                bytes.len(),
            ));
        }
        let mut cur = Cursor::new(&bytes[..DETAIL_HEADER_BYTES]);
        Ok(Self {
            version: cur.u32()?,
            obj_count: cur.u32()?,
            offs_x: cur.i32()?,
            offs_z: cur.i32()?,
            size_x: cur.u32()?,
            size_z: cur.u32()?,
        })
    }

    /// `size_x * size_z` as `u64` (no overflow: both are `u32`).
    pub fn slot_count_u64(&self) -> u64 {
        self.size_x as u64 * self.size_z as u64
    }

    /// `size_x * size_z` slots (saturated to `usize::MAX` on 32-bit overflow).
    pub fn slot_count(&self) -> usize {
        usize::try_from(self.slot_count_u64()).unwrap_or(usize::MAX)
    }

    /// World X of the left edge of slot column `sx` (metres).
    pub fn slot_min_x(&self, sx: u32) -> f32 {
        (sx as i64 - self.offs_x as i64) as f32 * DETAIL_SLOT_SIZE
    }

    /// World Z of the left edge of slot row `sz` (metres).
    pub fn slot_min_z(&self, sz: u32) -> f32 {
        (sz as i64 - self.offs_z as i64) as f32 * DETAIL_SLOT_SIZE
    }

    /// World X of the centre of slot column `sx` (`fromSlotX` in `DetailFormat.h`).
    pub fn slot_center_x(&self, sx: u32) -> f32 {
        self.slot_min_x(sx) + DETAIL_SLOT_SIZE_2
    }

    /// World Z of the centre of slot row `sz` (`fromSlotZ` in `DetailFormat.h`).
    pub fn slot_center_z(&self, sz: u32) -> f32 {
        self.slot_min_z(sz) + DETAIL_SLOT_SIZE_2
    }

    /// Grid origin in metres: world X of slot column 0.
    pub fn origin_x(&self) -> f32 {
        self.slot_min_x(0)
    }

    /// Grid origin in metres: world Z of slot row 0.
    pub fn origin_z(&self) -> f32 {
        self.slot_min_z(0)
    }

    /// Grid extent along X in metres.
    pub fn size_x_m(&self) -> f32 {
        self.size_x as f32 * DETAIL_SLOT_SIZE
    }

    /// Grid extent along Z in metres.
    pub fn size_z_m(&self) -> f32 {
        self.size_z as f32 * DETAIL_SLOT_SIZE
    }

    /// World-space grid rectangle `[min_x, min_z, max_x, max_z]` in metres.
    pub fn grid_rect(&self) -> [f32; 4] {
        let x0 = self.origin_x();
        let z0 = self.origin_z();
        [x0, z0, x0 + self.size_x_m(), z0 + self.size_z_m()]
    }

    /// Linear slot index of `(sx, sz)` (`sz * size_x + sx`), if in bounds.
    pub fn slot_index(&self, sx: u32, sz: u32) -> Option<usize> {
        if sx >= self.size_x || sz >= self.size_z {
            return None;
        }
        (sz as usize)
            .checked_mul(self.size_x as usize)?
            .checked_add(sx as usize)
    }

    /// `(sx, sz)` of a linear slot index (`slot_x_z` in `DetailFormat.h`).
    pub fn slot_x_z(&self, idx: usize) -> Option<(u32, u32)> {
        if self.size_x == 0 || self.size_z == 0 {
            return None;
        }
        if (idx as u64) >= self.slot_count_u64() {
            return None;
        }
        let sz = idx / self.size_x as usize;
        let sx = idx % self.size_x as usize;
        Some((sx as u32, sz as u32))
    }

    /// Number of 4×4-slot cache cells along X.
    pub fn cell_count_x(&self) -> u32 {
        self.size_x.div_ceil(DETAIL_CELL_SLOTS)
    }

    /// Number of 4×4-slot cache cells along Z.
    pub fn cell_count_z(&self) -> u32 {
        self.size_z.div_ceil(DETAIL_CELL_SLOTS)
    }

    /// Cache cell `(cell_x, cell_z)` containing slot `(sx, sz)`.
    pub fn cell_of_slot(&self, sx: u32, sz: u32) -> (u32, u32) {
        (sx / DETAIL_CELL_SLOTS, sz / DETAIL_CELL_SLOTS)
    }

    /// World X of the left edge of cache cell `cell_x`.
    pub fn cell_origin_x(&self, cell_x: u32) -> f32 {
        self.slot_min_x(cell_x * DETAIL_CELL_SLOTS)
    }

    /// World Z of the left edge of cache cell `cell_z`.
    pub fn cell_origin_z(&self, cell_z: u32) -> f32 {
        self.slot_min_z(cell_z * DETAIL_CELL_SLOTS)
    }
}

/// Slots `(sx, sz)` of one 4×4-slot cache cell, clipped to the grid.
/// Row-major: `sz` outer, `sx` inner (same order as the slot array).
pub fn cell_slots(
    header: &DetailsHeader,
    cell_x: u32,
    cell_z: u32,
) -> impl Iterator<Item = (u32, u32)> {
    let sx0 = cell_x * DETAIL_CELL_SLOTS;
    let sz0 = cell_z * DETAIL_CELL_SLOTS;
    let sx1 = (sx0 + DETAIL_CELL_SLOTS).min(header.size_x);
    let sz1 = (sz0 + DETAIL_CELL_SLOTS).min(header.size_z);
    (sz0..sz1).flat_map(move |sz| (sx0..sx1).map(move |sx| (sx, sz)))
}

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

/// One `fvfVertexIn` vertex: world/local position + atlas UV (no normal).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DetailVertex {
    /// Local position in metres.
    pub pos: [f32; 3],
    /// Atlas texture coordinates (0..1).
    pub uv: [f32; 2],
}

/// One `CDetail` model from the objects chunk.
#[derive(Debug, Clone, PartialEq)]
pub struct DetailModel {
    /// Shader name: [`SHADER_BLEND`] or [`SHADER_SET`].
    pub shader: String,
    /// Texture name (always [`TEXTURE_ATLAS`] in the factory file).
    pub texture: String,
    /// Model flags; bit 0 is [`DO_NO_WAVING`].
    pub flags: u32,
    /// Minimum scale (`m_fMinScale`): instance scale uses `min_scale * 0.5`.
    pub min_scale: f32,
    /// Maximum scale (`m_fMaxScale`): instance scale uses `max_scale * 0.9`.
    pub max_scale: f32,
    /// Geometry vertices (4..44 in the factory file).
    pub vertices: Vec<DetailVertex>,
    /// Triangle-list indices into [`Self::vertices`].
    pub indices: Vec<u16>,
    /// Local bounding box minimum (`bv_bb.vMin`).
    pub bb_min: [f32; 3],
    /// Local bounding box maximum (`bv_bb.vMax`).
    pub bb_max: [f32; 3],
    /// Bounding sphere radius (`bv_sphere.R`, half the bbox diagonal) — used
    /// by X-Ray for the SSA discard distance.
    pub radius: f32,
}

impl DetailModel {
    /// `DO_NO_WAVING`: the model never sways in the wind.
    pub fn no_waving(&self) -> bool {
        self.flags & DO_NO_WAVING != 0
    }

    /// Number of triangles (`indices.len() / 3`).
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    /// Shader is `details\set` (solid).
    pub fn is_set(&self) -> bool {
        self.shader.eq_ignore_ascii_case(SHADER_SET)
    }

    /// Shader is `details\blend` (alpha-tested).
    pub fn is_blend(&self) -> bool {
        self.shader.eq_ignore_ascii_case(SHADER_BLEND)
    }
}

// ---------------------------------------------------------------------------
// Slots
// ---------------------------------------------------------------------------

/// One 16-byte `DetailSlot`: two 32-bit bitfield words + `DetailPalette[4]`.
///
/// Bit layout (little-endian, verified on the factory level):
/// `y_base : 12` (bits 0..11, `raw * 0.2 - 200` m), `y_height : 8` (bits
/// 12..19, `raw * 0.1` m), `id0..id3 : 6` each (bits 20..43, `0x3F` = empty),
/// `c_dir : 4` (bits 44..47), `c_hemi : 4` (bits 48..51), `c_rgb : 4.4.4`
/// (bits 52..63, R1 only), then `palette[4]` as `u16` words (bytes 8..15),
/// each holding four 4-bit alpha weights `a0..a3` (corner 0 at bits 0..3).
/// The palette alpha weights are placement density per sub-id, not LOD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DetailSlot {
    /// The four raw little-endian words as stored in the file.
    pub raw: [u32; 4],
    /// `y_base` raw 12-bit field (`0..4095`).
    pub y_base_raw: u16,
    /// `y_height` raw 8-bit field (`0..255`).
    pub y_height_raw: u8,
    /// Four 6-bit model indices; [`DETAIL_SLOT_ID_EMPTY`] (0x3F) = no detail.
    pub ids: [u8; 4],
    /// `c_dir` 4-bit sun shading (0..15).
    pub c_dir: u8,
    /// `c_hemi` 4-bit ambient shading (0..15).
    pub c_hemi: u8,
    /// R1-only `c_rgb` 4.4.4 bits (unused in R2+, zero in the factory file).
    pub c_rgb: [u8; 3],
    /// Raw `DetailPalette` words (4 × u16).
    pub palette: [u16; 4],
    /// Decoded palette alpha nibbles: `alpha[sub_id][corner]`, each 0..15.
    pub alpha: [[u8; 4]; 4],
}

impl DetailSlot {
    /// [`DETAIL_SLOT_ID_EMPTY`] alias (`DetailSlot::ID_Empty`).
    pub const ID_EMPTY: u8 = DETAIL_SLOT_ID_EMPTY;

    /// Decode a 16-byte slot.
    pub fn from_bytes(bytes: &[u8; DETAIL_SLOT_BYTES]) -> Self {
        let raw = [
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]),
            u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]),
        ];
        let [w0, w1, w2, w3] = raw;
        let y_base_raw = (w0 & 0xFFF) as u16;
        let y_height_raw = ((w0 >> 12) & 0xFF) as u8;
        let ids = [
            ((w0 >> 20) & 0x3F) as u8,
            ((w0 >> 26) & 0x3F) as u8,
            (w1 & 0x3F) as u8,
            ((w1 >> 6) & 0x3F) as u8,
        ];
        let c_dir = ((w1 >> 12) & 0xF) as u8;
        let c_hemi = ((w1 >> 16) & 0xF) as u8;
        let c_rgb = [
            ((w1 >> 20) & 0xF) as u8,
            ((w1 >> 24) & 0xF) as u8,
            ((w1 >> 28) & 0xF) as u8,
        ];
        let palette = [
            (w2 & 0xFFFF) as u16,
            (w2 >> 16) as u16,
            (w3 & 0xFFFF) as u16,
            (w3 >> 16) as u16,
        ];
        let mut alpha = [[0u8; 4]; 4];
        for (sub, pal) in palette.iter().enumerate() {
            for (corner, a) in alpha[sub].iter_mut().enumerate() {
                *a = ((pal >> (4 * corner)) & 0xF) as u8;
            }
        }
        Self {
            raw,
            y_base_raw,
            y_height_raw,
            ids,
            c_dir,
            c_hemi,
            c_rgb,
            palette,
            alpha,
        }
    }

    /// Parse a slot from the first 16 bytes of `bytes`.
    pub fn parse(bytes: &[u8]) -> DetailsResult<Self> {
        if bytes.len() < DETAIL_SLOT_BYTES {
            return Err(XrayError::truncated(
                "detail slot",
                DETAIL_SLOT_BYTES,
                bytes.len(),
            ));
        }
        let arr: [u8; DETAIL_SLOT_BYTES] = bytes[..DETAIL_SLOT_BYTES].try_into().unwrap();
        Ok(Self::from_bytes(&arr))
    }

    /// `is_empty(DetailSlot)`: all four model ids are [`DETAIL_SLOT_ID_EMPTY`].
    pub fn is_empty(&self) -> bool {
        self.ids.iter().all(|&id| id == DETAIL_SLOT_ID_EMPTY)
    }

    /// Slot base height in metres (`r_ybase() = y_base_raw * 0.2 - 200`).
    pub fn y_base(&self) -> f32 {
        self.y_base_raw as f32 * 0.2 - 200.0
    }

    /// Slot height in metres (`r_yheight() = y_height_raw * 0.1`).
    pub fn y_height(&self) -> f32 {
        self.y_height_raw as f32 * 0.1
    }

    /// Ambient (hemi) light `c_hemi / 15` in `[0, 1]`.
    pub fn hemi(&self) -> f32 {
        self.c_hemi as f32 / 15.0
    }

    /// Sun (directional) light `c_dir / 15` in `[0, 1]`.
    pub fn sun(&self) -> f32 {
        self.c_dir as f32 / 15.0
    }

    /// Number of sub-details with a model id (`!= 0x3F`).
    pub fn used_ids(&self) -> usize {
        self.ids
            .iter()
            .filter(|&&id| id != DETAIL_SLOT_ID_EMPTY)
            .count()
    }

    /// `(sub, model_id)` for every non-empty sub-detail, in `id0..id3` order.
    pub fn active_ids(&self) -> impl Iterator<Item = (usize, u8)> + '_ {
        self.ids
            .iter()
            .copied()
            .enumerate()
            .filter(|&(_, id)| id != DETAIL_SLOT_ID_EMPTY)
    }

    /// Model id of sub-detail `sub` (`0..4`), `None` when empty or out of range.
    pub fn model_id(&self, sub: usize) -> Option<u8> {
        self.ids
            .get(sub)
            .copied()
            .filter(|&id| id != DETAIL_SLOT_ID_EMPTY)
    }

    /// `is_empty(DetailPalette)`: all four corner weights are zero.
    pub fn alpha_is_zero(&self, sub: usize) -> bool {
        self.alpha
            .get(sub)
            .is_none_or(|a| a.iter().all(|&v| v == 0))
    }
}

// ---------------------------------------------------------------------------
// File
// ---------------------------------------------------------------------------

/// Parsed `level.details`.
#[derive(Debug, Clone, Default)]
pub struct DetailsFile {
    /// Grid header (chunk 0).
    pub header: DetailsHeader,
    /// Detail models (chunk 1), indexed by the 6-bit slot ids.
    pub models: Vec<DetailModel>,
    /// Slot grid (chunk 2), `sz * size_x + sx`.
    pub slots: Vec<DetailSlot>,
    /// Non-fatal warnings (unknown chunks, count mismatches, trailing bytes…).
    pub warnings: Vec<String>,
}

impl DetailsFile {
    /// Parse a `level.details` byte stream. Chunks may appear in any order.
    ///
    /// Truncated or oversized chunks, a missing header/objects/slots chunk,
    /// compressed chunks and unsupported header versions are errors; cosmetic
    /// inconsistencies (count mismatches, unknown chunks, trailing bytes) are
    /// warnings.
    pub fn parse(bytes: &[u8]) -> DetailsResult<Self> {
        let mut warnings: Vec<String> = Vec::new();
        let (chunks, tail_err) = read_chunks_lenient(bytes);
        if let Some(msg) = tail_err {
            return Err(XrayError::invalid("level.details chunk stream", msg));
        }
        let mut header_chunk: Option<ChunkInfo> = None;
        let mut objects_chunk: Option<ChunkInfo> = None;
        let mut slots_chunk: Option<ChunkInfo> = None;
        for ch in chunks {
            match ch.id {
                CHUNK_HEADER => set_once(&mut header_chunk, ch, "header", &mut warnings),
                CHUNK_OBJECTS => set_once(&mut objects_chunk, ch, "objects", &mut warnings),
                CHUNK_SLOTS => set_once(&mut slots_chunk, ch, "slots", &mut warnings),
                other => warnings.push(format!(
                    "unknown details chunk 0x{other:X} ({} bytes at offset {})",
                    ch.size, ch.offset
                )),
            }
        }

        // Header first: it defines the expected object and slot counts.
        let hch = header_chunk
            .ok_or_else(|| XrayError::invalid("level.details", "missing header chunk (id 0)"))?;
        let hpayload = chunk_payload(bytes, &hch, "level.details header")?;
        if hpayload.len() < DETAIL_HEADER_BYTES {
            return Err(XrayError::truncated(
                "details header",
                DETAIL_HEADER_BYTES,
                hpayload.len(),
            ));
        }
        if hpayload.len() > DETAIL_HEADER_BYTES {
            warnings.push(format!(
                "header chunk has {} trailing bytes (ignored)",
                hpayload.len() - DETAIL_HEADER_BYTES
            ));
        }
        let header = DetailsHeader::parse(&hpayload[..DETAIL_HEADER_BYTES])?;
        if header.version != DETAIL_VERSION {
            return Err(XrayError::invalid(
                "details header",
                format!(
                    "unsupported version {} (expected {DETAIL_VERSION})",
                    header.version
                ),
            ));
        }

        // Objects: sub-chunk id = model index.
        let mut models: Vec<DetailModel> = Vec::new();
        match objects_chunk {
            Some(ch) => {
                let payload = chunk_payload(bytes, &ch, "level.details objects")?;
                models = parse_models(payload, header.obj_count, &mut warnings)?;
            }
            None if header.obj_count > 0 => {
                return Err(XrayError::invalid(
                    "level.details objects",
                    format!(
                        "missing objects chunk (id 1) for {} models",
                        header.obj_count
                    ),
                ));
            }
            None => {}
        }

        // Slots: size_x * size_z records of 16 bytes.
        let slot_count64 = header.slot_count_u64();
        let need64 = slot_count64
            .checked_mul(DETAIL_SLOT_BYTES as u64)
            .ok_or_else(|| XrayError::invalid("details header", "slot grid size overflows"))?;
        let mut slots: Vec<DetailSlot> = Vec::new();
        match slots_chunk {
            Some(ch) => {
                let payload = chunk_payload(bytes, &ch, "level.details slots")?;
                if (payload.len() as u64) < need64 {
                    return Err(XrayError::truncated(
                        "details slots",
                        usize::try_from(need64).unwrap_or(usize::MAX),
                        payload.len(),
                    ));
                }
                let need = need64 as usize;
                if payload.len() > need {
                    warnings.push(format!(
                        "slots chunk has {} trailing bytes (ignored)",
                        payload.len() - need
                    ));
                }
                let count = usize::try_from(slot_count64).unwrap_or(usize::MAX);
                slots.reserve(count);
                for raw in payload[..need].chunks_exact(DETAIL_SLOT_BYTES) {
                    let arr: [u8; DETAIL_SLOT_BYTES] = raw.try_into().unwrap();
                    slots.push(DetailSlot::from_bytes(&arr));
                }
            }
            None if slot_count64 > 0 => {
                return Err(XrayError::invalid(
                    "level.details slots",
                    format!("missing slots chunk (id 2) for {slot_count64} slots"),
                ));
            }
            None => {}
        }

        // Sanity warning for slot ids that point past the models table.
        let missing_ids: u64 = slots
            .iter()
            .flat_map(|s| s.ids.iter())
            .filter(|&&id| id != DETAIL_SLOT_ID_EMPTY && id as usize >= models.len())
            .count() as u64;
        if missing_ids > 0 {
            warnings.push(format!(
                "{missing_ids} slot ids reference a missing detail model (ignored when decompressing)"
            ));
        }

        Ok(Self {
            header,
            models,
            slots,
            warnings,
        })
    }

    /// Number of slots in [`Self::slots`] (90 601 for the factory level).
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// Grid origin X in metres.
    pub fn origin_x(&self) -> f32 {
        self.header.origin_x()
    }

    /// Grid origin Z in metres.
    pub fn origin_z(&self) -> f32 {
        self.header.origin_z()
    }

    /// Grid extent along X in metres.
    pub fn size_x_m(&self) -> f32 {
        self.header.size_x_m()
    }

    /// Grid extent along Z in metres.
    pub fn size_z_m(&self) -> f32 {
        self.header.size_z_m()
    }

    /// World-space grid rectangle `[min_x, min_z, max_x, max_z]` in metres.
    pub fn grid_rect(&self) -> [f32; 4] {
        self.header.grid_rect()
    }

    /// World X of the left edge of slot column `sx`.
    pub fn slot_min_x(&self, sx: u32) -> f32 {
        self.header.slot_min_x(sx)
    }

    /// World Z of the left edge of slot row `sz`.
    pub fn slot_min_z(&self, sz: u32) -> f32 {
        self.header.slot_min_z(sz)
    }

    /// Slot by grid coordinates.
    pub fn slot_at(&self, sx: u32, sz: u32) -> Option<&DetailSlot> {
        let idx = self.header.slot_index(sx, sz)?;
        self.slots.get(idx)
    }

    /// Slot by linear index (`sz * size_x + sx`).
    pub fn slot_at_index(&self, idx: usize) -> Option<&DetailSlot> {
        self.slots.get(idx)
    }

    /// Model by 6-bit slot id.
    pub fn model(&self, id: u8) -> Option<&DetailModel> {
        if id == DETAIL_SLOT_ID_EMPTY {
            return None;
        }
        self.models.get(id as usize)
    }

    /// Decompress slot `(sx, sz)` into `out`; returns `false` when out of bounds.
    pub fn slot_instances(
        &self,
        sx: u32,
        sz: u32,
        opts: DecompressOptions,
        out: &mut Vec<DetailInstance>,
    ) -> bool {
        let Some(idx) = self.header.slot_index(sx, sz) else {
            return false;
        };
        let Some(slot) = self.slots.get(idx) else {
            return false;
        };
        decompress_slot(&self.header, sx, sz, slot, &self.models, opts, out);
        true
    }

    /// Iterate every instance of the whole level (slots in file order, points
    /// in `z`-major order). Deterministic; see [`DetailsInstances`].
    pub fn instances(&self, opts: DecompressOptions) -> DetailsInstances<'_> {
        DetailsInstances::new(self, opts)
    }

    /// Collect every instance of the whole level into a `Vec`.
    pub fn collect_instances(&self, opts: DecompressOptions) -> Vec<DetailInstance> {
        self.instances(opts).collect()
    }

    /// Analytic expected instance count for `density`, averaged over all 256
    /// uniform dither shifts (the actual deterministic PRNG count fluctuates
    /// around it by a fraction of a percent). Also reports the value behind
    /// the `476 724` estimate of the `factory` recon brief.
    pub fn expected_instance_count(&self, density: f32) -> f64 {
        let d_size = d_size_for_density(density).max(1);
        let dither = dither_map();
        // cum[t] = number of dither cells with value < t (t in 0..=256).
        let mut hist = [0u32; 256];
        for row in dither {
            for &v in row {
                if (0..256).contains(&v) {
                    hist[v as usize] += 1;
                }
            }
        }
        let mut cum = [0u32; 257];
        for t in 0..256 {
            cum[t + 1] = cum[t] + hist[t];
        }
        let model_count = self.models.len();
        let mut total = 0.0f64;
        for slot in &self.slots {
            if slot.is_empty() {
                continue;
            }
            let mut alpha255 = [[0.0f32; 4]; 4];
            for (row, alpha) in alpha255.iter_mut().zip(slot.alpha.iter()) {
                for (v, &a) in row.iter_mut().zip(alpha.iter()) {
                    *v = 255.0 * a as f32 / 15.0;
                }
            }
            for z in 0..=d_size {
                for x in 0..=d_size {
                    let mut max_c = -1i32;
                    for (&id, alpha) in slot.ids.iter().zip(alpha255.iter()) {
                        if id == DETAIL_SLOT_ID_EMPTY || id as usize >= model_count {
                            continue;
                        }
                        let c = interpolated_alpha(alpha, x, z, d_size);
                        if c > max_c {
                            max_c = c;
                        }
                    }
                    if max_c > 0 {
                        total += cum[max_c.min(255) as usize] as f64 / 256.0;
                    }
                }
            }
        }
        total
    }
}

fn set_once(slot: &mut Option<ChunkInfo>, ch: ChunkInfo, what: &str, warnings: &mut Vec<String>) {
    if slot.is_some() {
        warnings.push(format!(
            "duplicate {what} chunk (id 0x{:X}) at offset {} ignored",
            ch.id, ch.offset
        ));
    } else {
        *slot = Some(ch);
    }
}

fn chunk_payload<'a>(
    bytes: &'a [u8],
    ch: &ChunkInfo,
    context: &'static str,
) -> DetailsResult<&'a [u8]> {
    if ch.compressed {
        return Err(XrayError::CompressedChunk { context, id: ch.id });
    }
    Ok(&bytes[ch.offset..ch.end()])
}

fn parse_models(
    payload: &[u8],
    obj_count: u32,
    warnings: &mut Vec<String>,
) -> DetailsResult<Vec<DetailModel>> {
    let (subs, tail_err) = read_chunks_lenient(payload);
    if let Some(msg) = tail_err {
        return Err(XrayError::invalid("level.details objects chunk", msg));
    }
    let mut parsed: Vec<(u32, DetailModel)> = Vec::with_capacity(subs.len());
    for sub in &subs {
        if sub.compressed {
            return Err(XrayError::CompressedChunk {
                context: "level.details object chunk",
                id: sub.id,
            });
        }
        let data = &payload[sub.offset..sub.end()];
        parsed.push((sub.id, parse_detail_model(data, sub.id, warnings)?));
    }
    parsed.sort_by_key(|(id, _)| *id);
    if parsed.len() != obj_count as usize {
        warnings.push(format!(
            "objects chunk holds {} models, header declares {obj_count}",
            parsed.len()
        ));
    }
    if parsed
        .iter()
        .enumerate()
        .any(|(i, (id, _))| *id != i as u32)
    {
        warnings.push(
            "object chunk ids are not 0..N; models are indexed in ascending id order".to_owned(),
        );
    }
    Ok(parsed.into_iter().map(|(_, m)| m).collect())
}

fn parse_detail_model(
    data: &[u8],
    id: u32,
    warnings: &mut Vec<String>,
) -> DetailsResult<DetailModel> {
    let mut cur = Cursor::new(data);
    let shader = cur.string_z()?;
    let texture = cur.string_z()?;
    let flags = cur.u32()?;
    let min_scale = cur.f32()?;
    let max_scale = cur.f32()?;
    let nv = cur.u32()?;
    let ni = cur.u32()?;

    let vbytes = nv as u64 * DETAIL_VERTEX_BYTES as u64;
    let ibytes = ni as u64 * 2;
    let need = vbytes + ibytes;
    if need > cur.remaining() as u64 {
        return Err(XrayError::truncated(
            "detail model geometry",
            usize::try_from(need).unwrap_or(usize::MAX),
            cur.remaining(),
        ));
    }
    let nv_usize = nv as usize;
    let ni_usize = ni as usize;

    let mut vertices = Vec::with_capacity(nv_usize);
    let mut bb_min = [f32::INFINITY; 3];
    let mut bb_max = [f32::NEG_INFINITY; 3];
    for _ in 0..nv_usize {
        let pos = cur.vec3()?;
        let uv = [cur.f32()?, cur.f32()?];
        for k in 0..3 {
            bb_min[k] = bb_min[k].min(pos[k]);
            bb_max[k] = bb_max[k].max(pos[k]);
        }
        vertices.push(DetailVertex { pos, uv });
    }
    if vertices.is_empty() {
        bb_min = [0.0; 3];
        bb_max = [0.0; 3];
    }

    let mut indices = Vec::with_capacity(ni_usize);
    for _ in 0..ni_usize {
        indices.push(cur.u16()?);
    }

    if cur.remaining() > 0 {
        warnings.push(format!(
            "detail model {id} has {} trailing bytes (ignored)",
            cur.remaining()
        ));
    }
    if ni % 3 != 0 {
        warnings.push(format!(
            "detail model {id} has {ni} indices (not a multiple of 3)"
        ));
    }
    let bad_indices = indices.iter().filter(|&&i| i as usize >= nv_usize).count();
    if bad_indices > 0 {
        warnings.push(format!(
            "detail model {id} has {bad_indices} indices referencing missing vertices"
        ));
    }

    let center = [
        (bb_min[0] + bb_max[0]) * 0.5,
        (bb_min[1] + bb_max[1]) * 0.5,
        (bb_min[2] + bb_max[2]) * 0.5,
    ];
    let radius = if vertices.is_empty() {
        0.0
    } else {
        let dx = bb_max[0] - center[0];
        let dy = bb_max[1] - center[1];
        let dz = bb_max[2] - center[2];
        (dx * dx + dy * dy + dz * dz).sqrt()
    };

    Ok(DetailModel {
        shader,
        texture,
        flags,
        min_scale,
        max_scale,
        vertices,
        indices,
        bb_min,
        bb_max,
        radius,
    })
}

// ---------------------------------------------------------------------------
// Dither matrix
// ---------------------------------------------------------------------------

/// 4×4 Bayer pattern (`magic4x4` in `DetailManager.cpp`).
const MAGIC4X4: [[i32; 4]; 4] = [[0, 14, 3, 13], [11, 5, 8, 6], [12, 2, 15, 1], [7, 9, 4, 10]];

/// Build the 16×16 Bayer dither matrix of X-Ray's `bwdithermap`
/// (`DetailManager.cpp:41-73`). `levels` is clamped to at least 2;
/// `DetailManager` calls `bwdithermap(2)` → values `0..=253`.
pub fn bwdither_map(levels: i32) -> [[i32; 16]; 16] {
    let levels = levels.max(2);
    let n = 255.0f32 / (levels - 1) as f32;
    let magicfact = (n - 1.0) / 16.0;
    let mut m = [[0i32; 16]; 16];
    for (i, row) in MAGIC4X4.iter().enumerate() {
        for (j, &magic_ij) in row.iter().enumerate() {
            for (k, row_k) in MAGIC4X4.iter().enumerate() {
                for (l, &magic_kl) in row_k.iter().enumerate() {
                    let v = 0.5f64
                        + (magic_ij as f32 * magicfact) as f64
                        + (magic_kl as f64 / 16.0) * magicfact as f64;
                    m[4 * k + i][4 * l + j] = v as i32;
                }
            }
        }
    }
    m
}

/// Cached `bwdithermap(2)` matrix used by [`decompress_slot`].
pub fn dither_map() -> &'static [[i32; 16]; 16] {
    static DITHER: OnceLock<[[i32; 16]; 16]> = OnceLock::new();
    DITHER.get_or_init(|| bwdither_map(DETAIL_DITHER_LEVELS))
}

// ---------------------------------------------------------------------------
// Deterministic PRNG
// ---------------------------------------------------------------------------

/// SplitMix64 PRNG (Steele, Lea, Flood) — deterministic, no global state.
///
/// Used per slot in place of X-Ray's MSVC-LCG `CRandom`. The `rand_*` helpers
/// reproduce the numeric ranges of `xrCore/_random.h`: `rand_i` is the 15-bit
/// `0..=32767` value, `rand_f` is `rand_i / 32767`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Create a generator from `seed`.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Next 64-bit output.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// `CRandom::randI()`: 15-bit value in `0..=32767`.
    pub fn rand_i(&mut self) -> i32 {
        ((self.next_u64() >> 33) & 0x7FFF) as i32
    }

    /// `CRandom::randI(max)`: `rand_i() % max` (`max` is clamped to ≥ 1).
    pub fn rand_i_below(&mut self, max: i32) -> i32 {
        self.rand_i() % max.max(1)
    }

    /// `CRandom::randF()`: `rand_i() / 32767` in `[0, 1]`.
    pub fn rand_f(&mut self) -> f32 {
        self.rand_i() as f32 / 32767.0
    }

    /// `CRandom::randF(min, max)`.
    pub fn rand_f_range(&mut self, min: f32, max: f32) -> f32 {
        min + self.rand_f() * (max - min)
    }

    /// `CRandom::randFs(range)`: uniform in `[-range, range]`.
    pub fn rand_f_sym(&mut self, range: f32) -> f32 {
        self.rand_f_range(-range, range)
    }
}

// ---------------------------------------------------------------------------
// Decompression
// ---------------------------------------------------------------------------

/// Options of slot decompression (`r__detail_density`, `r__detail_height`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DecompressOptions {
    /// `r__detail_density`: sample points per slot = `(ceil(2 / density) + 1)^2`.
    pub density: f32,
    /// `r__detail_height`: uniform scale multiplier (X-Ray default 1.0).
    pub height_scale: f32,
}

impl Default for DecompressOptions {
    fn default() -> Self {
        Self {
            density: DEFAULT_DETAIL_DENSITY,
            height_scale: DEFAULT_DETAIL_HEIGHT,
        }
    }
}

impl DecompressOptions {
    /// Explicit options.
    pub fn new(density: f32, height_scale: f32) -> Self {
        Self {
            density,
            height_scale,
        }
    }

    /// Density clamped to the X-Ray console range `[0.1, 0.99]`; non-finite or
    /// non-positive values fall back to [`DEFAULT_DETAIL_DENSITY`].
    pub fn effective_density(&self) -> f32 {
        sanitize_density(self.density)
    }

    /// Height scale with non-finite values replaced by
    /// [`DEFAULT_DETAIL_HEIGHT`], clamped to `0.01..=16.0`.
    pub fn effective_height_scale(&self) -> f32 {
        sanitize_height(self.height_scale)
    }

    /// Sample grid divisions per slot: `d_size = ceil(2 / density)`.
    pub fn d_size(&self) -> u32 {
        d_size_for_density(self.density)
    }
}

/// `d_size = iCeil(DETAIL_SLOT_SIZE / density)` with the density sanitised
/// like [`DecompressOptions::effective_density`] (result in `3..=20`).
pub fn d_size_for_density(density: f32) -> u32 {
    let d = sanitize_density(density);
    (DETAIL_SLOT_SIZE / d).ceil().max(1.0) as u32
}

fn sanitize_density(density: f32) -> f32 {
    if !density.is_finite() || density <= 0.0 {
        DEFAULT_DETAIL_DENSITY
    } else {
        density.clamp(MIN_DETAIL_DENSITY, MAX_DETAIL_DENSITY)
    }
}

fn sanitize_height(height: f32) -> f32 {
    if !height.is_finite() {
        DEFAULT_DETAIL_HEIGHT
    } else {
        height.clamp(0.01, 16.0)
    }
}

/// One decompressed detail placement (32-40 B plain data, ready for the phase
/// 2 GPU instance buffer; positions carry no raycast, see module docs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetailInstance {
    /// Index into [`DetailsFile::models`].
    pub model: u8,
    /// World X (metres, includes the X-Ray placement jitter).
    pub pos_x: f32,
    /// World Y: the slot's `y_base` (no static-geometry raycast).
    pub pos_y: f32,
    /// World Z (metres, includes the X-Ray placement jitter).
    pub pos_z: f32,
    /// Uniform scale: `rand(min_scale * 0.5, max_scale * 0.9) * height_scale`.
    pub scale: f32,
    /// Yaw in radians `[0, 2π]` (`randF()` returns 1.0 when `rand_i() == 32767`,
    /// so exactly `2π` is possible, like in X-Ray).
    pub yaw: f32,
    /// Slot ambient light `c_hemi / 15` in `[0, 1]`.
    pub hemi: f32,
    /// Slot sun light `c_dir / 15` in `[0, 1]`.
    pub sun: f32,
    /// X-Ray `vis_ID`: 0 = still, 1 = wave 1, 2 = wave 2.
    pub wave: u8,
    /// `DO_NO_WAVING` of the model (then `wave == 0`).
    pub no_waving: bool,
}

/// Bilinear palette alpha at sample `(x, y)` (0-based, `0..=d_size`), rounded
/// exactly like `InterpolateAndDither` / `Interpolate`
/// (`DetailManager_Decompress.cpp:21-50`): `x`/`y` are clamped to
/// `d_size - 1` and the bilinear weights divide by `d_size`.
fn interpolated_alpha(alpha255: &[f32; 4], x: u32, y: u32, d_size: u32) -> i32 {
    let d_size = d_size.max(1);
    let xx = x.min(d_size - 1);
    let yy = y.min(d_size - 1);
    let f = d_size as f32;
    let fx = xx as f32 / f;
    let ifx = 1.0 - fx;
    let fy = yy as f32 / f;
    let ify = 1.0 - fy;
    let c01 = alpha255[0] * ifx + alpha255[1] * fx;
    let c23 = alpha255[2] * ifx + alpha255[3] * fx;
    let c02 = alpha255[0] * ify + alpha255[2] * fy;
    let c13 = alpha255[1] * ify + alpha255[3] * fy;
    let cx = ify * c01 + fy * c23;
    let cy = ifx * c02 + fx * c13;
    let v = (cx + cy) / 2.0;
    let c = (v + 0.5).floor() as i32;
    c.clamp(0, 255)
}

/// Deterministic decompression of one slot into [`DetailInstance`]s — port of
/// `CDetailManager::cache_Decompress` (`DetailManager_Decompress.cpp`).
///
/// * sample grid `d_size = ceil(2 / density)` per slot side, `(d_size+1)^2`
///   points (`density = 0.6` → `d_size = 4`, 25 points);
/// * per point: `shift_x/shift_z = randI(16)` jitter of the dither lookup;
///   for each non-empty sub-id (`id != 0x3F`) the bilinear palette alpha
///   (0..255) is compared against the 16×16 Bayer dither (`bwdithermap(2)`,
///   indexed `[col][row]` with `col = (x + shift_x) % 16`); one random
///   passing sub-id is selected;
/// * `pos = slot_min + (x / d_size) * 2` with `±density/1.7` jitter on X/Z,
///   `pos_y = slot.y_base()` (no raycast);
/// * `scale = rand(min_scale * 0.5, max_scale * 0.9) * height_scale`,
///   `yaw = rand(0, 2π)`;
/// * `wave`: 0 when the model has `DO_NO_WAVING`, otherwise 2 with
///   probability 1/3 (`::Random.randI(0, 3) == 0` in X-Ray) else 1.
///
/// Deviation: RNG streams are SplitMix64 seeded from `(sx, sz)`
/// (`0x12071980 ^ (sx << 32) ^ sz`) instead of X-Ray's MSVC LCG
/// `CRandom(0x12071980 ^ (sx * sz))` plus the global `::Random`; the draw
/// order and numeric ranges match.
///
/// Slots ids that point past `models` are skipped instead of crashing.
pub fn decompress_slot(
    header: &DetailsHeader,
    sx: u32,
    sz: u32,
    slot: &DetailSlot,
    models: &[DetailModel],
    opts: DecompressOptions,
    out: &mut Vec<DetailInstance>,
) {
    if slot.is_empty() {
        return;
    }
    let density = opts.effective_density();
    let height_scale = opts.effective_height_scale();
    let d_size = d_size_for_density(density);
    let jitter = density / 1.7;
    let dither = dither_map();

    let mut alpha255 = [[0.0f32; 4]; 4];
    for (row, alpha) in alpha255.iter_mut().zip(slot.alpha.iter()) {
        for (v, &a) in row.iter_mut().zip(alpha.iter()) {
            *v = 255.0 * a as f32 / 15.0;
        }
    }

    let slot_min_x = header.slot_min_x(sx);
    let slot_min_z = header.slot_min_z(sz);
    let y_base = slot.y_base();
    let hemi = slot.hemi();
    let sun = slot.sun();

    // Same four per-slot streams as X-Ray's r_jitter / r_selection / r_scale /
    // r_yaw (plus a per-slot wave roll instead of the global `::Random`).
    let seed = 0x1207_1980u64 ^ ((sx as u64) << 32) ^ (sz as u64);
    let mut r_jitter = SplitMix64::new(seed ^ 0x0000_0001);
    let mut r_selection = SplitMix64::new(seed ^ 0x0000_0002);
    let mut r_scale = SplitMix64::new(seed ^ 0x0000_0003);
    let mut r_yaw = SplitMix64::new(seed ^ 0x0000_0004);
    let mut r_wave = SplitMix64::new(seed ^ 0x0000_0005);

    let mut selected = [0usize; DETAIL_OBJ_IN_SLOT];
    for z in 0..=d_size {
        for x in 0..=d_size {
            // Dither shift is drawn at every point, even when it is skipped.
            let shift_x = r_jitter.rand_i_below(16) as u32;
            let shift_z = r_jitter.rand_i_below(16) as u32;

            let mut selected_count = 0usize;
            let col = ((x + shift_x) % 16) as usize;
            let row = ((z + shift_z) % 16) as usize;
            let threshold = dither[col][row];
            for (sub, (&id, alpha)) in slot.ids.iter().zip(alpha255.iter()).enumerate() {
                if id == DETAIL_SLOT_ID_EMPTY {
                    continue;
                }
                if interpolated_alpha(alpha, x, z, d_size) > threshold {
                    selected[selected_count] = sub;
                    selected_count += 1;
                }
            }
            if selected_count == 0 {
                continue;
            }
            let sub = if selected_count == 1 {
                selected[0]
            } else {
                selected[r_selection.rand_i_below(selected_count as i32) as usize]
            };
            let model_index = slot.ids[sub] as usize;
            let Some(model) = models.get(model_index) else {
                continue;
            };

            let fx = x as f32 / d_size as f32;
            let fz = z as f32 / d_size as f32;
            let pos_x = fx * DETAIL_SLOT_SIZE + slot_min_x + r_jitter.rand_f_sym(jitter);
            let pos_z = fz * DETAIL_SLOT_SIZE + slot_min_z + r_jitter.rand_f_sym(jitter);

            let scale =
                r_scale.rand_f_range(model.min_scale * 0.5, model.max_scale * 0.9) * height_scale;
            let yaw = r_yaw.rand_f_range(0.0, std::f32::consts::TAU);
            let no_waving = model.no_waving();
            let wave = if no_waving {
                0
            } else if r_wave.rand_i_below(3) == 0 {
                2
            } else {
                1
            };

            out.push(DetailInstance {
                model: model_index as u8,
                pos_x,
                pos_y: y_base,
                pos_z,
                scale,
                yaw,
                hemi,
                sun,
                wave,
                no_waving,
            });
        }
    }
}

/// Iterator over every decompressed instance of a [`DetailsFile`]
/// (slots in file order `sz * size_x + sx`, sample points in `z`-major order).
/// No distance sorting or culling is applied — that belongs to the phase 2
/// system.
pub struct DetailsInstances<'a> {
    file: &'a DetailsFile,
    opts: DecompressOptions,
    next_slot: usize,
    pending: std::vec::IntoIter<DetailInstance>,
}

impl<'a> DetailsInstances<'a> {
    /// Iterate instances of `file` with `opts`.
    pub fn new(file: &'a DetailsFile, opts: DecompressOptions) -> Self {
        Self {
            file,
            opts,
            next_slot: 0,
            pending: Vec::new().into_iter(),
        }
    }
}

impl Iterator for DetailsInstances<'_> {
    type Item = DetailInstance;

    fn next(&mut self) -> Option<DetailInstance> {
        if let Some(item) = self.pending.next() {
            return Some(item);
        }
        while self.next_slot < self.file.slots.len() {
            let idx = self.next_slot;
            self.next_slot += 1;
            let (sx, sz) = self.file.header.slot_x_z(idx)?;
            let mut buf = Vec::new();
            decompress_slot(
                &self.file.header,
                sx,
                sz,
                &self.file.slots[idx],
                &self.file.models,
                self.opts,
                &mut buf,
            );
            if !buf.is_empty() {
                self.pending = buf.into_iter();
                if let Some(item) = self.pending.next() {
                    return Some(item);
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const FACTORY_CANDIDATES: &[&str] = &[
        r"D:\Games\GlobalWarRust\levels\factory\level.details",
        r"D:\Games\GlobalWarRust\gamedata\levels\factory\level.details",
        r"C:\Games\stalker\GW\GlobalWar\levels\factory\level.details",
        r"C:\Games\stalker\GW\GlobalWar\gamedata\levels\factory\level.details",
    ];

    fn factory_bytes() -> Option<Vec<u8>> {
        for p in FACTORY_CANDIDATES {
            if let Ok(bytes) = std::fs::read(p) {
                return Some(bytes);
            }
        }
        eprintln!(
            "skip: level.details not present (tried {})",
            FACTORY_CANDIDATES.join(", ")
        );
        None
    }

    fn chunk(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::with_capacity(8 + payload.len());
        v.extend_from_slice(&id.to_le_bytes());
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn header_payload(
        version: u32,
        obj_count: u32,
        offs_x: i32,
        offs_z: i32,
        size_x: u32,
        size_z: u32,
    ) -> Vec<u8> {
        let mut v = Vec::with_capacity(DETAIL_HEADER_BYTES);
        v.extend_from_slice(&version.to_le_bytes());
        v.extend_from_slice(&obj_count.to_le_bytes());
        v.extend_from_slice(&offs_x.to_le_bytes());
        v.extend_from_slice(&offs_z.to_le_bytes());
        v.extend_from_slice(&size_x.to_le_bytes());
        v.extend_from_slice(&size_z.to_le_bytes());
        v
    }

    fn model_payload(
        shader: &str,
        texture: &str,
        flags: u32,
        min_scale: f32,
        max_scale: f32,
        vertices: &[[f32; 5]],
        indices: &[u16],
    ) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(shader.as_bytes());
        v.push(0);
        v.extend_from_slice(texture.as_bytes());
        v.push(0);
        v.extend_from_slice(&flags.to_le_bytes());
        v.extend_from_slice(&min_scale.to_le_bytes());
        v.extend_from_slice(&max_scale.to_le_bytes());
        v.extend_from_slice(&(vertices.len() as u32).to_le_bytes());
        v.extend_from_slice(&(indices.len() as u32).to_le_bytes());
        for vert in vertices {
            for f in vert {
                v.extend_from_slice(&f.to_le_bytes());
            }
        }
        for &i in indices {
            v.extend_from_slice(&i.to_le_bytes());
        }
        v
    }

    #[allow(clippy::too_many_arguments)]
    fn pack_slot(
        y_base_raw: u16,
        y_height_raw: u8,
        ids: [u8; 4],
        c_dir: u8,
        c_hemi: u8,
        c_rgb: [u8; 3],
        alpha: [[u8; 4]; 4],
    ) -> [u8; 16] {
        let mut w0 = (y_base_raw as u32) & 0xFFF;
        w0 |= ((y_height_raw as u32) & 0xFF) << 12;
        w0 |= ((ids[0] as u32) & 0x3F) << 20;
        w0 |= ((ids[1] as u32) & 0x3F) << 26;
        let mut w1 = ((ids[2] as u32) & 0x3F) | (((ids[3] as u32) & 0x3F) << 6);
        w1 |= ((c_dir as u32) & 0xF) << 12;
        w1 |= ((c_hemi as u32) & 0xF) << 16;
        w1 |= ((c_rgb[0] as u32) & 0xF) << 20;
        w1 |= ((c_rgb[1] as u32) & 0xF) << 24;
        w1 |= ((c_rgb[2] as u32) & 0xF) << 28;
        let mut pal = [0u16; 4];
        for (sub, a) in alpha.iter().enumerate() {
            for (corner, &v) in a.iter().enumerate() {
                pal[sub] |= ((v as u16) & 0xF) << (4 * corner);
            }
        }
        let w2 = pal[0] as u32 | ((pal[1] as u32) << 16);
        let w3 = pal[2] as u32 | ((pal[3] as u32) << 16);
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&w0.to_le_bytes());
        out[4..8].copy_from_slice(&w1.to_le_bytes());
        out[8..12].copy_from_slice(&w2.to_le_bytes());
        out[12..16].copy_from_slice(&w3.to_le_bytes());
        out
    }

    fn slot_word_bytes(raw: [u32; 4]) -> [u8; 16] {
        let mut out = [0u8; 16];
        for (i, w) in raw.iter().enumerate() {
            out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    fn simple_model(shader: &str, flags: u32) -> Vec<u8> {
        // A unit-ish quad: 4 vertices, 6 indices, scales 0.25..2.0.
        model_payload(
            shader,
            TEXTURE_ATLAS,
            flags,
            0.25,
            2.0,
            &[
                [-0.5, 0.0, -0.5, 0.0, 1.0],
                [0.5, 0.0, -0.5, 1.0, 1.0],
                [0.5, 1.0, 0.5, 1.0, 0.0],
                [-0.5, 1.0, 0.5, 0.0, 0.0],
            ],
            &[0, 1, 2, 0, 2, 3],
        )
    }

    fn build_synthetic(order: &[u32]) -> Vec<u8> {
        let models = [
            simple_model(SHADER_BLEND, 0),
            simple_model(SHADER_SET, DO_NO_WAVING),
        ];
        let mut objects_payload = Vec::new();
        for (i, m) in models.iter().enumerate() {
            objects_payload.extend_from_slice(&chunk(i as u32, m));
        }
        // 2x1 grid, origin at world (-4, -2): sx 0 -> x=-4, sx 1 -> x=-2.
        let header = header_payload(3, 2, 2, 1, 2, 1);
        let slots = [
            pack_slot(
                1000,
                10,
                [0, 1, 0x3F, 0x3F],
                8,
                4,
                [0, 0, 0],
                [[15, 15, 15, 15], [15, 15, 15, 15], [0; 4], [0; 4]],
            ),
            pack_slot(1000, 10, [0x3F; 4], 0, 0, [0, 0, 0], [[0; 4]; 4]),
        ];
        let mut slots_payload = Vec::new();
        for s in &slots {
            slots_payload.extend_from_slice(s);
        }
        let mut out = Vec::new();
        for id in order {
            match id {
                x if *x == CHUNK_HEADER => out.extend_from_slice(&chunk(CHUNK_HEADER, &header)),
                x if *x == CHUNK_OBJECTS => {
                    out.extend_from_slice(&chunk(CHUNK_OBJECTS, &objects_payload))
                }
                x if *x == CHUNK_SLOTS => {
                    out.extend_from_slice(&chunk(CHUNK_SLOTS, &slots_payload))
                }
                other => panic!("unknown synthetic chunk {other}"),
            }
        }
        out
    }

    // -- dither matrix ------------------------------------------------------

    #[test]
    fn dither_table_matches_xray() {
        // Reference table produced by the X-Ray `bwdithermap(2)` formula
        // (DetailManager.cpp:38-73, magic4x4).
        #[rustfmt::skip]
        const REF: [[i32; 16]; 16] = [
            [0, 222, 48, 206, 14, 236, 62, 220, 3, 225, 51, 209, 13, 235, 61, 219],
            [175, 79, 127, 95, 189, 93, 141, 109, 178, 82, 130, 98, 188, 92, 140, 108],
            [191, 32, 238, 16, 204, 46, 252, 30, 193, 35, 241, 19, 203, 45, 251, 29],
            [111, 143, 64, 159, 125, 157, 77, 173, 114, 146, 66, 162, 124, 156, 76, 172],
            [11, 233, 59, 217, 5, 227, 53, 211, 8, 230, 56, 214, 6, 228, 54, 212],
            [186, 90, 138, 106, 180, 84, 132, 100, 183, 87, 135, 103, 181, 85, 133, 101],
            [201, 43, 249, 27, 195, 37, 243, 21, 198, 40, 246, 24, 196, 38, 244, 22],
            [122, 154, 74, 170, 116, 148, 68, 164, 119, 151, 71, 167, 117, 149, 69, 165],
            [12, 234, 60, 218, 2, 224, 50, 208, 15, 237, 63, 221, 1, 223, 49, 207],
            [187, 91, 139, 107, 177, 81, 129, 97, 190, 94, 142, 110, 176, 80, 128, 96],
            [202, 44, 250, 28, 192, 34, 240, 18, 205, 47, 253, 31, 191, 33, 239, 17],
            [123, 155, 75, 171, 113, 145, 65, 161, 126, 158, 78, 174, 112, 144, 64, 160],
            [7, 229, 55, 213, 9, 231, 57, 215, 4, 226, 52, 210, 10, 232, 58, 216],
            [182, 86, 134, 102, 184, 88, 136, 104, 179, 83, 131, 99, 185, 89, 137, 105],
            [197, 39, 245, 23, 199, 41, 247, 25, 194, 36, 242, 20, 200, 42, 248, 26],
            [118, 150, 70, 166, 120, 152, 72, 168, 115, 147, 67, 163, 121, 153, 73, 169],
        ];
        let table = bwdither_map(DETAIL_DITHER_LEVELS);
        assert_eq!(table, REF);
        assert_eq!(*dither_map(), REF);
        let min = REF.iter().flatten().min().copied().unwrap();
        let max = REF.iter().flatten().max().copied().unwrap();
        assert_eq!((min, max), (0, 253));
        // levels < 2 is clamped to 2.
        assert_eq!(bwdither_map(0), REF);
        assert_eq!(bwdither_map(1), REF);
    }

    // -- slot bitfields -----------------------------------------------------

    #[test]
    fn slot_bitfields_decode_all_fields() {
        let bytes = pack_slot(
            1234,
            37,
            [1, 63, 5, 7],
            9,
            12,
            [1, 2, 3],
            [
                [1, 2, 3, 4],
                [0, 0, 0, 0],
                [15, 15, 15, 15],
                [0x5, 0xA, 0xF, 0x3],
            ],
        );
        let slot = DetailSlot::from_bytes(&bytes);
        assert_eq!(slot.raw[0] & 0xFFF, 1234);
        assert_eq!(slot.y_base_raw, 1234);
        assert_eq!(slot.y_height_raw, 37);
        assert_eq!(slot.ids, [1, 63, 5, 7]);
        assert_eq!(slot.c_dir, 9);
        assert_eq!(slot.c_hemi, 12);
        assert_eq!(slot.c_rgb, [1, 2, 3]);
        assert_eq!(
            slot.palette,
            [
                0x4321,
                0x0000,
                0xFFFF,
                (0x3 << 12) | (0xF << 8) | (0xA << 4) | 0x5
            ]
        );
        assert_eq!(
            slot.alpha,
            [
                [1, 2, 3, 4],
                [0, 0, 0, 0],
                [15, 15, 15, 15],
                [0x5, 0xA, 0xF, 0x3]
            ]
        );
        assert!(!slot.is_empty());
        assert_eq!(slot.used_ids(), 3);
        assert_eq!(
            slot.active_ids().collect::<Vec<_>>(),
            vec![(0, 1), (2, 5), (3, 7)]
        );
        assert_eq!(slot.model_id(0), Some(1));
        assert_eq!(slot.model_id(1), None);
        assert_eq!(slot.model_id(4), None);
        assert!(slot.alpha_is_zero(1));
        assert!(!slot.alpha_is_zero(0));
        assert!(slot.alpha_is_zero(9));
        // Decoded scalars.
        assert!((slot.y_base() - (1234.0 * 0.2 - 200.0)).abs() < 1e-4);
        assert!((slot.y_height() - 3.7).abs() < 1e-4);
        assert!((slot.hemi() - 12.0 / 15.0).abs() < 1e-6);
        assert!((slot.sun() - 9.0 / 15.0).abs() < 1e-6);
        // Re-encoding the decoded words round-trips.
        assert_eq!(DetailSlot::from_bytes(&slot_word_bytes(slot.raw)), slot);
        assert_eq!(DetailSlot::parse(&bytes).unwrap(), slot);
    }

    #[test]
    fn slot_edge_values_and_empty() {
        // All-empty ids (0x3F) in every sub-detail.
        let empty = DetailSlot::from_bytes(&pack_slot(0, 0, [0x3F; 4], 0, 0, [0; 3], [[0; 4]; 4]));
        assert!(empty.is_empty());
        assert_eq!(empty.used_ids(), 0);
        assert_eq!(empty.active_ids().count(), 0);
        assert_eq!(empty.y_base(), -200.0);
        assert_eq!(empty.y_height(), 0.0);

        // Max raw values: y_base 4095 -> 619.0, y_height 255 -> 25.5.
        let maxed = DetailSlot::from_bytes(&pack_slot(
            0xFFF,
            0xFF,
            [62, 0, 62, 0],
            15,
            15,
            [15; 3],
            [[15; 4]; 4],
        ));
        assert_eq!(maxed.y_base_raw, 4095);
        assert_eq!(maxed.y_base(), 619.0);
        assert_eq!(maxed.y_height(), 25.5);
        assert_eq!(maxed.ids, [62, 0, 62, 0]);
        assert_eq!(maxed.hemi(), 1.0);
        assert_eq!(maxed.sun(), 1.0);
        assert_eq!(maxed.alpha, [[15; 4]; 4]);

        // A single non-empty id is enough to make the slot non-empty.
        let one = DetailSlot::from_bytes(&pack_slot(
            1000,
            4,
            [0x3F, 0x3F, 0x3F, 0],
            0,
            0,
            [0; 3],
            [[0; 4]; 4],
        ));
        assert!(!one.is_empty());
        assert_eq!(one.used_ids(), 1);
        assert_eq!(one.active_ids().collect::<Vec<_>>(), vec![(3, 0)]);

        // Raw little-endian u16 palette 0xFFFF / 0x0000 edge cases.
        // Raw little-endian u16 palette 0xFFFF / 0x0000 edge cases, ids all
        // empty (0x3F in bits 20..43).
        let bytes = slot_word_bytes([
            (0x3F << 20) | (0x3F << 26),
            0x3F | (0x3F << 6),
            0xFFFF_0000,
            0x0000_FFFF,
        ]);
        let s = DetailSlot::from_bytes(&bytes);
        assert!(s.is_empty());
        assert_eq!(s.palette, [0x0000, 0xFFFF, 0xFFFF, 0x0000]);
        assert_eq!(s.alpha[0], [0; 4]);
        assert_eq!(s.alpha[1], [15; 4]);
        assert_eq!(s.alpha[2], [15; 4]);
        assert_eq!(s.alpha[3], [0; 4]);

        // Parsing a short slice is an error, not a panic.
        assert!(DetailSlot::parse(&[0u8; 15]).is_err());
        assert!(DetailSlot::parse(&[]).is_err());
    }

    #[test]
    fn header_and_geometry_helpers() {
        let h = DetailsHeader {
            version: 3,
            obj_count: 49,
            offs_x: 151,
            offs_z: 150,
            size_x: 301,
            size_z: 301,
        };
        assert_eq!(h.slot_count(), 90601);
        assert_eq!(h.origin_x(), -302.0);
        assert_eq!(h.origin_z(), -300.0);
        assert_eq!(h.size_x_m(), 602.0);
        assert_eq!(h.size_z_m(), 602.0);
        assert_eq!(h.grid_rect(), [-302.0, -300.0, 300.0, 302.0]);
        assert_eq!(h.slot_min_x(0), -302.0);
        assert_eq!(h.slot_min_x(151), 0.0);
        assert_eq!(h.slot_min_z(150), 0.0);
        assert_eq!(h.slot_center_x(151), 1.0);
        assert_eq!(h.slot_center_z(150), 1.0);
        assert_eq!(h.slot_index(0, 0), Some(0));
        assert_eq!(h.slot_index(1, 0), Some(1));
        assert_eq!(h.slot_index(0, 1), Some(301));
        assert_eq!(h.slot_index(301, 0), None);
        assert_eq!(h.slot_x_z(301), Some((0, 1)));
        assert_eq!(h.slot_x_z(90601), None);
        assert_eq!(h.cell_count_x(), 76);
        assert_eq!(h.cell_count_z(), 76);
        assert_eq!(h.cell_of_slot(3, 7), (0, 1));
        assert_eq!(h.cell_origin_x(1), -294.0);
        assert_eq!(cell_slots(&h, 0, 0).count(), 16);
        assert_eq!(cell_slots(&h, 75, 75).next(), Some((300, 300)));
        assert_eq!(cell_slots(&h, 75, 75).count(), 1);
        assert_eq!(cell_slots(&h, 999, 999).count(), 0);

        // Extreme offsets must not overflow (i64 arithmetic) and empty grid
        // helpers must not divide by zero.
        let extreme = DetailsHeader {
            offs_x: i32::MIN,
            offs_z: i32::MAX,
            ..h
        };
        assert!(extreme.slot_min_x(0).is_finite());
        assert!(extreme.slot_min_z(0).is_finite());
        let zero = DetailsHeader::default();
        assert_eq!(zero.slot_count(), 0);
        assert_eq!(zero.slot_x_z(0), None);
        assert_eq!(zero.slot_index(0, 0), None);
    }

    // -- PRNG and interpolation ---------------------------------------------

    #[test]
    fn splitmix64_known_vector_and_ranges() {
        let mut r = SplitMix64::new(0);
        assert_eq!(r.next_u64(), 0xE220_A839_7B1D_CDAF);
        assert_eq!(r.next_u64(), 0x6E78_9E6A_A1B9_65F4);
        assert_eq!(r.next_u64(), 0x06C4_5D18_8009_454F);
        assert_eq!(r.next_u64(), 0xF88B_B8A8_724C_81EC);

        let mut r = SplitMix64::new(0x1207_1980 ^ (3u64 << 32) ^ 7);
        let mut saw_nonzero = false;
        for _ in 0..2000 {
            let i = r.rand_i();
            assert!((0..=32767).contains(&i));
            if i != 0 {
                saw_nonzero = true;
            }
            let f = r.rand_f();
            assert!((0.0..=1.0).contains(&f));
            let b = r.rand_i_below(16);
            assert!((0..16).contains(&b));
            // rand_i_below clamps non-positive max to 1 (never panics).
            assert_eq!(r.rand_i_below(0), 0);
            assert_eq!(r.rand_i_below(-5), 0);
        }
        assert!(saw_nonzero);
        // Determinism: same seed -> same sequence.
        let mut a = SplitMix64::new(42);
        let mut b = SplitMix64::new(42);
        for _ in 0..100 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn interpolation_and_dither_edges() {
        let dither = dither_map();
        let d_size = d_size_for_density(DEFAULT_DETAIL_DENSITY);
        assert_eq!(d_size, 4);
        let white = [255.0f32; 4];
        let black = [0.0f32; 4];
        // Full alpha passes every dither cell (max 253 < 255).
        for z in 0..=d_size {
            for x in 0..=d_size {
                let c = interpolated_alpha(&white, x, z, d_size);
                assert_eq!(c, 255);
                for sx in 0..16 {
                    for sz in 0..16 {
                        let col = ((x + sx) % 16) as usize;
                        let row = ((z + sz) % 16) as usize;
                        assert!(c > dither[col][row]);
                    }
                }
            }
        }
        // Zero alpha never passes.
        for z in 0..=d_size {
            for x in 0..=d_size {
                assert_eq!(interpolated_alpha(&black, x, z, d_size), 0);
            }
        }
        // Corner weights: at (0,0) sample x=0,z=0 -> corner 0 only,
        // alpha = 255 * 15/15 = 255; a quarter (x=1 of d_size=4) blends 75/25.
        let corner0 = [255.0, 0.0, 0.0, 0.0];
        assert_eq!(interpolated_alpha(&corner0, 0, 0, d_size), 255);
        // x clamped to d_size-1 = 3, z = 0: fx = 0.75, fy = 0.
        assert_eq!(interpolated_alpha(&corner0, 4, 0, d_size), 64);
        // Mid chip: all corners equal -> constant.
        let flat = [136.0f32; 4];
        assert_eq!(interpolated_alpha(&flat, 0, 0, d_size), 136);
        assert_eq!(interpolated_alpha(&flat, 4, 4, d_size), 136);
        // Out-of-range sample indices are clamped, not panicking.
        assert_eq!(
            interpolated_alpha(&white, 999, 999, d_size),
            interpolated_alpha(&white, d_size - 1, d_size - 1, d_size)
        );
    }

    #[test]
    fn decompress_options_density_and_height() {
        let def = DecompressOptions::default();
        assert_eq!(def.density, 0.6);
        assert_eq!(def.height_scale, 1.0);
        assert_eq!(def.d_size(), 4);
        assert_eq!(def.effective_density(), 0.6);
        // ceil(2 / density).
        assert_eq!(d_size_for_density(0.6), 4);
        assert_eq!(d_size_for_density(0.3), 7);
        assert_eq!(d_size_for_density(0.1), 20);
        assert_eq!(d_size_for_density(0.99), 3);
        // Sanitisation: non-finite / out of range.
        assert_eq!(d_size_for_density(f32::NAN), 4);
        assert_eq!(d_size_for_density(0.0), 4);
        assert_eq!(d_size_for_density(-1.0), 4);
        assert_eq!(d_size_for_density(f32::INFINITY), 4);
        assert_eq!(d_size_for_density(5.0), 3);
        assert_eq!(d_size_for_density(0.001), 20);
        let o = DecompressOptions::new(f32::NAN, f32::NAN);
        assert_eq!(o.effective_density(), 0.6);
        assert_eq!(o.effective_height_scale(), 1.0);
        let o = DecompressOptions::new(0.6, 100.0);
        assert_eq!(o.effective_height_scale(), 16.0);
        let o = DecompressOptions::new(0.6, -3.0);
        assert_eq!(o.effective_height_scale(), 0.01);
    }

    // -- decompression ------------------------------------------------------

    #[test]
    fn decompress_single_slot_synthetic() {
        let header = DetailsHeader {
            version: 3,
            obj_count: 2,
            offs_x: 2,
            offs_z: 1,
            size_x: 2,
            size_z: 1,
        };
        let models = vec![
            DetailModel {
                shader: SHADER_BLEND.into(),
                texture: TEXTURE_ATLAS.into(),
                flags: 0,
                min_scale: 0.5,
                max_scale: 2.0,
                vertices: vec![],
                indices: vec![],
                bb_min: [0.0; 3],
                bb_max: [0.0; 3],
                radius: 0.0,
            },
            DetailModel {
                shader: SHADER_SET.into(),
                texture: TEXTURE_ATLAS.into(),
                flags: DO_NO_WAVING,
                min_scale: 0.2,
                max_scale: 1.0,
                vertices: vec![],
                indices: vec![],
                bb_min: [0.0; 3],
                bb_max: [0.0; 3],
                radius: 0.0,
            },
        ];
        // Full alpha on sub 0 only: every one of the 25 points produces an
        // instance of model 0.
        let bytes = pack_slot(
            1100,
            5,
            [0, 0x3F, 0x3F, 0x3F],
            6,
            9,
            [0; 3],
            [[15, 15, 15, 15], [0; 4], [0; 4], [0; 4]],
        );
        let slot = DetailSlot::from_bytes(&bytes);
        let opts = DecompressOptions::default();
        let mut out = Vec::new();
        decompress_slot(&header, 1, 0, &slot, &models, opts, &mut out);
        assert_eq!(out.len(), 25, "d_size=4 -> 5x5 sample points");
        let jitter = 0.6f32 / 1.7;
        let slot_min_x = header.slot_min_x(1); // (1 - 2) * 2 = -2
        let slot_min_z = header.slot_min_z(0); // (0 - 1) * 2 = -2
        assert_eq!(slot_min_x, -2.0);
        assert_eq!(slot_min_z, -2.0);
        for inst in &out {
            assert_eq!(inst.model, 0);
            assert_eq!(inst.pos_y, slot.y_base());
            assert!((inst.pos_y - 20.0).abs() < 1e-4);
            assert!((inst.hemi - 9.0 / 15.0).abs() < 1e-6);
            assert!((inst.sun - 6.0 / 15.0).abs() < 1e-6);
            assert!(!inst.no_waving);
            assert!(inst.wave == 1 || inst.wave == 2, "wave {}", inst.wave);
            // scale = rand(0.25, 1.8) * 1.0
            assert!((0.25..=1.8).contains(&inst.scale), "scale {}", inst.scale);
            assert!((0.0..=std::f32::consts::TAU).contains(&inst.yaw));
            assert!(
                inst.pos_x >= slot_min_x - jitter - 1e-4
                    && inst.pos_x <= slot_min_x + 2.0 + jitter + 1e-4,
                "pos_x {}",
                inst.pos_x
            );
            assert!(
                inst.pos_z >= slot_min_z - jitter - 1e-4
                    && inst.pos_z <= slot_min_z + 2.0 + jitter + 1e-4,
                "pos_z {}",
                inst.pos_z
            );
        }
        // Deterministic: second call yields identical instances.
        let mut again = Vec::new();
        decompress_slot(&header, 1, 0, &slot, &models, opts, &mut again);
        assert_eq!(out, again);

        // Different slot coordinates change the PRNG stream (positions jitter).
        let mut shifted = Vec::new();
        decompress_slot(&header, 0, 0, &slot, &models, opts, &mut shifted);
        assert_eq!(shifted.len(), 25);
        assert_ne!(shifted[0].pos_x, out[0].pos_x);

        // Height scale multiplies the scale, not the count.
        let mut tall = Vec::new();
        decompress_slot(
            &header,
            1,
            0,
            &slot,
            &models,
            DecompressOptions::new(0.6, 2.0),
            &mut tall,
        );
        assert_eq!(tall.len(), 25);
        for (a, b) in out.iter().zip(tall.iter()) {
            assert!((b.scale - a.scale * 2.0).abs() < 1e-4);
        }

        // Model with DO_NO_WAVING -> wave 0.
        let dw = pack_slot(
            1100,
            5,
            [1, 0x3F, 0x3F, 0x3F],
            0,
            15,
            [0; 3],
            [[15, 15, 15, 15], [0; 4], [0; 4], [0; 4]],
        );
        let mut no_wave = Vec::new();
        decompress_slot(
            &header,
            1,
            0,
            &DetailSlot::from_bytes(&dw),
            &models,
            opts,
            &mut no_wave,
        );
        assert_eq!(no_wave.len(), 25);
        for inst in &no_wave {
            assert_eq!(inst.model, 1);
            assert_eq!(inst.wave, 0);
            assert!(inst.no_waving);
            assert!((0.1..=0.9).contains(&inst.scale), "scale {}", inst.scale);
        }

        // Empty slot -> no instances; unknown model id is skipped safely.
        let empty = DetailSlot::from_bytes(&pack_slot(0, 0, [0x3F; 4], 0, 0, [0; 3], [[15; 4]; 4]));
        let mut none = Vec::new();
        decompress_slot(&header, 0, 0, &empty, &models, opts, &mut none);
        assert!(none.is_empty());

        let dangling = pack_slot(
            0,
            0,
            [9, 0x3F, 0x3F, 0x3F],
            0,
            0,
            [0; 3],
            [[15; 4], [0; 4], [0; 4], [0; 4]],
        );
        let mut skipped = Vec::new();
        decompress_slot(
            &header,
            0,
            0,
            &DetailSlot::from_bytes(&dangling),
            &models,
            opts,
            &mut skipped,
        );
        assert!(skipped.is_empty(), "missing model ids must be skipped");

        // All four ids, full alpha: 25 instances, selection picks among the 4.
        let four = pack_slot(500, 3, [0, 1, 0, 1], 15, 15, [0; 3], [[15; 4]; 4]);
        let mut all = Vec::new();
        decompress_slot(
            &header,
            1,
            0,
            &DetailSlot::from_bytes(&four),
            &models,
            opts,
            &mut all,
        );
        assert_eq!(all.len(), 25);
        assert!(all.iter().any(|i| i.model == 0));
        assert!(all.iter().any(|i| i.model == 1));
        // Deterministic across runs.
        let mut all2 = Vec::new();
        decompress_slot(
            &header,
            1,
            0,
            &DetailSlot::from_bytes(&four),
            &models,
            opts,
            &mut all2,
        );
        assert_eq!(all, all2);

        // Zero alpha: never passes the dither, no instances even with an id.
        let zero_alpha = pack_slot(500, 3, [0, 0, 0, 0], 15, 15, [0; 3], [[0; 4]; 4]);
        let mut z = Vec::new();
        decompress_slot(
            &header,
            1,
            0,
            &DetailSlot::from_bytes(&zero_alpha),
            &models,
            opts,
            &mut z,
        );
        assert!(z.is_empty());
    }

    // -- synthetic parsing / error handling ---------------------------------

    #[test]
    fn synthetic_parse_any_chunk_order() {
        let orders: [&[u32]; 4] = [
            &[CHUNK_OBJECTS, CHUNK_SLOTS, CHUNK_HEADER], // factory order (header last)
            &[CHUNK_HEADER, CHUNK_OBJECTS, CHUNK_SLOTS],
            &[CHUNK_SLOTS, CHUNK_HEADER, CHUNK_OBJECTS],
            &[CHUNK_OBJECTS, CHUNK_HEADER, CHUNK_SLOTS],
        ];
        let mut first: Option<DetailsFile> = None;
        for order in orders {
            let bytes = build_synthetic(order);
            let file = DetailsFile::parse(&bytes).expect("synthetic parse");
            assert_eq!(file.header.version, 3);
            assert_eq!(file.header.obj_count, 2);
            assert_eq!(file.models.len(), 2);
            assert_eq!(file.slot_count(), 2);
            assert_eq!(file.slots.len(), 2);
            assert!(file.warnings.is_empty(), "{:?}", file.warnings);
            assert_eq!(file.models[0].shader, SHADER_BLEND);
            assert!(!file.models[0].no_waving());
            assert!(file.models[1].no_waving());
            assert_eq!(file.models[0].texture, TEXTURE_ATLAS);
            assert_eq!(file.models[0].vertices.len(), 4);
            assert_eq!(file.models[0].indices, vec![0, 1, 2, 0, 2, 3]);
            assert_eq!(file.models[0].triangle_count(), 2);
            assert_eq!(file.models[0].bb_min, [-0.5, 0.0, -0.5]);
            assert_eq!(file.models[0].bb_max, [0.5, 1.0, 0.5]);
            assert!((file.models[0].radius - 0.75f32.sqrt()).abs() < 1e-5);
            assert!(file.models[0].is_blend());
            assert!(!file.models[1].is_blend());
            assert_eq!(file.slot_at(0, 0).unwrap().ids, [0, 1, 0x3F, 0x3F]);
            assert!(file.slot_at(1, 0).unwrap().is_empty());
            assert!(file.slot_at(2, 0).is_none());
            assert!(file.slot_at_index(2).is_none());
            assert_eq!(file.model(1).unwrap().shader, SHADER_SET);
            assert_eq!(file.model(0).map(|m| m.flags), Some(0));
            assert!(file.model(DETAIL_SLOT_ID_EMPTY).is_none());
            assert_eq!(file.header.origin_x(), -4.0);
            assert_eq!(file.header.origin_z(), -2.0);
            assert_eq!(file.header.grid_rect(), [-4.0, -2.0, 0.0, 0.0]);

            // Instances: slot 0 has 25 points split over models 0 and 1,
            // slot 1 is empty; iterator matches per-slot decompression.
            let opts = DecompressOptions::default();
            let all = file.collect_instances(opts);
            assert_eq!(all.len(), 25);
            let mut direct = Vec::new();
            assert!(file.slot_instances(0, 0, opts, &mut direct));
            let before_empty = direct.len();
            // Existing but empty slot: in bounds (true), no instances added.
            assert!(file.slot_instances(1, 0, opts, &mut direct));
            assert_eq!(direct.len(), before_empty);
            assert!(!file.slot_instances(5, 5, opts, &mut direct));
            assert_eq!(direct, all);
            // Deterministic iteration.
            let again = file.instances(opts).collect::<Vec<_>>();
            assert_eq!(again, all);
            // Model 0 is wave 1/2, model 1 is still.
            assert!(all.iter().filter(|i| i.model == 0).all(|i| i.wave != 0));
            assert!(all.iter().filter(|i| i.model == 1).all(|i| i.wave == 0));
            // Instances of slot 0 lie at x in [-4, -2], z in [-2, 0].
            for inst in &all {
                assert!((inst.pos_x + 3.0).abs() <= 1.0 + 0.4);
                assert!((inst.pos_z + 1.0).abs() <= 1.0 + 0.4);
            }

            if let Some(prev) = &first {
                assert_eq!(prev.header, file.header);
                assert_eq!(prev.models, file.models);
                assert_eq!(prev.slots, file.slots);
                assert_eq!(prev.collect_instances(opts), all);
            } else {
                first = Some(file);
            }
        }
    }

    #[test]
    fn synthetic_warnings_for_inconsistencies() {
        // Unknown top-level chunk -> warning, file still parses.
        let mut bytes = build_synthetic(&[CHUNK_HEADER, CHUNK_OBJECTS, CHUNK_SLOTS]);
        bytes.extend_from_slice(&chunk(7, &[1, 2, 3, 4]));
        let file = DetailsFile::parse(&bytes).expect("unknown chunk tolerated");
        assert!(
            file.warnings
                .iter()
                .any(|w| w.contains("unknown details chunk")),
            "{:?}",
            file.warnings
        );

        // Header declares 5 models and 3 slots, chunks hold 2 and 2.
        let objects = {
            let mut p = Vec::new();
            p.extend_from_slice(&chunk(0, &simple_model(SHADER_BLEND, 0)));
            p.extend_from_slice(&chunk(1, &simple_model(SHADER_BLEND, DO_NO_WAVING)));
            p
        };
        let mut slots = Vec::new();
        for _ in 0..2 {
            slots.extend_from_slice(&pack_slot(0, 0, [0x3F; 4], 0, 0, [0; 3], [[0; 4]; 4]));
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 5, 0, 0, 2, 1)));
        bytes.extend_from_slice(&chunk(CHUNK_OBJECTS, &objects));
        bytes.extend_from_slice(&chunk(CHUNK_SLOTS, &slots));
        let file = DetailsFile::parse(&bytes).expect("mismatch is a warning");
        assert_eq!(file.models.len(), 2);
        assert_eq!(file.slots.len(), 2);
        assert!(
            file.warnings
                .iter()
                .any(|w| w.contains("header declares 5")),
            "{:?}",
            file.warnings
        );

        // Slot references a missing model -> warning; decompression skips it.
        let mut bytes = build_synthetic(&[CHUNK_HEADER, CHUNK_OBJECTS, CHUNK_SLOTS]);
        // Patch slot 0 id0 (bits 20..25 of word 0 at slots payload offset)
        // by rebuilding the file with a dangling id instead.
        bytes.clear();
        let objects = {
            let mut p = Vec::new();
            p.extend_from_slice(&chunk(0, &simple_model(SHADER_BLEND, 0)));
            p
        };
        let slot = pack_slot(
            100,
            2,
            [0, 0x3F, 0x3F, 0x3F],
            0,
            0,
            [0; 3],
            [[15; 4], [0; 4], [0; 4], [0; 4]],
        );
        let mut slot_missing = slot;
        // id0 = 9 -> set bits 20..25.
        let w0 = u32::from_le_bytes(slot_missing[0..4].try_into().unwrap());
        let w0 = (w0 & !(0x3F << 20)) | (9 << 20);
        slot_missing[0..4].copy_from_slice(&w0.to_le_bytes());
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 1, 0, 0, 1, 1)));
        bytes.extend_from_slice(&chunk(CHUNK_OBJECTS, &objects));
        bytes.extend_from_slice(&chunk(CHUNK_SLOTS, &slot_missing));
        let file = DetailsFile::parse(&bytes).expect("dangling id is a warning");
        assert!(
            file.warnings
                .iter()
                .any(|w| w.contains("missing detail model")),
            "{:?}",
            file.warnings
        );
        assert!(file
            .collect_instances(DecompressOptions::default())
            .is_empty());

        // Trailing bytes in the slots chunk -> warning, first slots kept.
        let mut slots = slot.to_vec();
        slots.extend_from_slice(&[0xAA; 32]);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 1, 0, 0, 1, 1)));
        bytes.extend_from_slice(&chunk(CHUNK_OBJECTS, &objects));
        bytes.extend_from_slice(&chunk(CHUNK_SLOTS, &slots));
        let file = DetailsFile::parse(&bytes).expect("trailing slots bytes tolerated");
        assert_eq!(file.slots.len(), 1);
        assert!(
            file.warnings.iter().any(|w| w.contains("trailing bytes")),
            "{:?}",
            file.warnings
        );

        // Trailing bytes in a model payload -> warning.
        let mut model = simple_model(SHADER_BLEND, 0);
        model.extend_from_slice(&[1, 2, 3]);
        let mut objects = Vec::new();
        objects.extend_from_slice(&chunk(0, &model));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 1, 0, 0, 1, 1)));
        bytes.extend_from_slice(&chunk(CHUNK_OBJECTS, &objects));
        bytes.extend_from_slice(&chunk(CHUNK_SLOTS, &slot));
        let file = DetailsFile::parse(&bytes).expect("model trailing bytes tolerated");
        assert!(
            file.warnings.iter().any(|w| w.contains("trailing bytes")),
            "{:?}",
            file.warnings
        );
    }

    #[test]
    fn corrupt_and_truncated_inputs_error_without_panic() {
        // Empty and garbage.
        let err = DetailsFile::parse(&[]).unwrap_err();
        assert!(format!("{err}").contains("missing header chunk"), "{err}");
        assert!(DetailsFile::parse(&[0u8; 4]).is_err());
        assert!(DetailsFile::parse(&[0xFFu8; 64]).is_err());

        // Chunk header cut short, chunk size oversized, chunk size overflow.
        assert!(DetailsFile::parse(&[0u8; 8]).is_err());
        let mut oversized = Vec::new();
        oversized.extend_from_slice(&CHUNK_HEADER.to_le_bytes());
        oversized.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
        oversized.extend_from_slice(&[0u8; 8]);
        let err = DetailsFile::parse(&oversized).unwrap_err();
        assert!(format!("{err}").contains("declares"), "{err}");
        let mut huge = Vec::new();
        huge.extend_from_slice(&CHUNK_HEADER.to_le_bytes());
        huge.extend_from_slice(&(u32::MAX - 4).to_le_bytes());
        let err = DetailsFile::parse(&huge).unwrap_err();
        assert!(format!("{err}").contains("declares"), "{err}");

        // Compressed chunks are rejected with a clear error.
        let mut compressed = build_synthetic(&[CHUNK_HEADER, CHUNK_OBJECTS]);
        compressed.extend_from_slice(&chunk(CHUNK_SLOTS | 0x8000_0000, &[0u8; 32]));
        let err = DetailsFile::parse(&compressed).unwrap_err();
        assert!(format!("{err}").contains("compressed"), "{err}");
        let mut compressed = Vec::new();
        compressed.extend_from_slice(&chunk(
            CHUNK_HEADER | 0x8000_0000,
            &header_payload(3, 0, 0, 0, 0, 0),
        ));
        let err = DetailsFile::parse(&compressed).unwrap_err();
        assert!(format!("{err}").contains("compressed"), "{err}");

        // Unsupported header version.
        let mut bad_ver = Vec::new();
        bad_ver.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(2, 0, 0, 0, 0, 0)));
        let err = DetailsFile::parse(&bad_ver).unwrap_err();
        assert!(format!("{err}").contains("unsupported version 2"), "{err}");

        // Missing objects / slots chunks when the header needs them.
        let mut only_header = Vec::new();
        only_header.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 1, 0, 0, 1, 1)));
        assert!(DetailsFile::parse(&only_header).is_err());
        let mut only_slots = Vec::new();
        only_slots.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 0, 0, 0, 1, 1)));
        let err = DetailsFile::parse(&only_slots).unwrap_err();
        assert!(format!("{err}").contains("missing slots chunk"), "{err}");
        // Zero-size grid with zero objects is valid (no slots/objects chunks).
        let mut minimal = Vec::new();
        minimal.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 0, 0, 0, 0, 0)));
        let file = DetailsFile::parse(&minimal).expect("empty grid");
        assert_eq!(file.slot_count(), 0);
        assert!(file.models.is_empty());
        assert!(file
            .collect_instances(DecompressOptions::default())
            .is_empty());

        // Slots payload too small for the declared grid.
        let mut short_slots = Vec::new();
        short_slots.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 0, 0, 0, 4, 4)));
        short_slots.extend_from_slice(&chunk(CHUNK_SLOTS, &[0u8; 16]));
        let err = DetailsFile::parse(&short_slots).unwrap_err();
        assert!(format!("{err}").contains("details slots"), "{err}");

        // Absurd grid size must not allocate or overflow.
        let mut absurd = Vec::new();
        absurd.extend_from_slice(&chunk(
            CHUNK_HEADER,
            &header_payload(3, 0, 0, 0, u32::MAX, u32::MAX),
        ));
        absurd.extend_from_slice(&chunk(CHUNK_SLOTS, &[0u8; 16]));
        assert!(DetailsFile::parse(&absurd).is_err());
        let mut absurd2 = Vec::new();
        absurd2.extend_from_slice(&chunk(
            CHUNK_HEADER,
            &header_payload(3, 0, 0, 0, 4096, 4096),
        ));
        absurd2.extend_from_slice(&chunk(CHUNK_SLOTS, &[0u8; 16]));
        assert!(DetailsFile::parse(&absurd2).is_err());

        // Model claiming more geometry than present.
        let mut bad_model = model_payload(
            SHADER_BLEND,
            TEXTURE_ATLAS,
            0,
            1.0,
            2.0,
            &[[0.0; 5]; 4],
            &[0, 1, 2],
        );
        bad_model.truncate(bad_model.len() - 10);
        let mut objects = Vec::new();
        objects.extend_from_slice(&chunk(0, &bad_model));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 1, 0, 0, 1, 1)));
        bytes.extend_from_slice(&chunk(CHUNK_OBJECTS, &objects));
        bytes.extend_from_slice(&chunk(
            CHUNK_SLOTS,
            &pack_slot(0, 0, [0x3F; 4], 0, 0, [0; 3], [[0; 4]; 4]),
        ));
        let err = DetailsFile::parse(&bytes).unwrap_err();
        assert!(format!("{err}").contains("detail model geometry"), "{err}");

        // Model payload with huge nv/ni must error, not allocate.
        let mut huge_model = Vec::new();
        huge_model.extend_from_slice(SHADER_BLEND.as_bytes());
        huge_model.push(0);
        huge_model.extend_from_slice(TEXTURE_ATLAS.as_bytes());
        huge_model.push(0);
        huge_model.extend_from_slice(&0u32.to_le_bytes());
        huge_model.extend_from_slice(&1.0f32.to_le_bytes());
        huge_model.extend_from_slice(&2.0f32.to_le_bytes());
        huge_model.extend_from_slice(&u32::MAX.to_le_bytes());
        huge_model.extend_from_slice(&u32::MAX.to_le_bytes());
        let mut objects = Vec::new();
        objects.extend_from_slice(&chunk(0, &huge_model));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 1, 0, 0, 1, 1)));
        bytes.extend_from_slice(&chunk(CHUNK_OBJECTS, &objects));
        bytes.extend_from_slice(&chunk(
            CHUNK_SLOTS,
            &pack_slot(0, 0, [0x3F; 4], 0, 0, [0; 3], [[0; 4]; 4]),
        ));
        let err = DetailsFile::parse(&bytes).unwrap_err();
        assert!(format!("{err}").contains("detail model geometry"), "{err}");

        // Every prefix of a valid file either parses or errors — never panics.
        let full = build_synthetic(&[CHUNK_OBJECTS, CHUNK_SLOTS, CHUNK_HEADER]);
        for n in 0..full.len() {
            let _ = DetailsFile::parse(&full[..n]);
        }
        // Flipping every byte in turn on a small valid file must not panic.
        for i in 0..full.len() {
            let mut mutated = full.clone();
            mutated[i] ^= 0xFF;
            let _ = DetailsFile::parse(&mutated);
        }
    }

    #[test]
    fn synthetic_index_edges_u16() {
        // u16 index edge values: 0xFFFF (> nv) is a warning; u16::MAX scale
        // fields and flags round-trip; negative offsets work.
        let model = model_payload(
            SHADER_SET,
            TEXTURE_ATLAS,
            DO_NO_WAVING | 0x8000_0000,
            0.25,
            2.2,
            &[[1.0, 2.0, 3.0, 0.0, 1.0], [-1.0, -2.0, -3.0, 0.5, 0.5]],
            &[0, 1, 0xFFFF],
        );
        let mut objects = Vec::new();
        objects.extend_from_slice(&chunk(0, &model));
        let slot = pack_slot(
            0xFFF,
            0xFF,
            [0, 0x3F, 0x3F, 0x3F],
            15,
            0,
            [0; 3],
            [[15; 4], [0; 4], [0; 4], [0; 4]],
        );
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&chunk(CHUNK_SLOTS, &slot));
        bytes.extend_from_slice(&chunk(CHUNK_OBJECTS, &objects));
        bytes.extend_from_slice(&chunk(CHUNK_HEADER, &header_payload(3, 1, -3, -2, 1, 1)));
        let file = DetailsFile::parse(&bytes).expect("parse");
        assert_eq!(file.warnings.len(), 1, "{:?}", file.warnings);
        assert!(file.warnings[0].contains("1 indices referencing missing vertices"));
        let m = &file.models[0];
        assert_eq!(m.flags, DO_NO_WAVING | 0x8000_0000);
        assert!(m.no_waving());
        assert_eq!(m.bb_min, [-1.0, -2.0, -3.0]);
        assert_eq!(m.bb_max, [1.0, 2.0, 3.0]);
        assert_eq!(m.indices, vec![0, 1, 0xFFFF]);
        assert!(m.is_set());
        // Grid with negative offsets: slot 0 starts at +6, +4.
        assert_eq!(file.slot_min_x(0), 6.0);
        assert_eq!(file.slot_min_z(0), 4.0);
        // Slot edge fields.
        let s = file.slot_at(0, 0).unwrap();
        assert_eq!(s.y_base(), 619.0);
        assert_eq!(s.y_height(), 25.5);
        assert_eq!(s.hemi(), 0.0);
        assert_eq!(s.sun(), 1.0);
        // Decompressed instance scale uses the model range * 0.5 / * 0.9.
        let insts = file.collect_instances(DecompressOptions::default());
        assert_eq!(insts.len(), 25);
        for inst in &insts {
            assert!((inst.scale - 0.25 * 0.5).abs() < 1e-3 || inst.scale >= 0.125);
            assert!(
                inst.scale >= 0.125 - 1e-4 && inst.scale <= 2.2 * 0.9 + 1e-4,
                "scale {}",
                inst.scale
            );
            assert_eq!(inst.pos_y, 619.0);
            assert_eq!(inst.wave, 0);
        }
    }

    // -- real factory file --------------------------------------------------

    #[test]
    fn factory_level_details_structure() {
        let Some(bytes) = factory_bytes() else {
            return;
        };
        assert_eq!(bytes.len(), 1_475_324);
        let file = DetailsFile::parse(&bytes).expect("factory level.details parses");
        assert!(file.warnings.is_empty(), "{:?}", file.warnings);

        // Header: version 3, 49 models, grid 151/150/301/301.
        let h = file.header;
        assert_eq!(h.version, 3);
        assert_eq!(h.obj_count, 49);
        assert_eq!((h.offs_x, h.offs_z), (151, 150));
        assert_eq!((h.size_x, h.size_z), (301, 301));
        assert_eq!(h.slot_count(), 90_601);
        assert_eq!(file.slot_count(), 90_601);
        assert_eq!(file.slots.len(), 90_601);
        // Grid in metres: x in [-302, 300), z in [-300, 302) -> 602 x 602 m.
        assert_eq!(h.origin_x(), -302.0);
        assert_eq!(h.origin_z(), -300.0);
        assert_eq!(h.size_x_m(), 602.0);
        assert_eq!(h.size_z_m(), 602.0);
        assert_eq!(h.grid_rect(), [-302.0, -300.0, 300.0, 302.0]);

        // Models: 49 total, 40 details\blend / 9 details\set, texture build_details.
        assert_eq!(file.models.len(), 49);
        let blend: Vec<usize> = (0..49).filter(|&i| file.models[i].is_blend()).collect();
        let set: Vec<usize> = (0..49).filter(|&i| file.models[i].is_set()).collect();
        assert_eq!(blend.len(), 40);
        assert_eq!(set.len(), 9);
        assert_eq!(blend, (0..32).chain(38..46).collect::<Vec<_>>());
        assert_eq!(set, (32..38).chain(46..49).collect::<Vec<_>>());
        assert!(file.models.iter().all(|m| m.texture == TEXTURE_ATLAS));
        let no_waving_blend = blend
            .iter()
            .filter(|&&i| file.models[i].no_waving())
            .count();
        let no_waving_set = set.iter().filter(|&&i| file.models[i].no_waving()).count();
        assert_eq!(no_waving_blend, 8);
        assert_eq!(no_waving_set, 3);
        assert_eq!(
            blend
                .iter()
                .copied()
                .filter(|&i| file.models[i].no_waving())
                .collect::<Vec<_>>(),
            (0..8).collect::<Vec<_>>()
        );
        assert_eq!(
            set.iter()
                .copied()
                .filter(|&i| file.models[i].no_waving())
                .collect::<Vec<_>>(),
            (46..49).collect::<Vec<_>>()
        );
        // Geometry totals: 961 vertices / 1857 indices, all triangles valid.
        let verts: usize = file.models.iter().map(|m| m.vertices.len()).sum();
        let indices: usize = file.models.iter().map(|m| m.indices.len()).sum();
        assert_eq!(verts, 961);
        assert_eq!(indices, 1857);
        for (i, m) in file.models.iter().enumerate() {
            assert_eq!(m.indices.len() % 3, 0, "model {i}");
            assert!(
                m.indices
                    .iter()
                    .all(|&idx| (idx as usize) < m.vertices.len()),
                "model {i}"
            );
            assert!(
                m.vertices.len() >= 4 && m.vertices.len() <= 44,
                "model {i}: {}",
                m.vertices.len()
            );
            assert!(m.indices.len() >= 6 && m.indices.len() <= 144);
            assert!(
                m.min_scale >= 0.2 && m.min_scale <= 1.5,
                "model {i}: {}",
                m.min_scale
            );
            assert!(
                m.max_scale >= 0.5 && m.max_scale <= 2.3,
                "model {i}: {}",
                m.max_scale
            );
            assert!(m.radius > 0.0 && m.radius <= 0.9, "model {i}: {}", m.radius);
            // UVs inside the atlas.
            for v in &m.vertices {
                assert!(v.uv[0] >= 0.0 && v.uv[0] <= 1.0, "model {i}");
                assert!(v.uv[1] >= 0.0 && v.uv[1] <= 1.0, "model {i}");
            }
        }

        // Slots: all 90 601 occupied, 656 empty sub-ids out of 362 404.
        let mut occupied = 0usize;
        let mut empty_ids = 0usize;
        let mut y_base_min = f32::INFINITY;
        let mut y_base_max = f32::NEG_INFINITY;
        let mut y_base_raws = std::collections::BTreeSet::new();
        let mut y_heights: Vec<u16> = Vec::with_capacity(file.slots.len());
        let mut hemi_sum = 0u64;
        let mut dir_sum = 0u64;
        let mut zero_height = 0usize;
        for slot in &file.slots {
            if !slot.is_empty() {
                occupied += 1;
            }
            empty_ids += slot
                .ids
                .iter()
                .filter(|&&id| id == DETAIL_SLOT_ID_EMPTY)
                .count();
            y_base_min = y_base_min.min(slot.y_base());
            y_base_max = y_base_max.max(slot.y_base());
            y_base_raws.insert(slot.y_base_raw);
            y_heights.push(slot.y_height_raw as u16);
            if slot.y_height_raw == 0 {
                zero_height += 1;
            }
            hemi_sum += slot.c_hemi as u64;
            dir_sum += slot.c_dir as u64;
        }
        assert_eq!(occupied, 90_601);
        assert_eq!(empty_ids, 656);
        assert_eq!(y_base_min, -200.0);
        assert!((y_base_max - 18.4).abs() < 1e-4, "y_base max {y_base_max}");
        assert_eq!(y_base_raws.len(), 133);
        assert_eq!(zero_height, 10_827);
        y_heights.sort_unstable();
        let pct = |q: f64| -> f32 {
            let pos = (y_heights.len() - 1) as f64 * q / 100.0;
            let lo = pos.floor() as usize;
            let hi = (lo + 1).min(y_heights.len() - 1);
            let frac = (pos - lo as f64) as f32;
            (y_heights[lo] as f32 * (1.0 - frac) + y_heights[hi] as f32 * frac) * 0.1
        };
        let median = pct(50.0);
        let p90 = pct(90.0);
        let max_h = *y_heights.last().unwrap() as f32 * 0.1;
        assert!((median - 0.4).abs() < 0.051, "median {median}");
        assert!((p90 - 1.2).abs() < 0.051, "p90 {p90}");
        assert!((max_h - 6.0).abs() < 1e-4, "max {max_h}");
        let n = file.slots.len() as f64;
        let hemi_mean = hemi_sum as f64 / n;
        let dir_mean = dir_sum as f64 / n;
        assert!((hemi_mean - 4.743).abs() < 0.01, "c_hemi mean {hemi_mean}");
        assert!((dir_mean - 2.479).abs() < 0.01, "c_dir mean {dir_mean}");
    }

    #[test]
    fn factory_decompression_counts() {
        let Some(bytes) = factory_bytes() else {
            return;
        };
        let file = DetailsFile::parse(&bytes).expect("factory level.details parses");
        let opts = DecompressOptions::default();
        assert_eq!(opts.d_size(), 4);

        let instances = file.collect_instances(opts);
        let count = instances.len();
        let expected = file.expected_instance_count(opts.density);
        eprintln!(
            "factory decompression: {count} instances (analytic expectation {expected:.1}, recon brief 476 724)"
        );
        // Analytic expectation with X-Ray's clamped interpolation: 471 171.
        assert!((expected - 471_170.7).abs() < 50.0, "expected {expected}");
        // Fixed PRNG: deterministic count within 2% of the expectation and of
        // the recon brief number.
        assert!(
            (count as f64 - expected).abs() < 0.02 * expected,
            "count {count} vs expected {expected:.1}"
        );
        assert!(
            (count as f64 - 476_724.0).abs() < 0.025 * 476_724.0,
            "count {count} vs recon 476 724"
        );

        // Invariants on every instance.
        for inst in &instances {
            let model = &file.models[inst.model as usize];
            assert!((inst.scale - (model.min_scale * 0.5)).is_finite());
            assert!(
                inst.scale >= model.min_scale * 0.5 - 1e-4,
                "scale {}",
                inst.scale
            );
            assert!(
                inst.scale <= model.max_scale * 0.9 + 1e-4,
                "scale {}",
                inst.scale
            );
            assert!((0.0..=std::f32::consts::TAU).contains(&inst.yaw));
            assert!(inst.hemi >= 0.0 && inst.hemi <= 1.0);
            assert!(inst.sun >= 0.0 && inst.sun <= 1.0);
            assert_eq!(inst.no_waving, model.no_waving());
            if inst.no_waving {
                assert_eq!(inst.wave, 0);
            } else {
                assert!(inst.wave == 1 || inst.wave == 2);
            }
            assert!(
                inst.pos_x >= -302.5 && inst.pos_x <= 300.5,
                "pos_x {}",
                inst.pos_x
            );
            assert!(
                inst.pos_z >= -300.5 && inst.pos_z <= 302.5,
                "pos_z {}",
                inst.pos_z
            );
            assert!((inst.pos_y + 200.0).abs() <= 219.0, "pos_y {}", inst.pos_y);
        }
        // Only ids < models.len() are emitted.
        assert!(instances
            .iter()
            .all(|i| (i.model as usize) < file.models.len()));
        // `set` models are almost unused in the factory level (< 500 total).
        let set_count = instances
            .iter()
            .filter(|i| file.models[i.model as usize].is_set())
            .count();
        assert!(set_count < 500, "set model instances: {set_count}");
        eprintln!("factory set-model instances: {set_count}");

        // Determinism: second run is bit-identical.
        let again = file.collect_instances(opts);
        assert_eq!(instances, again);
        // Iterator and per-slot paths agree.
        let mut first_slot = Vec::new();
        let slot0_nonempty = file.slot_instances(0, 0, opts, &mut first_slot);
        assert!(slot0_nonempty);
        assert_eq!(first_slot.first(), instances.first());

        // Density changes the count (d_size 5 -> 36 points vs 25 vs 16).
        let sparser = file.collect_instances(DecompressOptions::new(0.9, 1.0));
        let denser = file.collect_instances(DecompressOptions::new(0.4, 1.0));
        let expected_sparser = file.expected_instance_count(0.9);
        let expected_denser = file.expected_instance_count(0.4);
        eprintln!(
            "density 0.9 -> {} instances (expected {expected_sparser:.0}); density 0.4 -> {} instances (expected {expected_denser:.0})",
            sparser.len(),
            denser.len()
        );
        assert_eq!(d_size_for_density(0.9), 3);
        assert_eq!(d_size_for_density(0.4), 5);
        assert!(sparser.len() < count, "{} < {count}", sparser.len());
        assert!(denser.len() > count, "{} > {count}", denser.len());
        assert!((sparser.len() as f64 - expected_sparser).abs() < 0.02 * expected_sparser);
        assert!((denser.len() as f64 - expected_denser).abs() < 0.02 * expected_denser);

        // Per-radius instance counts around sample cameras. The recon's
        // ~9 200 for 47.5 m is the level-average
        // (analytic expectation 471 171 * pi * 47.5^2 / 602^2 ~= 9 168, SSA
        // cut included); the factory placement varies locally, so the counts
        // printed below are the actual measured values.
        let area = 602.0f64 * 602.0f64;
        let avg_475 = expected * std::f64::consts::PI * 47.5 * 47.5 / area;
        eprintln!(
            "level-average instances within 47.5 m: {avg_475:.0} (recon ~9 200); local counts below"
        );
        assert!((8_500.0..=10_000.0).contains(&avg_475), "avg_475 {avg_475}");
        let mut report = Vec::new();
        for (cam_x, cam_z) in [(0.0f32, 0.0f32), (-50.0, -50.0), (50.0, 50.0)] {
            let radii = [20.0f32, 30.0, 40.0, 47.5, 60.0];
            let mut counts = vec![0usize; radii.len()];
            for inst in &instances {
                let dx = inst.pos_x - cam_x;
                let dz = inst.pos_z - cam_z;
                let d2 = dx * dx + dz * dz;
                for (i, r) in radii.iter().enumerate() {
                    if d2 <= r * r {
                        counts[i] += 1;
                    }
                }
            }
            eprintln!("factory instances within radius of camera ({cam_x}, {cam_z}):");
            for (r, c) in radii.iter().zip(counts.iter()) {
                eprintln!("  r = {r:>4.1} m: {c} instances");
            }
            // Counts are monotonic in the radius.
            for w in counts.windows(2) {
                assert!(w[0] <= w[1]);
            }
            if cam_x == 0.0 && cam_z == 0.0 {
                report = counts;
            }
        }
        let r475 = report[3];
        assert!(
            (4_000..=14_000).contains(&r475),
            "instances within 47.5 m of the centre: {r475}"
        );
        // Sanity: the whole 602x602 m grid holds the full count.
        let r_big = 900.0f32;
        let all_in = instances
            .iter()
            .filter(|i| i.pos_x * i.pos_x + i.pos_z * i.pos_z <= r_big * r_big)
            .count();
        assert_eq!(all_in, count);
    }
}
