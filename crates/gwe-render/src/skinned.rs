//! CPU-side payloads for skinned (skeleton-bound) meshes and the per-instance
//! skinning data the renderer uploads.
//!
//! `gwe-render` does not depend on the animation layer (`gwe-anim`): the app
//! decodes the model vertices into [`SkinnedMesh`], samples clips, computes the
//! per-bone skin matrices and hands them to
//! [`crate::Renderer::set_skinned_instances`]. The GPU does the vertex
//! skinning (4 influences per vertex, palette in a read-only storage buffer).

use glam::Mat4;

/// Influences per vertex (bone index + weight pairs stored in each vertex).
pub const SKIN_MAX_INFLUENCES: usize = 4;
/// Upper bound of bones in one palette (covers X-Ray characters; >= 64).
pub const SKIN_MAX_BONES: usize = 256;
/// Size in bytes of one packed vertex uploaded to the GPU:
/// `pos(3 f32) uv(2 f32) normal(3 f32) bones(4 u32) weights(4 f32)` = 64 bytes.
pub const SKIN_VERTEX_STRIDE: u32 = 64;
/// Size in bytes of one skin matrix in the palette storage buffer.
pub const SKIN_MATRIX_BYTES: usize = 64;
/// Conservative limit of one GPU buffer of the skinned payloads: the wgpu
/// default `max_buffer_size` (256 MiB). The renderer asks the adapter for its
/// real `max_buffer_size`, but a payload that does not fit this conservative
/// limit is rejected before any GPU buffer is created instead of failing deep
/// inside the RHI.
pub const SKIN_MAX_BUFFER_BYTES: u64 = 256 * 1024 * 1024;
/// Conservative limit of one storage-buffer binding: the wgpu default
/// `max_storage_buffer_binding_size` (128 MiB), which the renderer keeps when
/// it requests the device. The batched skinning palettes and instances are
/// bound as one read-only storage buffer each, so their capacity must stay
/// within this limit (44 620 full 47-bone poses).
pub const SKIN_MAX_STORAGE_BINDING_BYTES: u64 = 128 * 1024 * 1024;
/// Size in bytes of one batched instance record (`model: mat4` + `tint:
/// vec4`, matching the WGSL `BatchInstance` layout).
pub const SKIN_INSTANCE_BYTES: u64 = 80;
/// Alignment in bytes of the skinned GPU buffers: the palette and instance
/// records are multiples of 16 and a storage-buffer binding size must be a
/// multiple of 4.
pub const SKIN_BUFFER_ALIGN: u64 = 16;

/// One vertex of a skinned mesh, in bind-pose model space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkinnedVertex {
    pub position: [f32; 3],
    pub uv: [f32; 2],
    pub normal: [f32; 3],
    /// Bone indices into the instance's skinning palette (0-based).
    pub bones: [u16; 4],
    /// Influence weights (normalized on upload; a zero sum falls back to
    /// full weight on bone 0).
    pub weights: [f32; 4],
}

impl Default for SkinnedVertex {
    fn default() -> Self {
        Self {
            position: [0.0; 3],
            uv: [0.0; 2],
            normal: [0.0, 1.0, 0.0],
            bones: [0; 4],
            weights: [1.0, 0.0, 0.0, 0.0],
        }
    }
}

/// Skinned mesh geometry uploaded once and drawn for every instance.
#[derive(Clone, Debug, Default)]
pub struct SkinnedMesh {
    pub vertices: Vec<SkinnedVertex>,
    /// Triangle list indices (u32).
    pub indices: Vec<u32>,
    /// Number of bones the vertex bone indices refer to (palette size).
    pub bone_count: u32,
}

/// Material flags of the skinned mesh set by
/// [`crate::Renderer::set_skinned_mesh`], applied through
/// [`crate::Renderer::set_skinned_material`].
///
/// The default (`alpha_test = false`) keeps the skinned draws on the
/// depth-only shadow pipelines (no fragment stage, no material texture
/// fetch), so existing frames stay bit-identical. With `alpha_test = true`
/// the shadow pass routes the skinned casters to the cutout pipelines
/// (`shadow_alpha_skinned*.wgsl`: the same skinning vertex stage plus a
/// fragment stage that samples the skinned mesh's albedo texture and
/// `discard`s below alpha 0.5, like the world alpha-test shadow path), so
/// cutout skinned materials (e.g. NPC strips with alpha holes) stop casting
/// solid blobs. The scene colour pass is unchanged: the flag only affects
/// the shadow casters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct SkinnedMaterial {
    /// Alpha-tested (cutout) shadow caster: sample the skinned albedo
    /// texture in the shadow fragment stage and discard below alpha 0.5.
    pub alpha_test: bool,
}

