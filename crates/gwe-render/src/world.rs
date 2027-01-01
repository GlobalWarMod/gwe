//! CPU-side world mesh / texture payloads that the application uploads into
//! the renderer.
//!
//! `gwe-render` does not depend on the asset layer (`gwe-assets` /
//! `gwe-assets-xray`): the app decodes game data into these plain arrays and
//! hands them over through [`crate::Renderer::set_world`].

use glam::Vec3;

/// Size in bytes of one interleaved world vertex.
pub const WORLD_VERTEX_STRIDE: u32 = 40;
/// Floats per interleaved world vertex.
pub const WORLD_VERTEX_FLOATS: usize = 10;

/// World-space static mesh (a whole level, or any other static geometry).
///
/// Vertex layout matches the scene pipeline: `position(3 f32)`, `uv(2 f32)`,
/// `normal(3 f32)`, `lm_uv(2 f32)` — 40 bytes per vertex. `lm_uv` is the
/// X-Ray lightmap coordinate (`TEXCOORD1`, unpacked `short / 32768`).
#[derive(Clone, Debug, Default)]
pub struct WorldMesh {
    /// Interleaved vertex data, [`WORLD_VERTEX_FLOATS`] floats per vertex.
    pub vertices: Vec<f32>,
    /// Triangle list indices (u32).
    pub indices: Vec<u32>,
}

impl WorldMesh {
    /// Number of complete vertices in [`WorldMesh::vertices`].
    pub fn vertex_count(&self) -> usize {
        self.vertices.len() / WORLD_VERTEX_FLOATS
    }

    /// Number of complete triangles in [`WorldMesh::indices`].
    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn is_empty(&self) -> bool {
        self.vertex_count() == 0 || self.triangle_count() == 0
    }

    /// Axis-aligned bounds as `[min_x, min_y, min_z, max_x, max_y, max_z]`.
    /// Returns `None` for an empty mesh or non-finite coordinates.
    pub fn aabb(&self) -> Option<[f32; 6]> {
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        let mut any = false;
        for v in self.vertices.chunks_exact(WORLD_VERTEX_FLOATS) {
            if !(v[0].is_finite() && v[1].is_finite() && v[2].is_finite()) {
                continue;
            }
            any = true;
            for c in 0..3 {
                min[c] = min[c].min(v[c]);
                max[c] = max[c].max(v[c]);
            }
        }
        if any {
            Some([min[0], min[1], min[2], max[0], max[1], max[2]])
        } else {
            None
        }
    }
}

/// Pixel storage of a [`WorldTexture`].
///
/// `Rgba8` is tightly packed 4 bytes per texel; the `Bc*` variants are the
/// block-compressed GPU formats (4x4 texel blocks, uploaded without a CPU
/// decode — see [`WorldTextureFormat::level_size`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WorldTextureFormat {
    #[default]
    Rgba8,
    /// BC1 / DXT1: RGB + 1-bit alpha, 8 bytes per 4x4 block.
    Bc1,
    /// BC2 / DXT3: RGBA with explicit 4-bit alpha, 16 bytes per 4x4 block.
    Bc2,
    /// BC3 / DXT5: RGBA with interpolated alpha, 16 bytes per 4x4 block.
    Bc3,
    /// BC4 / ATI1: single channel, 8 bytes per 4x4 block.
    Bc4,
    /// BC5 / ATI2: two channels, 16 bytes per 4x4 block.
    Bc5,
}

impl WorldTextureFormat {
    /// `true` for the block-compressed formats.
    pub fn is_compressed(self) -> bool {
        self != WorldTextureFormat::Rgba8
    }

    /// Bytes per 4x4 block for the compressed formats, `None` for `Rgba8`.
    pub fn block_bytes(self) -> Option<u32> {
        match self {
            WorldTextureFormat::Rgba8 => None,
            WorldTextureFormat::Bc1 | WorldTextureFormat::Bc4 => Some(8),
            WorldTextureFormat::Bc2 | WorldTextureFormat::Bc3 | WorldTextureFormat::Bc5 => Some(16),
        }
    }

