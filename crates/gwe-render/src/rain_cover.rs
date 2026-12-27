//! Static vertical precipitation cover baked from the level collision mesh.

use glam::Vec3;

const MIN_CELL_METRES: f32 = 0.5;
const MAX_EDGE: u32 = 1024;
const MAX_CELL_TESTS: u64 = 32_000_000;
const NO_ROOF: f32 = -1.0e20;

/// The highest static obstruction over each column of the map. This models
/// vertical rain on static materials. It remains valid without camera data.
pub struct RainCover {
    pub(crate) size: [u32; 2],
    /// XZ grid origin, inverse cell size, and surface bias in metres.
    pub(crate) grid: [f32; 4],
    pub(crate) heights: Vec<f32>,
}

impl RainCover {
    pub fn from_triangles(
        bounds: [f32; 6],
        triangles: impl IntoIterator<Item = [[f32; 3]; 3]>,
    ) -> Option<Self> {
        let origin = [bounds[0], bounds[2]];
        let span = [bounds[3] - origin[0], bounds[5] - origin[1]];
        if !bounds.iter().all(|v| v.is_finite() && v.abs() < 1e8) || span.iter().any(|&v| v <= 0.0)
        {
            return None;
        }
        let cell = MIN_CELL_METRES.max(span[0].max(span[1]) / MAX_EDGE as f32);
        let size = span.map(|v| ((v / cell).ceil() as u32).clamp(1, MAX_EDGE));
        let inv_cell = cell.recip();
        let mut cover = Self {
            size,
            grid: [origin[0], origin[1], inv_cell, cell * 0.65],
            heights: vec![NO_ROOF; (size[0] * size[1]) as usize],
        };
        let mut tests = 0;
        for tri in triangles {
            let [a, b, c] = tri.map(Vec3::from_array);
            let normal = (b - a).cross(c - a);
            if !normal.is_finite()
                || normal.y.abs() <= 1e-6
                || normal.y * normal.y < 0.04 * normal.length_squared()
            {
                continue;
            }
            let min = a.min(b).min(c);
            let max = a.max(b).max(c);
            let start = [
                (min.x - origin[0]) * inv_cell,
                (min.z - origin[1]) * inv_cell,
            ];
            let end = [
                (max.x - origin[0]) * inv_cell,
                (max.z - origin[1]) * inv_cell,
            ];
            let first = start.map(|v| (v - 0.5).ceil() as u32);
            let last = [
                ((end[0] - 0.5).floor() as u32).min(size[0] - 1),
                ((end[1] - 0.5).floor() as u32).min(size[1] - 1),
            ];
            if first[0] > last[0] || first[1] > last[1] {
                continue;
            }
            tests += u64::from(last[0] - first[0] + 1) * u64::from(last[1] - first[1] + 1);
            if tests > MAX_CELL_TESTS {
                return None;
            }
            let inv_area = normal.y.recip();
            for z in first[1]..=last[1] {
                let dz = origin[1] + (z as f32 + 0.5) * cell - a.z;
                for x in first[0]..=last[0] {
                    let dx = origin[0] + (x as f32 + 0.5) * cell - a.x;
                    let u = (dx * (a.z - c.z) + dz * (c.x - a.x)) * inv_area;
                    let v = (dx * (b.z - a.z) + dz * (a.x - b.x)) * inv_area;
                    if u >= -1e-5 && v >= -1e-5 && (u + v) <= 1.0 + 1e-5 {
                        let y = a.y + u * (b.y - a.y) + v * (c.y - a.y);
                        let h = &mut cover.heights[(z * size[0] + x) as usize];
                        *h = h.max(y);
                    }
                }
            }
        }
        cover.heights.iter().any(|&h| h > NO_ROOF).then_some(cover)
    }

    pub fn dimensions(&self) -> [u32; 2] {
        self.size
    }

    pub(crate) fn upload(
        cover: Option<&Self>,
        device: &dyn gwe_rhi::Device,
    ) -> Result<(gwe_rhi::TextureResource, gwe_rhi::Buffer), gwe_rhi::RhiError> {
        use gwe_rhi::{BufferDesc, BufferUsage, Format, TextureDesc, TextureUsage};
        let size = cover.map_or([1, 1], |c| c.size);
        let heights = cover.map_or(&[NO_ROOF][..], |c| c.heights.as_slice());
        let pixels: Vec<_> = heights.iter().flat_map(|h| h.to_le_bytes()).collect();
        let texture = device.create_texture_with_data(
            &TextureDesc::new(
                "rain-cover",
                size[0],
                size[1],
                Format::R32Float,
                TextureUsage::TEXTURE_BINDING | TextureUsage::COPY_DST,
            ),
            &pixels,
        )?;
        let buffer = device.create_buffer(&BufferDesc::new(
            "rain-cover-grid",
            16,
            BufferUsage::UNIFORM | BufferUsage::COPY_DST,
        ))?;
        let packed: Vec<_> = cover
            .map_or([0.0; 4], |c| c.grid)
            .iter()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        device.write_buffer(&buffer, 0, &packed);
        Ok((texture, buffer))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_field_interpolates_slopes_and_preserves_a_hole_between_roofs() {
        let low = [[0.0, 1.0, 0.0], [1.0, 2.0, 0.0], [0.0, 1.0, 1.0]];
        let high = low.map(|[x, y, z]| [x, y + 3.0, z]);
        let other = low.map(|[x, y, z]| [x + 2.0, y, z]);
        let vertical = [[1.0, 0.0, 0.0], [1.0, 5.0, 0.0], [1.0, 5.0, 1.0]];
        let cover =
            RainCover::from_triangles([0., 0., 0., 3., 6., 1.], [high, low, other, vertical])
                .unwrap();
        assert_eq!(cover.size, [6, 2]);
        assert_eq!(
            &cover.heights[..6],
            &[4.25, 4.75, NO_ROOF, NO_ROOF, 1.25, 1.75]
        );
        assert_eq!(
            &cover.heights[6..],
            &[4.25, NO_ROOF, NO_ROOF, NO_ROOF, 1.25, NO_ROOF]
        );
        assert!(RainCover::from_triangles([0., 0., 0., 3., 6., 1.], [vertical]).is_none());
    }
}