impl SkinnedMaterial {
    /// Opaque material (the default): depth-only shadow casters.
    pub const fn opaque() -> Self {
        Self { alpha_test: false }
    }

    /// Alpha-tested (cutout) shadow caster.
    pub const fn alpha_test() -> Self {
        Self { alpha_test: true }
    }

    /// Alias of [`SkinnedMaterial::opaque`].
    pub const fn new() -> Self {
        Self::opaque()
    }

    /// Builder-style flag setter (`SkinnedMaterial::new().with_alpha_test(true)`).
    pub const fn with_alpha_test(mut self, alpha_test: bool) -> Self {
        self.alpha_test = alpha_test;
        self
    }
}

/// Checked GPU buffer sizes of one skinned mesh (R5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SkinnedBufferPlan {
    /// Vertex count (fits `u32`).
    pub vertices: u32,
    /// Index count (fits `u32`, a multiple of 3).
    pub indices: u32,
    /// Palette size in bones.
    pub bones: u32,
    /// Packed vertex buffer size in bytes.
    pub vertex_bytes: u64,
    /// Index buffer size in bytes (`u32` indices).
    pub index_bytes: u64,
    /// Palette storage buffer size in bytes.
    pub palette_bytes: u64,
}

/// Validates the mesh counts and computes its GPU buffer sizes with checked
/// arithmetic (R5): vertices / indices must fit `u32`, the buffers must fit
/// [`SKIN_MAX_BUFFER_BYTES`], the palette must be aligned to
/// [`SKIN_BUFFER_ALIGN`] and fit [`SKIN_MAX_STORAGE_BINDING_BYTES`]. Pure
/// arithmetic — callers can check the limits without allocating the mesh.
pub fn skin_buffer_plan(
    vertices: usize,
    indices: usize,
    bones: u32,
) -> Result<SkinnedBufferPlan, String> {
    if vertices == 0 {
        return Err("skinned mesh has no vertices".to_string());
    }
    if vertices > u32::MAX as usize {
        return Err(format!(
            "skinned mesh has {vertices} vertices, an index buffer addresses at most {} (u32)",
            u32::MAX
        ));
    }
    if indices < 3 || indices % 3 != 0 {
        return Err(format!(
            "skinned mesh index count {indices} is not a positive multiple of 3"
        ));
    }
    if indices > u32::MAX as usize {
        return Err(format!(
            "skinned mesh has {indices} indices, the limit is {} (u32)",
            u32::MAX
        ));
    }
    if bones == 0 {
        return Err("skinned mesh bone_count is 0".to_string());
    }
    if bones as usize > SKIN_MAX_BONES {
        return Err(format!(
            "skinned mesh has {bones} bones, the limit is {SKIN_MAX_BONES}"
        ));
    }
    let vertex_bytes = (vertices as u64)
        .checked_mul(SKIN_VERTEX_STRIDE as u64)
        .ok_or_else(|| {
            format!("skinned vertex buffer size overflows: {vertices} x {SKIN_VERTEX_STRIDE} bytes")
        })?;
    let index_bytes = (indices as u64)
        .checked_mul(4)
        .ok_or_else(|| format!("skinned index buffer size overflows: {indices} x 4 bytes"))?;
    let palette_bytes = (bones as u64)
        .checked_mul(SKIN_MATRIX_BYTES as u64)
        .ok_or_else(|| {
            format!(
                "skinned palette size overflows: {bones} x {SKIN_MATRIX_BYTES} bytes"
            )
        })?;
    if vertex_bytes > SKIN_MAX_BUFFER_BYTES {
        return Err(format!(
            "skinned vertex buffer is {vertex_bytes} bytes ({vertices} vertices x {SKIN_VERTEX_STRIDE}), the buffer limit is {SKIN_MAX_BUFFER_BYTES} bytes ({} vertices max)",
            SKIN_MAX_BUFFER_BYTES / SKIN_VERTEX_STRIDE as u64
        ));
    }
    if index_bytes > SKIN_MAX_BUFFER_BYTES {
        return Err(format!(
            "skinned index buffer is {index_bytes} bytes ({indices} indices), the buffer limit is {SKIN_MAX_BUFFER_BYTES} bytes ({} indices max)",
            SKIN_MAX_BUFFER_BYTES / 4
        ));
    }
    if palette_bytes % SKIN_BUFFER_ALIGN != 0 {
        return Err(format!(
            "skinned palette is {palette_bytes} bytes, not a multiple of the {SKIN_BUFFER_ALIGN}-byte binding alignment"
        ));
    }
    if palette_bytes > SKIN_MAX_STORAGE_BINDING_BYTES {
        return Err(format!(
            "skinned palette is {palette_bytes} bytes, the storage-buffer binding limit is {SKIN_MAX_STORAGE_BINDING_BYTES} bytes"
        ));
    }
    Ok(SkinnedBufferPlan {
        vertices: vertices as u32,
        indices: indices as u32,
        bones,
        vertex_bytes,
        index_bytes,
        palette_bytes,
    })
}