    /// RHI format used to upload the texture.
    pub fn rhi_format(self) -> gwe_rhi::Format {
        use gwe_rhi::Format;
        match self {
            WorldTextureFormat::Rgba8 => Format::Rgba8Unorm,
            WorldTextureFormat::Bc1 => Format::Bc1RgbaUnorm,
            WorldTextureFormat::Bc2 => Format::Bc2RgbaUnorm,
            WorldTextureFormat::Bc3 => Format::Bc3RgbaUnorm,
            WorldTextureFormat::Bc4 => Format::Bc4Unorm,
            WorldTextureFormat::Bc5 => Format::Bc5Unorm,
        }
    }

    /// Short name (`rgba8`, `bc1`, ...).
    pub fn name(self) -> &'static str {
        match self {
            WorldTextureFormat::Rgba8 => "rgba8",
            WorldTextureFormat::Bc1 => "bc1",
            WorldTextureFormat::Bc2 => "bc2",
            WorldTextureFormat::Bc3 => "bc3",
            WorldTextureFormat::Bc4 => "bc4",
            WorldTextureFormat::Bc5 => "bc5",
        }
    }

    /// Tightly packed byte size of one mip level of the given dimensions.
    pub fn level_size(self, width: u32, height: u32) -> usize {
        let w = width.max(1) as u64;
        let h = height.max(1) as u64;
        match self.block_bytes() {
            Some(bb) => (w.div_ceil(4) * h.div_ceil(4) * bb as u64) as usize,
            None => (w * h * 4) as usize,
        }
    }
}

/// One material texture uploaded together with a [`WorldMesh`].
///
/// The payload is a tightly packed mip chain: mip 0 (`width` x `height`),
/// then the halved levels down to 1x1, in the format selected by `format`.
#[derive(Clone, Debug, Default)]
pub struct WorldTexture {
    pub width: u32,
    pub height: u32,
    /// Storage format of `data`.
    pub format: WorldTextureFormat,
    /// Number of mip levels stored in `data` (`1` = base level only).
    pub mips: u32,
    /// Tightly packed mip chain payload (RGBA8 rows or BC block rows).
    pub data: std::sync::Arc<Vec<u8>>,
}

impl WorldTexture {
    /// Single-level RGBA8 texture (`width * height * 4` bytes).
    pub fn rgba8(width: u32, height: u32, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            format: WorldTextureFormat::Rgba8,
            mips: 1,
            data: data.into(),
        }
    }

    /// RGBA8 texture with a prebuilt mip chain (`data` holds every level
    /// back to back, base level first).
    pub fn rgba8_with_mips(width: u32, height: u32, mips: u32, data: Vec<u8>) -> Self {
        Self {
            width,
            height,
            format: WorldTextureFormat::Rgba8,
            mips: mips.max(1),
            data: data.into(),
        }
    }

    /// Block-compressed texture (`format` must be a `Bc*` variant) with a
    /// prebuilt mip chain in `data` (base level first).
    pub fn compressed(
        width: u32,
        height: u32,
        format: WorldTextureFormat,
        mips: u32,
        data: Vec<u8>,
    ) -> Self {
        debug_assert!(format.is_compressed(), "not a compressed format: {format:?}");
        Self {
            width,
            height,
            format,
            mips: mips.max(1),
            data: data.into(),
        }
    }

    /// Number of levels a full mip chain of `width` x `height` has.
    pub fn full_mip_count(width: u32, height: u32) -> u32 {
        let max_dim = width.max(height).max(1);
        32 - max_dim.leading_zeros()
    }

    /// Byte size of the stored mip chain.
    pub fn payload_bytes(&self) -> usize {
        self.data.len()
    }

    /// Byte range of mip `level` inside `data` and its dimensions, or `None`
    /// when the level is beyond the stored chain.
    pub fn mip(&self, level: u32) -> Option<(u32, u32, std::ops::Range<usize>)> {
        if level >= self.mips {
            return None;
        }
        let mut offset = 0usize;
        let (mut w, mut h) = (self.width, self.height);
        for l in 0..self.mips {
            let size = self.format.level_size(w, h);
            if l == level {
                let end = offset.checked_add(size)?;
                return Some((w, h, offset..end.min(self.data.len())));
            }
            offset += size;
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }
        None
    }

    /// Expected tightly packed byte size of the stored mip chain.
    pub fn expected_bytes(&self) -> usize {
        let mut total = 0usize;
        let (mut w, mut h) = (self.width, self.height);
        for _ in 0..self.mips.max(1) {
            total += self.format.level_size(w, h);
            w = (w / 2).max(1);
            h = (h / 2).max(1);
        }
        total
    }

    /// Checks dimensions, mip count and payload size.
    pub fn is_valid(&self) -> bool {
        if self.width == 0 || self.height == 0 || self.mips == 0 {
            return false;
        }
        if self.mips > Self::full_mip_count(self.width, self.height) {
            return false;
        }
        if self.format.is_compressed() && self.format.block_bytes().is_none() {
            return false;
        }
        // Block-compressed formats require a base size that is a multiple of
        // the 4x4 block (wgpu validation).
        if self.format.is_compressed() && (self.width % 4 != 0 || self.height % 4 != 0) {
            return false;
        }
        self.data.len() == self.expected_bytes()
    }
}

