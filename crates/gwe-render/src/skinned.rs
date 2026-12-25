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

    /// Checks the payload before it is uploaded to the GPU.
    pub fn validate(&self) -> Result<(), String> {
        if self.vertices.is_empty() {
            return Err("skinned mesh has no vertices".to_string());
        }
        if self.indices.len() < 3 || self.indices.len() % 3 != 0 {
            return Err(format!(
                "skinned mesh index count {} is not a positive multiple of 3",
                self.indices.len()
            ));
        }
        let bones = self.bone_count as usize;
        if bones == 0 {
            return Err("skinned mesh bone_count is 0".to_string());
        }
        if bones > SKIN_MAX_BONES {
            return Err(format!(
                "skinned mesh has {bones} bones, the limit is {SKIN_MAX_BONES}"
            ));
        }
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
        for v in &self.vertices {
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
        out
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
    /// mesh's `bone_count`.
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
}
