//! CPU-side world mesh / texture payloads that the application uploads into
//! the renderer.
//!
//! `gwe-render` does not depend on the asset layer (`gwe-assets` /
//! `gwe-assets-xray`): the app decodes game data into these plain arrays and
//! hands them over through [`crate::Renderer::set_world`].

use glam::Vec3;

/// Size in bytes of one interleaved world vertex.
pub const WORLD_VERTEX_STRIDE: u32 = 32;
/// Floats per interleaved world vertex.
pub const WORLD_VERTEX_FLOATS: usize = 8;

/// World-space static mesh (a whole level, or any other static geometry).
///
/// Vertex layout matches the scene pipeline: `position(3 f32)`, `uv(2 f32)`,
/// `normal(3 f32)` — 32 bytes per vertex.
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

/// Tightly packed RGBA8 texture uploaded together with a [`WorldMesh`].
#[derive(Clone, Debug, Default)]
pub struct WorldTexture {
    pub width: u32,
    pub height: u32,
    /// `width * height * 4` bytes, row-major, top-down.
    pub rgba8: Vec<u8>,
}

impl WorldTexture {
    /// Checks that dimensions and payload size agree.
    pub fn is_valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.rgba8.len() == (self.width as usize) * (self.height as usize) * 4
    }
}

/// Summary of what the renderer uploaded for the world mesh.
#[derive(Clone, Debug, Default)]
pub struct WorldStats {
    pub vertices: u32,
    pub indices: u32,
    pub triangles: u32,
    pub texture_width: u32,
    pub texture_height: u32,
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
                1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0, 0.0, -4.0, 5.0, 0.5, 1.0, 1.0, 0.0, 0.0, 1.0,
            ],
            indices: vec![0, 1, 0],
        };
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
        let ok = WorldTexture {
            width: 2,
            height: 2,
            rgba8: vec![0u8; 16],
        };
        assert!(ok.is_valid());
        let bad = WorldTexture {
            width: 2,
            height: 2,
            rgba8: vec![0u8; 15],
        };
        assert!(!bad.is_valid());
    }
}