/// Blend mode of one material batch (X-Ray blender classification).
///
/// `Opaque` and `AlphaTest` are drawn in the opaque pass (depth write on,
/// shadow caster); `AlphaBlend` and `Additive` are drawn after them with
/// depth write off (`AlphaTest` discards texels with base alpha `< 0.5`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WorldBlendMode {
    /// Opaque geometry (default).
    #[default]
    Opaque,
    /// Opaque with alpha-test cutout (`def_aref`, flora leaves).
    AlphaTest,
    /// Straight alpha blending `SrcAlpha / OneMinusSrcAlpha` (water, glass, decals).
    AlphaBlend,
    /// Additive blending `One / One` (glows, light planes).
    Additive,
}

impl WorldBlendMode {
    /// `true` for modes drawn in the transparent pass (no depth write).
    pub fn is_transparent(self) -> bool {
        matches!(self, WorldBlendMode::AlphaBlend | WorldBlendMode::Additive)
    }

    /// Short name (`opaque`, `aref`, `blend`, `additive`).
    pub fn name(self) -> &'static str {
        match self {
            WorldBlendMode::Opaque => "opaque",
            WorldBlendMode::AlphaTest => "aref",
            WorldBlendMode::AlphaBlend => "blend",
            WorldBlendMode::Additive => "additive",
        }
    }

    /// Code passed to the world shader (`MaterialUniform::params.z`).
    pub fn code(self) -> f32 {
        match self {
            WorldBlendMode::Opaque => 0.0,
            WorldBlendMode::AlphaTest => 1.0,
            WorldBlendMode::AlphaBlend => 2.0,
            WorldBlendMode::Additive => 3.0,
        }
    }
}

/// Channel layout of a X-Ray bump / normal-map texture (THM `bump_name`).
///
/// X-Ray bump maps store the tangent-space normal in the "swizzled" channel
/// order `normal = (x, y, z)` = `(alpha-or-red, blue, green)` — the X-Ray
/// unpack is `Nu.wzy`; z is reconstructed in the shader.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum WorldBumpEncoding {
    /// DXT1 / uncompressed bump: `x = R`, `y = B` (z reconstructed).
    #[default]
    Rgb,
    /// DXT3 / DXT5 bump: `x = A`, `y = B` (z reconstructed).
    Alpha,
    /// Two-channel normal map (BC5 / ATI2): `x = R`, `y = G` (z reconstructed).
    TwoChannel,
}

impl WorldBumpEncoding {
    /// Code passed to the world shader (`MaterialUniform::params2.y`).
    pub fn code(self) -> f32 {
        match self {
            WorldBumpEncoding::Rgb => 1.0,
            WorldBumpEncoding::Alpha => 2.0,
            WorldBumpEncoding::TwoChannel => 3.0,
        }
    }

    /// Short name (`rgb`, `alpha`, `two-channel`).
    pub fn name(self) -> &'static str {
        match self {
            WorldBumpEncoding::Rgb => "rgb",
            WorldBumpEncoding::Alpha => "alpha",
            WorldBumpEncoding::TwoChannel => "two-channel",
        }
    }
}

/// "No texture" sentinel of the optional [`MaterialBatch`] texture slots.
pub const WORLD_NO_TEXTURE: u32 = u32::MAX;

