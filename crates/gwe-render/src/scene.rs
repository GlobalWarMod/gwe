//! Test scene: procedural cube mesh, checker texture, object transforms.

use glam::{Mat4, Vec3};

/// Color format of all offscreen render targets (primary + secondary views).
pub const OFFSCREEN_COLOR_FORMAT: gwe_rhi::Format = gwe_rhi::Format::Rgba8Unorm;
/// Depth format used by all views.
pub const DEPTH_FORMAT: gwe_rhi::Format = gwe_rhi::Format::Depth32Float;

/// Interleaved mesh: position(3f) + uv(2f) + normal(3f), stride 32 bytes.
pub struct MeshData {
    pub vertices: Vec<f32>,
    pub indices: Vec<u32>,
}

pub const VERTEX_STRIDE: u32 = 32;

/// Unit cube centered at origin (24 vertices, 36 indices), CCW outward faces.
pub fn cube_mesh() -> MeshData {
    // (face normal, tangent u, bitangent v) with u x v = n.
    let faces: [([f32; 3], [f32; 3], [f32; 3]); 6] = [
        ([0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, -1.0], [-1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [0.0, 1.0, 0.0]),
        ([-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
        ([0.0, 1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, -1.0]),
        ([0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]),
    ];
    // Corners in CCW order viewed from outside, with uv (0,0) at top-left.
    let corners: [(f32, f32, f32, f32); 4] = [
        (-1.0, -1.0, 0.0, 1.0),
        (1.0, -1.0, 1.0, 1.0),
        (1.0, 1.0, 1.0, 0.0),
        (-1.0, 1.0, 0.0, 0.0),
    ];
    let mut vertices = Vec::with_capacity(24 * 8);
    let mut indices = Vec::with_capacity(36);
    for (n, u, v) in faces.iter() {
        let base = (vertices.len() / 8) as u32;
        for (su, sv, tu, tv) in corners.iter() {
            let px = n[0] * 0.5 + u[0] * 0.5 * su + v[0] * 0.5 * sv;
            let py = n[1] * 0.5 + u[1] * 0.5 * su + v[1] * 0.5 * sv;
            let pz = n[2] * 0.5 + u[2] * 0.5 * su + v[2] * 0.5 * sv;
            vertices.extend_from_slice(&[px, py, pz, *tu, *tv, n[0], n[1], n[2]]);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    MeshData { vertices, indices }
}

/// Procedural RGBA8 checker texture with gradient and grid lines.
pub fn checker_texture_rgba8(size: u32) -> Vec<u8> {
    let mut data = vec![0u8; (size * size * 4) as usize];
    let cell = (size / 8).max(1);
    for y in 0..size {
        for x in 0..size {
            let cx = x / cell;
            let cy = y / cell;
            let parity = (cx + cy) % 2 == 0;
            let fx = x as f32 / size as f32;
            let fy = y as f32 / size as f32;
            let (br, bg, bb) = if parity {
                (0.95, 0.55, 0.12)
            } else {
                (0.12, 0.45, 0.90)
            };
            let grad = 0.65 + 0.35 * (fx * 0.6 + fy * 0.4);
            let grid = if x % cell == 0 || y % cell == 0 { 0.55 } else { 1.0 };
            let r = (br * grad * grid * 255.0).clamp(0.0, 255.0) as u8;
            let g = (bg * grad * grid * 255.0).clamp(0.0, 255.0) as u8;
            let b = (bb * grad * grid * 255.0).clamp(0.0, 255.0) as u8;
            let i = ((y * size + x) * 4) as usize;
            data[i] = r;
            data[i + 1] = g;
            data[i + 2] = b;
            data[i + 3] = 255;
        }
    }
    data
}

/// Static object transforms of the test scene (cube instances).
pub fn scene_objects() -> Vec<Mat4> {
    let mut objs = Vec::new();
    // Central pillar.
    objs.push(
        Mat4::from_translation(Vec3::new(0.0, 1.5, 0.0))
            * Mat4::from_scale(Vec3::new(1.2, 3.0, 1.2)),
    );
    // Ring of boxes with varying height/rotation.
    let count = 12;
    for i in 0..count {
        let fi = i as f32;
        let a = fi * std::f32::consts::TAU / count as f32;
        let r = 4.3;
        let sx = 0.85 + 0.25 * (fi * 0.9).cos();
        let sy = 1.3 + 0.9 * (fi * 1.3).sin().abs();
        let sz = 0.85 + 0.25 * (fi * 0.7).sin();
        let y = sy * 0.5 + 0.15 * (fi * 1.1).cos().abs();
        objs.push(
            Mat4::from_translation(Vec3::new(a.cos() * r, y, a.sin() * r))
                * Mat4::from_rotation_y(a + 0.4 * fi)
                * Mat4::from_scale(Vec3::new(sx, sy, sz)),
        );
    }
    objs
}

/// Ground plane quad (large flat cube), drawn with the same cube mesh.
pub fn ground_transform() -> Mat4 {
    Mat4::from_translation(Vec3::new(0.0, -0.25, 0.0)) * Mat4::from_scale(Vec3::new(26.0, 0.5, 26.0))
}