/// Checked sizes in bytes of the batched skinned storage buffers (R5):
/// `instances` poses of a mesh with `bones` bones need one instance buffer
/// (`instances * SKIN_INSTANCE_BYTES`) and one palette buffer
/// (`instances * bones * SKIN_MATRIX_BYTES`). Both are bound as a single
/// read-only storage buffer, so each must fit
/// [`SKIN_MAX_STORAGE_BINDING_BYTES`]. Returns `(instance_bytes,
/// palette_bytes)`; every product is checked, a request past the limit is a
/// plain error (the caller never asks the RHI for an impossible buffer).
pub fn skin_batch_bytes(instances: usize, bones: u32) -> Result<(u64, u64), String> {
    if bones == 0 {
        return Err("skinned batch: the mesh has no bones (bone_count 0)".to_string());
    }
    if bones as usize > SKIN_MAX_BONES {
        return Err(format!(
            "skinned batch: {bones} bones, the limit is {SKIN_MAX_BONES}"
        ));
    }
    let n = instances as u64;
    let instance_bytes = n.checked_mul(SKIN_INSTANCE_BYTES).ok_or_else(|| {
        format!(
            "skinned batch instance storage overflows: {instances} x {SKIN_INSTANCE_BYTES} bytes"
        )
    })?;
    let per_pose = bones as u64 * SKIN_MATRIX_BYTES as u64;
    let palette_bytes = n
        .checked_mul(bones as u64)
        .and_then(|v| v.checked_mul(SKIN_MATRIX_BYTES as u64))
        .ok_or_else(|| {
            format!(
                "skinned batch palette storage overflows: {instances} x {bones} x {SKIN_MATRIX_BYTES} bytes"
            )
        })?;
    if instance_bytes > SKIN_MAX_STORAGE_BINDING_BYTES {
        return Err(format!(
            "skinned batch of {instances} instances needs {instance_bytes} bytes of instance storage, the storage-buffer binding limit is {SKIN_MAX_STORAGE_BINDING_BYTES} bytes ({} instances max)",
            SKIN_MAX_STORAGE_BINDING_BYTES / SKIN_INSTANCE_BYTES
        ));
    }
    if palette_bytes > SKIN_MAX_STORAGE_BINDING_BYTES {
        return Err(format!(
            "skinned batch of {instances} instances needs {palette_bytes} bytes of palette storage ({per_pose} bytes per pose), the storage-buffer binding limit is {SKIN_MAX_STORAGE_BINDING_BYTES} bytes ({} poses max)",
            SKIN_MAX_STORAGE_BINDING_BYTES / per_pose
        ));
    }
    Ok((instance_bytes, palette_bytes))
}

/// Grows a persistent skinned GPU buffer capacity inside `limit`: doubles the
/// current capacity, never returns less than `needed`, rounds up to
/// [`SKIN_BUFFER_ALIGN`] and never exceeds `limit`. Returns `None` when
/// `needed` is zero or does not fit `limit`. A shrinking demand keeps the
/// current capacity (no reallocation: the buffer never shrinks after a peak).
pub fn grow_skinned_capacity(needed: u64, current: u64, limit: u64) -> Option<u64> {
    if needed == 0 || needed > limit {
        return None;
    }
    let doubled = current.saturating_mul(2);
    let next = doubled.max(needed).max(SKIN_BUFFER_ALIGN);
    let next = next.checked_next_multiple_of(SKIN_BUFFER_ALIGN)?;
    Some(next.min(limit))
}

/// Why an instance skinning palette was rejected before upload (R6).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteError {
    /// The mesh palette is empty (`bone_count == 0`): no bone is addressable.
    NoBones,
    /// The instance palette is empty: every bone index would silently fall
    /// back to the identity matrix.
    Empty,
    /// The instance palette has more matrices than [`SKIN_MAX_BONES`].
    TooLong { matrices: usize },
}

impl PaletteError {
    /// Human-readable message with the caller's context (`skinned instance
    /// 3`, `hud body instance`).
    pub fn message(&self, what: &str) -> String {
        match self {
            PaletteError::NoBones => format!("{what}: the mesh has no bones (bone_count 0)"),
            PaletteError::Empty => format!(
                "{what}: the skinning palette is empty, every bone index would silently fall back to the identity matrix"
            ),
            PaletteError::TooLong { matrices } => format!(
                "{what}: {matrices} palette matrices, the limit is {SKIN_MAX_BONES}"
            ),
        }
    }
}