/// One material batch of a [`WorldMesh`]: an index range drawn with a base
/// texture out of the texture list passed together with the mesh, plus the
/// optional lightmap / detail slots and the blend mode.
///
/// Batches of one level may cover the shared index buffer in any order; the
/// renderer keeps the given order (callers normally sort them by `texture`
/// and lay their index ranges out contiguously per material). Batches must
/// cover the index buffer with disjoint ranges: view draw ranges
/// ([`WorldDrawRange`]) are resolved to their material through the batch
/// that contains them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MaterialBatch {
    /// First index (element of [`WorldMesh::indices`]) of this batch.
    pub index_start: u32,
    /// Number of indices of this batch (a multiple of 3 for triangle lists).
    pub index_count: u32,
    /// Index into the texture list passed with the mesh (base diffuse texture).
    pub texture: u32,
    /// Index of the static lightmap texture (`lmap#<sector>_1`), or
    /// [`WORLD_NO_TEXTURE`] when the material is not lightmapped.
    pub lightmap: u32,
    /// Index of the lightmap's second page (`lmap#<sector>_2`: hemisphere
    /// occlusion in alpha, static sun mask in green; X-Ray `s_hemi`), or
    /// [`WORLD_NO_TEXTURE`].
    pub hemi: u32,
    /// Index of the detail texture (THM `detail_name`), or [`WORLD_NO_TEXTURE`].
    pub detail: u32,
    /// UV multiplier of the detail texture (THM `detail_scale`); `<= 0` = off.
    pub detail_scale: f32,
    /// Blend mode of the batch ([`WorldBlendMode::Opaque`] by default).
    pub blend: WorldBlendMode,
    /// `true` = sample the lightmap with the base UV instead of `lm_uv`
    /// (terrain lightmaps, which share the terrain UV tiling).
    pub lightmap_base_uv: bool,
    /// Index of the bump / normal map texture (THM `bump_name` or
    /// `ext_normal_map_name`), or [`WORLD_NO_TEXTURE`] when the material has
    /// none (PBR-lite off: the shader only lights with the vertex normal).
    pub bump: u32,
    /// Normal-map perturbation strength (`0` = no bump; THM bump mode used).
    pub bump_strength: f32,
    /// Channel layout of [`MaterialBatch::bump`].
    pub bump_encoding: WorldBumpEncoding,
    /// Blinn-Phong specular weight (`0` = no specular; THM `material_weight`).
    pub specular: f32,
    /// Blinn-Phong specular exponent (THM `material` class; e.g. `8..96`).
    pub gloss: f32,
    /// `true` = X-Ray water material (`effects\water` blender, wave 20B):
    /// drawn in the transparent pass with the water shader (sky reflection,
    /// scrolling normal map, fresnel, rain ripples). Ignored while the
    /// renderer water branch is off (`--no-water` / `set_water(false)`).
    pub water: bool,
    /// A living deciduous cutout eligible for seasonal visual changes.
    pub seasonal_leaves: bool,
    /// Additional deciduous material response when winter branches are enabled.
    pub winter_leaves: WinterLeaves,
    /// A canopy cutout authored with the X-Ray leaf-wave shader.
    pub tree_wind: bool,
}

impl Default for MaterialBatch {
    fn default() -> Self {
        Self {
            index_start: 0,
            index_count: 0,
            texture: 0,
            lightmap: WORLD_NO_TEXTURE,
            hemi: WORLD_NO_TEXTURE,
            detail: WORLD_NO_TEXTURE,
            detail_scale: 1.0,
            blend: WorldBlendMode::Opaque,
            lightmap_base_uv: false,
            bump: WORLD_NO_TEXTURE,
            bump_strength: 0.0,
            bump_encoding: WorldBumpEncoding::Rgb,
            specular: 0.0,
            gloss: 8.0,
            water: false,
            seasonal_leaves: false,
            winter_leaves: WinterLeaves::None,
            tree_wind: false,
        }
    }
}

/// Profile of an alpha-tested deciduous material.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(usize)]
pub enum WinterLeaves {
    #[default]
    None,
    Tree,
    Shrub,
    Distant,
}

impl MaterialBatch {
    /// Checks that the range lies inside an index buffer of `index_len`
    /// indices and points at an existing texture of `texture_count` (the
    /// base texture; optional slots are checked by [`Self::has_valid_slots`]).
    pub fn is_valid_for(&self, index_len: usize, texture_count: usize) -> bool {
        self.index_count > 0
            && (self.index_start as usize) + (self.index_count as usize) <= index_len
            && (self.texture as usize) < texture_count
    }

    /// Checks the optional lightmap / detail slots against `texture_count`
    /// (`WORLD_NO_TEXTURE` is always valid) and the finite detail scale.
    pub fn has_valid_slots(&self, texture_count: usize) -> bool {
        (self.lightmap == WORLD_NO_TEXTURE || (self.lightmap as usize) < texture_count)
            && (self.hemi == WORLD_NO_TEXTURE || (self.hemi as usize) < texture_count)
            && (self.detail == WORLD_NO_TEXTURE || (self.detail as usize) < texture_count)
            && (self.bump == WORLD_NO_TEXTURE || (self.bump as usize) < texture_count)
            && self.detail_scale.is_finite()
            && self.bump_strength.is_finite()
            && self.bump_strength >= 0.0
            && self.specular.is_finite()
            && self.specular >= 0.0
            && self.gloss.is_finite()
    }
}

/// One visible index range of the uploaded world mesh for a single view
/// (`R-1` frustum culling): a drawable sub-range of a material batch drawn
/// with `textures[texture]`.
///
/// Unlike [`MaterialBatch`] (one range per base texture, the full batch) a
/// view may draw several disjoint ranges of one batch and skip invisible
/// geometry entirely; the list is passed to [`crate::Renderer::set_world_view_ranges`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WorldDrawRange {
    /// First index (element of [`WorldMesh::indices`]) of this range.
    pub index_start: u32,
    /// Number of indices of this range (a multiple of 3 for triangle lists).
    pub index_count: u32,
    /// Index into the texture list passed with the mesh.
    pub texture: u32,
}

impl WorldDrawRange {
    /// Checks that the range lies inside an index buffer of `index_len`
    /// indices and points at an existing texture of `texture_count`.
    pub fn is_valid_for(&self, index_len: usize, texture_count: usize) -> bool {
        self.index_count > 0
            && (self.index_start as usize) + (self.index_count as usize) <= index_len
            && (self.texture as usize) < texture_count
    }
}

/// Summary of what the renderer uploaded for the world mesh.
#[derive(Clone, Debug, Default)]
pub struct WorldStats {
    pub vertices: u32,
    pub indices: u32,
    pub triangles: u32,
    /// Size of the largest uploaded material texture (the "primary" one).
    pub texture_width: u32,
    pub texture_height: u32,
    /// Number of distinct material textures uploaded for this mesh.
    pub textures: u32,
    /// Total texture payload uploaded across all mips and textures, in bytes.
    pub texture_bytes: u64,
    /// Total mip levels uploaded across all textures.
    pub texture_mips: u32,
    /// Number of uploaded textures stored in a block-compressed format.
    pub compressed_textures: u32,
    /// Number of material batches (one draw call per batch and view).
    pub batches: u32,
}

/// Camera focus of a scene: a world-space centre and its characteristic radius
/// (halved AABB diagonal). Used to place / animate the render views.
#[derive(Clone, Copy, Debug)]
pub struct ViewFocus {
    pub center: Vec3,
    pub radius: f32,
}

impl Default for ViewFocus {
    fn default() -> Self {
        // Test scene: cube cluster around the origin.
        Self {
            center: Vec3::new(0.0, 1.2, 0.0),
            radius: 8.5,
        }
    }
}

impl ViewFocus {
    /// Builds a focus from `[min_x, min_y, min_z, max_x, max_y, max_z]`.
    pub fn from_aabb(aabb: [f32; 6]) -> Self {
        let min = Vec3::new(aabb[0], aabb[1], aabb[2]);
        let max = Vec3::new(aabb[3], aabb[4], aabb[5]);
        let center = (min + max) * 0.5;
        let radius = ((max - min).length() * 0.5).max(1.0);
        Self { center, radius }
    }