impl std::fmt::Display for PaletteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message("skinned instance"))
    }
}

/// Validates the bone addressing of one instance palette before it is
/// uploaded (R6): the mesh's vertices reference bones `0..bone_count`, so a
/// zero-sized mesh palette, an empty instance palette or one longer than
/// [`SKIN_MAX_BONES`] is an error. A shorter palette is padded with the
/// identity and a longer one truncated to `bone_count`, as documented on
/// [`SkinnedInstance::skin`]. O(1) — safe to call for every instance every
/// frame.
pub fn check_skin_palette(skin: &[Mat4], bone_count: u32) -> Result<(), PaletteError> {
    if bone_count == 0 {
        return Err(PaletteError::NoBones);
    }
    if skin.is_empty() {
        return Err(PaletteError::Empty);
    }
    if skin.len() > SKIN_MAX_BONES {
        return Err(PaletteError::TooLong {
            matrices: skin.len(),
        });
    }
    Ok(())
}

impl SkinnedMesh {
    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }

    pub fn triangle_count(&self) -> usize {
        self.indices.len() / 3
    }

    pub fn is_empty(&self) -> bool {
        self.vertices.is_empty() || self.indices.len() < 3
    }

    /// Checked GPU buffer sizes of this mesh (see [`skin_buffer_plan`]).
    pub fn buffer_plan(&self) -> Result<SkinnedBufferPlan, String> {
        skin_buffer_plan(self.vertices.len(), self.indices.len(), self.bone_count)
    }

    /// Checks the payload before it is uploaded to the GPU: counts and buffer
    /// sizes (R5, see [`skin_buffer_plan`]), index range and the bone
    /// addressing of every vertex against the palette size (R6: a zero
    /// `bone_count` or a bone index at/past `bone_count` is an error).
    pub fn validate(&self) -> Result<(), String> {
        self.buffer_plan()?;
        let bones = self.bone_count as usize;
        let vcount = self.vertices.len() as u32;
        if let Some(&bad) = self.indices.iter().find(|&&i| i >= vcount) {
            return Err(format!(
                "skinned mesh index {bad} is out of range ({} vertices)",
                self.vertices.len()
            ));
        }
        for (vi, v) in self.vertices.iter().enumerate() {
            if !(v.position.iter().all(|c| c.is_finite())
                && v.normal.iter().all(|c| c.is_finite())
                && v.uv.iter().all(|c| c.is_finite())
                && v.weights.iter().all(|c| c.is_finite()))
            {
                return Err(format!("skinned mesh vertex {vi} has non-finite data"));
            }
            for b in v.bones {
                if b as usize >= bones {
                    return Err(format!(
                        "skinned mesh vertex {vi} references bone {b}, bone_count is {bones}"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Interleaved GPU vertex bytes (64 bytes per vertex, see
    /// [`SKIN_VERTEX_STRIDE`]).
    ///
    /// Bone ids become `u32`; weights are normalized to sum 1 (a zero sum
    /// becomes full weight on bone 0).
    pub fn pack_vertices(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.vertices.len() * SKIN_VERTEX_STRIDE as usize);
        Self::append_vertices(&self.vertices, &mut out);
        out
    }

    /// Ask for the next allowance before packing, so cancellation also stops
    /// the CPU work. Reuse one chunk of scratch (minimum one vertex).
    pub(crate) fn write_packed_vertices<E>(
        &self,
        chunk_bytes: usize,
        mut charge: impl FnMut(usize) -> Result<(), E>,
        mut write: impl FnMut(u64, &[u8]),
    ) -> Result<(), E> {
        let stride = SKIN_VERTEX_STRIDE as usize;
        let per_chunk = (chunk_bytes / stride).max(1);
        let mut staging = Vec::new();
        let mut offset = 0;
        for vertices in self.vertices.chunks(per_chunk) {
            let len = vertices.len() * stride;
            charge(len.min(chunk_bytes))?;
            staging.clear();
            staging.reserve_exact(len);
            Self::append_vertices(vertices, &mut staging);
            // A sub-vertex allowance needs one vertex of scratch and
            // separate admissions for the remaining parts of that vertex.
            for (i, part) in staging.chunks(chunk_bytes).enumerate() {
                if i != 0 {
                    charge(part.len())?;
                }
                write(offset, part);
                offset += part.len() as u64;
            }
        }
        Ok(())
    }

    fn append_vertices(vertices: &[SkinnedVertex], out: &mut Vec<u8>) {
        for v in vertices {
            for c in v.position {
                out.extend_from_slice(&c.to_le_bytes());
            }
            for c in v.uv {
                out.extend_from_slice(&c.to_le_bytes());
            }
            for c in v.normal {
                out.extend_from_slice(&c.to_le_bytes());
            }
            for b in v.bones {
                out.extend_from_slice(&(b as u32).to_le_bytes());
            }
            let mut w = v.weights;
            let sum: f32 = w.iter().sum();
            if sum > 1e-6 {
                for c in &mut w {
                    *c /= sum;
                }
            } else {
                w = [1.0, 0.0, 0.0, 0.0];
            }
            for c in w {
                out.extend_from_slice(&c.to_le_bytes());
            }
        }
    }

    /// Bounds of the bind-pose vertices as `[min_x, min_y, min_z, max_x, max_y, max_z]`.
    pub fn aabb(&self) -> Option<[f32; 6]> {
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        let mut any = false;
        for v in &self.vertices {
            if !(v.position[0].is_finite() && v.position[1].is_finite() && v.position[2].is_finite())
            {
                continue;
            }
            any = true;
            for c in 0..3 {
                min[c] = min[c].min(v.position[c]);
                max[c] = max[c].max(v.position[c]);
            }
        }
        if any {
            Some([min[0], min[1], min[2], max[0], max[1], max[2]])
        } else {
            None
        }
    }
}

/// Per-instance skinning update handed to
/// [`crate::Renderer::set_skinned_instances`].
#[derive(Clone, Copy, Debug)]
pub struct SkinnedInstance<'a> {
    /// Instance transform (model space -> world).
    pub model: Mat4,
    /// Linear RGBA tint multiplied into the albedo (alpha ignored).
    pub tint: [f32; 4],
    /// Skinning palette: `global * inverse(bind)` per bone, model space.
    /// Shorter slices are padded with identity, longer ones truncated to the
    /// mesh's `bone_count`; an empty palette is rejected before upload (see
    /// [`check_skin_palette`]).
    pub skin: &'a [Mat4],
}

/// Summary of what the renderer currently holds for skinned rendering.
#[derive(Clone, Debug, Default)]
pub struct SkinnedStats {
    pub vertices: u32,
    pub indices: u32,
    pub triangles: u32,
    pub bones: u32,
    pub instances: u32,
    pub texture_width: u32,
    pub texture_height: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quad() -> SkinnedMesh {
        SkinnedMesh {
            vertices: vec![
                SkinnedVertex {
                    position: [1.0, 2.0, 3.0],
                    uv: [0.25, 0.75],
                    normal: [0.0, 1.0, 0.0],
                    bones: [1, 2, 0, 0],
                    weights: [2.0, 2.0, 0.0, 0.0],
                },
                SkinnedVertex::default(),
                SkinnedVertex::default(),
                SkinnedVertex::default(),
            ],
            indices: vec![0, 1, 2, 0, 2, 3],
            bone_count: 4,
        }
    }

    #[test]
    fn validate_accepts_good_mesh_and_rejects_bad_ones() {
        let mesh = quad();
        assert!(mesh.validate().is_ok());
        assert_eq!(mesh.triangle_count(), 2);
        assert_eq!(mesh.aabb(), Some([0.0, 0.0, 0.0, 1.0, 2.0, 3.0]));

        let mut no_bones = quad();
        no_bones.bone_count = 0;
        assert!(no_bones.validate().is_err());

        let mut too_many_bones = quad();
        too_many_bones.bone_count = SKIN_MAX_BONES as u32 + 1;
        assert!(too_many_bones.validate().is_err());

        let mut bad_index = quad();
        bad_index.indices[1] = 99;
        assert!(bad_index.validate().is_err());

        let mut bad_bone = quad();
        bad_bone.vertices[1].bones = [7, 0, 0, 0];
        assert!(bad_bone.validate().is_err());

        let mut bad_weight = quad();
        bad_weight.vertices[0].weights[1] = f32::NAN;
        assert!(bad_weight.validate().is_err());
    }

    #[test]
    fn pack_vertices_writes_documented_layout() {
        let mesh = quad();
        let bytes = mesh.pack_vertices();
        assert_eq!(bytes.len(), 4 * SKIN_VERTEX_STRIDE as usize);
        let f = |off: usize| f32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        let u = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
        // position at 0, uv at 12, normal at 20
        assert_eq!([f(0), f(4), f(8)], [1.0, 2.0, 3.0]);
        assert_eq!([f(12), f(16)], [0.25, 0.75]);
        assert_eq!([f(20), f(24), f(28)], [0.0, 1.0, 0.0]);
        // bone ids at 32 (u32), weights at 48 (normalized)
        assert_eq!([u(32), u(36), u(40), u(44)], [1, 2, 0, 0]);
        assert_eq!([f(48), f(52), f(56), f(60)], [0.5, 0.5, 0.0, 0.0]);
        // Default vertex: zero weight sum falls back to full weight on bone 0.
        let base = SKIN_VERTEX_STRIDE as usize;
        assert_eq!(
            [
                f(base + 48),
                f(base + 52),
                f(base + 56),
                f(base + 60)
            ],
            [1.0, 0.0, 0.0, 0.0]
        );
    }

    #[test]
    fn packed_vertices_match_the_full_layout_across_chunk_boundaries() {
        let mut mesh = quad();
        mesh.vertices[1].weights = [0.; 4];
        mesh.vertices[2].position = [-1., 0.25, 7.];
        mesh.vertices[3].weights = [1., 2., 3., 4.];
        let expected = mesh.pack_vertices();
        for chunk in [4, 16, 44, 64, 76, 128, 192, 256, 512] {
            let mut charges = Vec::new();
            let mut writes = Vec::new();
            let mut output = Vec::new();
            mesh.write_packed_vertices(
                chunk,
                |bytes| {
                    charges.push(bytes);
                    Ok::<_, ()>(())
                },
                |offset, bytes| {
                    assert_eq!(offset, output.len() as u64);
                    assert!(bytes.len() <= chunk && bytes.len() % 4 == 0);
                    writes.push(bytes.len());
                    output.extend_from_slice(bytes);
                },
            )
            .unwrap();
            assert_eq!(charges, writes);
            assert_eq!(output, expected);
        }
    }

    #[test]
    fn packed_vertices_reuse_one_mib_and_stop_on_cancellation() {
        let quota = 1 << 20;
        let stride = SKIN_VERTEX_STRIDE as usize;
        let mut mesh = quad();
        mesh.vertices
            .resize(2 * (quota / stride) + 3, SkinnedVertex::default());
        let mut charges = Vec::new();
        let mut writes = Vec::new();
        let result = mesh.write_packed_vertices(
            quota,
            |bytes| {
                charges.push(bytes);
                if charges.len() == 2 {
                    return Err("cancelled");
                }
                Ok(())
            },
            |offset, bytes| writes.push((offset, bytes.len())),
        );
        assert_eq!(result, Err("cancelled"));
        assert_eq!(charges, [quota, quota]);
        assert_eq!(writes, [(0, quota)]);

        writes.clear();
        let mut scratch = None;
        mesh.write_packed_vertices(
            quota,
            |_| Ok::<_, ()>(()),
            |offset, bytes| {
                assert_eq!(*scratch.get_or_insert(bytes.as_ptr()), bytes.as_ptr());
                writes.push((offset, bytes.len()));
            },
        )
        .unwrap();
        assert_eq!(
            writes,
            [
                (0, quota),
                (quota as u64, quota),
                (2 * quota as u64, 3 * stride)
            ]
        );
    }

    #[test]
    #[ignore = "one million skinned vertices, run alone in release with --nocapture"]
    fn measure_large_vertex_staging() {
        use std::{hint::black_box, time::Instant};
        let mut mesh = quad();
        mesh.vertices.resize(1 << 20, mesh.vertices[1]);
        for (i, vertex) in mesh.vertices.iter_mut().enumerate() {
            vertex.position[0] = i as f32;
        }
        let total = mesh.vertices.len() * SKIN_VERTEX_STRIDE as usize;
        for round in 1..=3 {
            for mib in if round == 2 { [16, 8, 1, 0] } else { [0, 1, 8, 16] } {
                let started = Instant::now();
                let mut writes = 0;
                let mut bytes = 0;
                let mut largest = 0;
                let mut sink = |offset: u64, data: &[u8]| {
                    assert_eq!(offset, bytes as u64);
                    black_box(data);
                    writes += 1;
                    bytes += data.len();
                    largest = largest.max(data.len());
                };
                if mib == 0 {
                    sink(0, &mesh.pack_vertices());
                } else {
                    mesh.write_packed_vertices(mib << 20, |_| Ok::<_, ()>(()), sink).unwrap();
                }
                let ms = started.elapsed().as_secs_f64() * 1000.;
                assert_eq!(bytes, total);
                assert_eq!(largest, if mib == 0 { total } else { mib << 20 });
                println!("staging round={round} mib={mib} bytes={bytes} writes={writes} largest={largest} ms={ms:.3}");
            }
        }
    }

    #[test]
    fn material_defaults_to_opaque_and_builders_are_stable() {
        assert_eq!(SkinnedMaterial::default(), SkinnedMaterial::opaque());
        assert_eq!(SkinnedMaterial::new(), SkinnedMaterial::opaque());
        assert!(!SkinnedMaterial::default().alpha_test);
        assert!(!SkinnedMaterial::opaque().alpha_test);
        assert!(SkinnedMaterial::alpha_test().alpha_test);
        assert!(SkinnedMaterial::default().with_alpha_test(true).alpha_test);
        assert!(!SkinnedMaterial::alpha_test().with_alpha_test(false).alpha_test);
        // Field literal matches the constructors.
        assert_eq!(
            SkinnedMaterial { alpha_test: true },
            SkinnedMaterial::alpha_test()
        );
    }

    // --- R5: checked GPU buffer sizes and growth ---------------------------

    #[test]
    fn skin_buffer_plan_checks_limits_alignment_and_overflow() {
        // A regular mesh: the plan reports the packed buffer sizes.
        let plan = skin_buffer_plan(4, 6, 4).expect("quad plan");
        assert_eq!((plan.vertices, plan.indices, plan.bones), (4, 6, 4));
        assert_eq!(plan.vertex_bytes, 4 * SKIN_VERTEX_STRIDE as u64);
        assert_eq!(plan.index_bytes, 6 * 4);
        assert_eq!(plan.palette_bytes, 4 * SKIN_MATRIX_BYTES as u64);
        assert_eq!(plan.palette_bytes % SKIN_BUFFER_ALIGN, 0);
        assert_eq!(quad().buffer_plan().unwrap(), plan);

        // Empty / malformed counts.
        assert!(skin_buffer_plan(0, 3, 1).is_err());
        assert!(skin_buffer_plan(3, 0, 1).is_err());
        assert!(
            skin_buffer_plan(3, 4, 1).is_err(),
            "indices not a multiple of 3"
        );
        assert!(skin_buffer_plan(3, 3, 0).is_err(), "bone_count 0");
        assert!(skin_buffer_plan(3, 3, SKIN_MAX_BONES as u32 + 1).is_err());

        // Vertex buffer limit: exactly at the limit passes, one vertex more
        // fails with a plain error (no panic, no allocation).
        let max_vertices = (SKIN_MAX_BUFFER_BYTES / SKIN_VERTEX_STRIDE as u64) as usize;
        let at = skin_buffer_plan(max_vertices, 3, 1).expect("exactly at the vertex limit");
        assert_eq!(at.vertex_bytes, SKIN_MAX_BUFFER_BYTES);
        let err = skin_buffer_plan(max_vertices + 1, 3, 1).unwrap_err();
        assert!(err.contains("buffer limit"), "{err}");

        // Index buffer limit: the largest multiple of 3 that still fits
        // passes, three indices more fail.
        let max_indices = ((SKIN_MAX_BUFFER_BYTES / 4) / 3 * 3) as usize;
        assert!(skin_buffer_plan(3, max_indices, 1).is_ok());
        let err = skin_buffer_plan(3, max_indices + 3, 1).unwrap_err();
        assert!(err.contains("buffer limit"), "{err}");

        // Overflowing / absurd counts are plain errors, never panics.
        assert!(skin_buffer_plan(usize::MAX, 3, 1).is_err());
        assert!(skin_buffer_plan(3, usize::MAX, 1).is_err());
    }

    #[test]
    fn skin_batch_bytes_checks_the_storage_binding_limit() {
        // 47-bone poses: 3008 bytes each; 128 MiB holds 44 620 of them.
        let per_pose = 47 * SKIN_MATRIX_BYTES as u64;
        assert_eq!(per_pose, 3008);
        let max_poses = (SKIN_MAX_STORAGE_BINDING_BYTES / per_pose) as usize;
        assert_eq!(max_poses, 44_620);
        let (inst, pal) = skin_batch_bytes(max_poses, 47).expect("at the binding limit");
        assert_eq!(pal, max_poses as u64 * per_pose);
        assert!(pal <= SKIN_MAX_STORAGE_BINDING_BYTES);
        assert_eq!(inst, max_poses as u64 * SKIN_INSTANCE_BYTES);
        let err = skin_batch_bytes(max_poses + 1, 47).unwrap_err();
        assert!(err.contains("storage-buffer binding limit"), "{err}");
        assert!(err.contains("44620 poses max"), "{err}");

        // Instance storage limit (80 bytes per instance) and bad inputs.
        let max_instances = (SKIN_MAX_STORAGE_BINDING_BYTES / SKIN_INSTANCE_BYTES) as usize;
        assert!(skin_batch_bytes(max_instances, 1).is_ok());
        let err = skin_batch_bytes(max_instances + 1, 1).unwrap_err();
        assert!(err.contains("instance storage"), "{err}");
        assert!(skin_batch_bytes(1, 0).is_err());
        assert!(skin_batch_bytes(1, SKIN_MAX_BONES as u32 + 1).is_err());
        assert!(
            skin_batch_bytes(usize::MAX, 47).is_err(),
            "overflow is an error"
        );
        // An empty batch is valid (zero bytes, no buffers).
        assert_eq!(skin_batch_bytes(0, 47), Ok((0, 0)));
    }

    #[test]
    fn grow_skinned_capacity_handles_doubling_limits_and_shrinking_demand() {
        const LIMIT: u64 = 1024;
        // 16-byte alignment and doubling.
        assert_eq!(grow_skinned_capacity(100, 0, LIMIT), Some(112));
        assert_eq!(grow_skinned_capacity(100, 64, LIMIT), Some(128));
        assert_eq!(grow_skinned_capacity(32, 0, LIMIT), Some(32));
        assert_eq!(grow_skinned_capacity(1, 0, LIMIT), Some(16));
        // Exactly at the limit passes, one byte more is refused.
        assert_eq!(grow_skinned_capacity(LIMIT, 0, LIMIT), Some(LIMIT));
        assert_eq!(grow_skinned_capacity(LIMIT + 1, 0, LIMIT), None);
        // Doubling never grows past the limit.
        assert_eq!(grow_skinned_capacity(600, 600, LIMIT), Some(LIMIT));
        assert_eq!(grow_skinned_capacity(600, 512, LIMIT), Some(LIMIT));
        // A shrinking demand keeps the capacity reached at the peak (no
        // reallocation, the buffer never shrinks).
        assert_eq!(grow_skinned_capacity(128, 1024, LIMIT), Some(LIMIT));
        // An empty demand asks for no buffer; absurd values never overflow.
        assert_eq!(grow_skinned_capacity(0, 0, LIMIT), None);
        assert_eq!(grow_skinned_capacity(u64::MAX, 0, LIMIT), None);
        assert_eq!(
            grow_skinned_capacity(
                SKIN_MAX_STORAGE_BINDING_BYTES,
                0,
                SKIN_MAX_STORAGE_BINDING_BYTES
            ),
            Some(SKIN_MAX_STORAGE_BINDING_BYTES)
        );
        assert_eq!(
            grow_skinned_capacity(u64::MAX, u64::MAX, SKIN_MAX_STORAGE_BINDING_BYTES),
            None
        );
    }

    // --- R6: palette addressing before upload ------------------------------

    #[test]
    fn validate_rejects_zero_bone_count_and_bones_past_the_palette() {
        // A mesh without a palette cannot address any bone.
        let mut mesh = quad();
        mesh.bone_count = 0;
        assert!(mesh.validate().is_err(), "bone_count 0 must be rejected");
        // Vertex 0 of `quad()` references bones 1 and 2: bone_count 2 makes
        // bone 2 out of range, bone_count 3 accepts it.
        let mut mesh = quad();
        mesh.bone_count = 2;
        let err = mesh.validate().unwrap_err();
        assert!(err.contains("references bone 2"), "{err}");
        assert!(err.contains("bone_count is 2"), "{err}");
        mesh.bone_count = 3;
        mesh.validate().expect("bones 0..3 are addressable");
        // Bone 0 is in range as soon as the palette has one bone.
        let mut mesh = quad();
        mesh.bone_count = 1;
        mesh.vertices[0].bones = [0, 0, 0, 0];
        mesh.validate().expect("bone 0 with bone_count 1");
    }

    #[test]
    fn check_skin_palette_rejects_empty_and_oversized_palettes() {
        assert_eq!(check_skin_palette(&[], 4), Err(PaletteError::Empty));
        assert_eq!(
            check_skin_palette(&[], 0),
            Err(PaletteError::NoBones),
            "a mesh without bones cannot be addressed even by a non-empty palette"
        );
        assert_eq!(
            check_skin_palette(&[Mat4::IDENTITY], 0),
            Err(PaletteError::NoBones)
        );
        assert_eq!(check_skin_palette(&[Mat4::IDENTITY], 4), Ok(()));
        assert_eq!(check_skin_palette(&vec![Mat4::IDENTITY; 4], 4), Ok(()));
        assert_eq!(
            check_skin_palette(&vec![Mat4::IDENTITY; SKIN_MAX_BONES], 47),
            Ok(())
        );
        assert_eq!(
            check_skin_palette(&vec![Mat4::IDENTITY; SKIN_MAX_BONES + 1], 47),
            Err(PaletteError::TooLong {
                matrices: SKIN_MAX_BONES + 1
            })
        );
        let msg = PaletteError::Empty.message("skinned instance 3");
        assert!(msg.starts_with("skinned instance 3:"), "{msg}");
        assert!(msg.contains("empty"), "{msg}");
        let msg = PaletteError::TooLong { matrices: 300 }.to_string();
        assert!(msg.contains("300 palette matrices"), "{msg}");
        assert!(msg.contains("256"), "{msg}");
    }
}