    /// `true` when the centre and radius are finite and non-degenerate.
    pub fn is_valid(&self) -> bool {
        self.center.is_finite() && self.radius.is_finite() && self.radius > 0.001
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mesh_aabb_and_counts() {
        let mesh = WorldMesh {
            vertices: vec![
                // vertex 0: pos(1,2,3) uv(0,0) normal(0,1,0) lm_uv(0,0)
                1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
                // vertex 1: pos(-4,5,0.5) uv(1,1) normal(0,0,1) lm_uv(0.5,0.25)
                -4.0, 5.0, 0.5, 1.0, 1.0, 0.0, 0.0, 1.0, 0.5, 0.25,
            ],
            indices: vec![0, 1, 0],
        };
        assert_eq!(WORLD_VERTEX_FLOATS, 10);
        assert_eq!(WORLD_VERTEX_STRIDE as usize, WORLD_VERTEX_FLOATS * 4);
        assert_eq!(mesh.vertex_count(), 2);
        assert_eq!(mesh.triangle_count(), 1);
        assert!(!mesh.is_empty());
        assert_eq!(mesh.aabb(), Some([-4.0, 2.0, 0.5, 1.0, 5.0, 3.0]));
    }

    #[test]
    fn empty_mesh_and_focus() {
        let mesh = WorldMesh::default();
        assert!(mesh.is_empty());
        assert!(mesh.aabb().is_none());
        let f = ViewFocus::from_aabb([-1.0, -2.0, -3.0, 3.0, 2.0, 1.0]);
        assert_eq!(f.center, Vec3::new(1.0, 0.0, -1.0));
        assert!(f.is_valid());
        assert!(ViewFocus::default().is_valid());
    }

    #[test]
    fn texture_validity() {
        let ok = WorldTexture::rgba8(2, 2, vec![0u8; 16]);
        assert!(ok.is_valid());
        let bad = WorldTexture::rgba8(2, 2, vec![0u8; 15]);
        assert!(!bad.is_valid());
        // A full RGBA8 chain of 2x2: 16 + 4 = 20 bytes, 2 mips.
        let chained = WorldTexture::rgba8_with_mips(2, 2, 2, vec![0u8; 20]);
        assert!(chained.is_valid());
        assert_eq!(chained.mip(0), Some((2, 2, 0..16)));
        assert_eq!(chained.mip(1), Some((1, 1, 16..20)));
        assert_eq!(chained.mip(2), None);
        assert!(!WorldTexture::rgba8_with_mips(2, 2, 2, vec![0u8; 19]).is_valid());
    }

    #[test]
    fn compressed_texture_validity_and_mips() {
        // 8x8 BC1: base 32 bytes + 4x4 (8) + 2x2 (8) + 1x1 (8) = 56 bytes.
        let bc1 = WorldTexture::compressed(8, 8, WorldTextureFormat::Bc1, 4, vec![0u8; 56]);
        assert!(bc1.is_valid());
        assert_eq!(WorldTextureFormat::Bc1.rhi_format(), gwe_rhi::Format::Bc1RgbaUnorm);
        assert_eq!(WorldTextureFormat::Bc5.rhi_format(), gwe_rhi::Format::Bc5Unorm);
        assert_eq!(WorldTextureFormat::Bc3.level_size(8, 8), 64);
        assert_eq!(WorldTextureFormat::Bc1.level_size(8, 8), 32);
        assert_eq!(WorldTextureFormat::Bc4.level_size(3, 5), 2 * 8);
        assert_eq!(WorldTextureFormat::Rgba8.level_size(8, 8), 256);
        assert_eq!(bc1.mip(0), Some((8, 8, 0..32)));
        assert_eq!(bc1.mip(1), Some((4, 4, 32..40)));
        assert_eq!(bc1.mip(3), Some((1, 1, 48..56)));
        assert_eq!(bc1.mip(4), None);
        // Missing bytes / too many mips / zero dims are all invalid.
        assert!(!WorldTexture::compressed(8, 8, WorldTextureFormat::Bc1, 4, vec![0u8; 55]).is_valid());
        assert!(!WorldTexture::compressed(8, 8, WorldTextureFormat::Bc1, 5, vec![0u8; 64]).is_valid());
        assert!(!WorldTexture::compressed(0, 8, WorldTextureFormat::Bc1, 1, vec![0u8; 0]).is_valid());
        assert!(!WorldTexture {
            width: 8,
            height: 8,
            format: WorldTextureFormat::Bc1,
            mips: 0,
            data: vec![0u8; 32].into(),
        }
        .is_valid());
        // Non-square chain: 8x4 BC3 -> 32 + 16 + 16 + 16 = 80 bytes.
        let bc3 = WorldTexture::compressed(8, 4, WorldTextureFormat::Bc3, 4, vec![0u8; 80]);
        assert!(bc3.is_valid(), "expected 80 bytes, got {}", bc3.expected_bytes());
        assert_eq!(bc3.mip(1), Some((4, 2, 32..48)));
        assert_eq!(bc3.mip(2), Some((2, 1, 48..64)));
        assert_eq!(bc3.mip(3), Some((1, 1, 64..80)));
        assert!(WorldTextureFormat::Bc1.is_compressed());
        assert!(!WorldTextureFormat::Rgba8.is_compressed());
        assert_eq!(WorldTextureFormat::Bc1.block_bytes(), Some(8));
        assert_eq!(WorldTextureFormat::Bc3.block_bytes(), Some(16));
        assert_eq!(WorldTextureFormat::Rgba8.block_bytes(), None);
        assert_eq!(WorldTexture::full_mip_count(8, 4), 4);
        assert_eq!(WorldTexture::full_mip_count(1, 1), 1);
    }

    #[test]
    fn material_batch_ranges() {
        let b = MaterialBatch {
            index_start: 6,
            index_count: 12,
            texture: 1,
            ..Default::default()
        };
        assert!(b.is_valid_for(18, 2));
        assert!(b.has_valid_slots(2), "optional slots unset are valid");
        assert_eq!(b.blend, WorldBlendMode::Opaque);
        assert_eq!(b.lightmap, WORLD_NO_TEXTURE);
        assert_eq!(b.detail, WORLD_NO_TEXTURE);
        assert!(!b.is_valid_for(17, 2), "range past the index buffer");
        assert!(!b.is_valid_for(18, 1), "texture index out of range");
        let empty = MaterialBatch {
            index_start: 0,
            index_count: 0,
            texture: 0,
            ..Default::default()
        };
        assert!(!empty.is_valid_for(18, 2), "empty batch is invalid");
        // Optional slots are range-checked against the texture list.
        let lm = MaterialBatch {
            lightmap: 4,
            ..b
        };
        assert!(lm.has_valid_slots(5));
        assert!(!lm.has_valid_slots(4));
        let dt = MaterialBatch {
            detail: 9,
            ..b
        };
        assert!(!dt.has_valid_slots(2));
        let bad_scale = MaterialBatch {
            detail_scale: f32::NAN,
            ..b
        };
        assert!(!bad_scale.has_valid_slots(2));
    }

    #[test]
    fn blend_modes_classify_and_encode() {
        assert!(!WorldBlendMode::Opaque.is_transparent());
        assert!(!WorldBlendMode::AlphaTest.is_transparent());
        assert!(WorldBlendMode::AlphaBlend.is_transparent());
        assert!(WorldBlendMode::Additive.is_transparent());
        assert_eq!(WorldBlendMode::default(), WorldBlendMode::Opaque);
        assert_eq!(WorldBlendMode::default().name(), "opaque");
        let codes: Vec<f32> = [
            WorldBlendMode::Opaque,
            WorldBlendMode::AlphaTest,
            WorldBlendMode::AlphaBlend,
            WorldBlendMode::Additive,
        ]
        .iter()
        .map(|m| m.code())
        .collect();
        assert_eq!(codes, vec![0.0, 1.0, 2.0, 3.0]);
        assert_eq!(codes, vec![0.0, 1.0, 2.0, 3.0]);
    }

    #[test]
    fn material_batch_pbr_lite_slots_default_off_and_validate() {
        let d = MaterialBatch::default();
        assert_eq!(d.bump, WORLD_NO_TEXTURE);
        assert_eq!(d.bump_strength, 0.0);
        assert_eq!(d.bump_encoding, WorldBumpEncoding::Rgb);
        assert_eq!(d.specular, 0.0);
        assert!(d.gloss > 0.0);
        assert!(d.has_valid_slots(1));
        let encs = [
            WorldBumpEncoding::Rgb,
            WorldBumpEncoding::Alpha,
            WorldBumpEncoding::TwoChannel,
        ];
        assert_eq!(encs.map(|e| e.code()), [1.0, 2.0, 3.0]);
        assert_eq!(
            encs.map(|e| e.name()),
            ["rgb", "alpha", "two-channel"]
        );
        let with_bump = MaterialBatch {
            bump: 2,
            bump_strength: 1.0,
            bump_encoding: WorldBumpEncoding::Alpha,
            specular: 0.5,
            gloss: 24.0,
            ..d
        };
        assert!(with_bump.has_valid_slots(3));
        assert!(!with_bump.has_valid_slots(2), "bump slot out of range");
        assert!(!MaterialBatch { bump_strength: -1.0, ..with_bump }.has_valid_slots(3));
        assert!(!MaterialBatch { specular: f32::NAN, ..with_bump }.has_valid_slots(3));
        assert!(!MaterialBatch { gloss: f32::INFINITY, ..with_bump }.has_valid_slots(3));
    }
}
