//! Static level cover and a bounded snapshot of nearby moving rain blockers.

use glam::{Quat, Vec3};

const MAX_BOXES: usize = 8;
pub(crate) const DYNAMIC_FLOATS: usize = 4 + 16 * MAX_BOXES;

#[derive(Default)]
pub(crate) struct DynamicCover {
    boxes: [(Vec3, Vec3, Quat); MAX_BOXES],
    count: usize,
}

impl DynamicCover {
    // Replace the entire list, including sleeping bodies. Rank by distance to
    // the actual box so a wide canopy above the viewer beats a distant prop.
    pub fn replace(&mut self, eye: Vec3, boxes: impl Iterator<Item = (Vec3, Vec3, Quat)>) {
        self.count = 0;
        let mut distances = [32.0f32.powi(2); MAX_BOXES];
        for (center, half, rotation) in boxes {
            if !center.is_finite()
                || !half.is_finite()
                || half.min_element() <= 0.
                || !rotation.is_normalized()
            {
                continue;
            }
            let local = rotation.conjugate() * (eye - center);
            let d2 = (local.abs() - half).max(Vec3::ZERO).length_squared();
            let slot = distances.partition_point(|d| *d <= d2);
            if slot < MAX_BOXES {
                distances.copy_within(slot..MAX_BOXES - 1, slot + 1);
                self.boxes.copy_within(slot..MAX_BOXES - 1, slot + 1);
                distances[slot] = d2;
                self.boxes[slot] = (center, half, rotation);
                self.count = (self.count + 1).min(MAX_BOXES);
            }
        }
    }

    // Each row maps world offsets into the unit box. All fragments cast
    // parallel rays, so their reciprocal local directions can be shared.
    pub fn pack(&self, out: &mut [f32], upwind: Vec3, gain: f32) {
        out.fill(0.);
        if gain <= 0. || !gain.is_finite() || !upwind.is_finite() {
            return;
        }
        out[0] = self.count as f32;
        out[1] = gain.min(1.);
        let slots = out[4..].chunks_exact_mut(16);
        for (&(center, half, q), dst) in self.boxes[..self.count].iter().zip(slots) {
            dst[..4].copy_from_slice(&center.extend(half.length()).to_array());
            for ((axis, h), row) in [Vec3::X, Vec3::Y, Vec3::Z].into_iter()
                .zip(half.to_array()).zip(dst[4..].chunks_exact_mut(4))
            {
                let basis = (q * axis) / h;
                let slope = upwind.dot(basis);
                let inv = slope.abs().max(1e-8).recip().copysign(slope);
                row.copy_from_slice(&basis.extend(inv).to_array());
            }
        }
    }
}

const MIN_CELL_METRES: f32 = 0.5;
const MAX_EDGE: u32 = 1024;
const MAX_CELL_TESTS: u64 = 32_000_000;
const NO_ROOF: f32 = -1.0e20;

/// The highest static obstruction over each column of the map. This models
/// vertical rain on static materials. It remains valid without camera data.
#[derive(Clone)]
pub struct RainCover {
    pub(crate) size: [u32; 2],
    /// XZ grid origin, inverse cell size, and surface bias in metres.
    pub(crate) grid: [f32; 4],
    pub(crate) heights: std::sync::Arc<Vec<f32>>,
    // Optional second plane excludes leaves, never solid roofs below them.
    solid: Option<std::sync::Arc<Vec<f32>>>,
    foliage_batches: Vec<u32>,
}

impl RainCover {
    pub fn from_triangles(
        bounds: [f32; 6],
        triangles: impl IntoIterator<Item = [[f32; 3]; 3]>,
    ) -> Option<Self> {
        Self::from_classified_triangles(bounds, triangles.into_iter().map(|t| (t, false)))
    }

    /// The boolean indicates foliage, not trunks, fences or glass.
    pub fn from_classified_triangles(
        bounds: [f32; 6],
        triangles: impl IntoIterator<Item = ([[f32; 3]; 3], bool)>,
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
        let mut heights = vec![NO_ROOF; (size[0] * size[1]) as usize];
        let mut solid_plane: Option<Vec<f32>> = None;
        let mut cover = Self {
            size,
            grid: [origin[0], origin[1], inv_cell, cell * 0.65],
            solid: None,
            foliage_batches: Vec::new(),
            heights: Default::default(),
        };
        let mut tests = 0;
        for (tri, foliage) in triangles {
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
                        let slot = (z * size[0] + x) as usize;
                        if foliage {
                            if solid_plane.is_none() {
                                solid_plane = Some(heights.clone());
                            }
                        } else if let Some(solid) = &mut solid_plane {
                            solid[slot] = solid[slot].max(y);
                        }
                        heights[slot] = heights[slot].max(y);
                    }
                }
            }
        }
        cover.heights = heights.into();
        cover.solid = solid_plane.map(Into::into);
        cover.heights.iter().any(|&h| h > NO_ROOF).then_some(cover)
    }

    /// Start indices survive sorting opaque and cutout batches for upload.
    pub fn set_foliage_batches(&mut self, mut starts: Vec<u32>) {
        starts.sort_unstable();
        self.foliage_batches = starts;
    }

    pub(crate) fn is_foliage(&self, start: u32) -> bool {
        self.foliage_batches.binary_search(&start).is_ok()
    }

    /// Gameplay samples the baked planes once per foot contact. Never use
    /// the artistic canopy gain or the camera-dependent rain mask here.
    pub fn snow_exposure(&self, [x, y, z]: [f32; 3]) -> f32 {
        let [ox, oz, inv, bias] = self.grid;
        let u = ((x - ox) * inv).floor();
        let v = ((z - oz) * inv).floor();
        if !(0.0..self.size[0] as f32).contains(&u) || !(0.0..self.size[1] as f32).contains(&v) {
            return 0.;
        }
        let i = (v as usize) * self.size[0] as usize + u as usize;
        let top = self.heights[i];
        let floor = self.solid.as_ref().map_or(top, |s| s[i]);
        if floor <= NO_ROOF || (y - floor).abs() > bias.max(0.35) {
            return 0.;
        }
        if top > y + bias { 0.68 } else { 1. }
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
        let solid = cover.and_then(|c| c.solid.as_deref().map(Vec::as_slice)).unwrap_or_default();
        let pixels: Vec<_> = heights.iter().chain(solid).flat_map(|h| h.to_le_bytes()).collect();
        let texture = device.create_texture_with_data(
            &TextureDesc::new(
                "rain-cover",
                size[0],
                if solid.is_empty() { size[1] } else { size[1] * 2 },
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
        let mut grid = cover.map_or([0.0; 4], |c| c.grid);
        // Negative bias marks a stacked, two-plane atlas in rain_cover.wgsl.
        if !solid.is_empty() { grid[3] = -grid[3]; }
        let packed: Vec<_> = grid.iter()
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
    fn canopy_does_not_replace_a_solid_roof_in_either_draw_order() {
        let triangle = |y| [[0., y, 0.], [4., y, 0.], [0., y, 4.]];
        for order in [[(triangle(3.), false), (triangle(8.), true)],
                      [(triangle(8.), true), (triangle(3.), false)]] {
            let grid = RainCover::from_classified_triangles([0.,0.,0.,4.,8.,4.], order).unwrap();
            assert_eq!(grid.heights[0], 8.);
            assert_eq!(grid.solid.unwrap()[0], 3.);
        }
        let no_leaves = RainCover::from_triangles([0.,0.,0.,4.,8.,4.], [triangle(3.)]).unwrap();
        assert!(no_leaves.solid.is_none());
    }

    #[test]
    fn moving_rain_cover_caps_nearest_and_replaces_the_snapshot() {
        assert_eq!(crate::weather_visual::DYNAMIC_COVER_START, 596);
        let mut cover = DynamicCover::default();
        let mut data = [0.; DYNAMIC_FLOATS];
        let body = |x: f32| (Vec3::X * x, Vec3::ONE, Quat::IDENTITY);
        cover.replace(Vec3::ZERO, (1..=48).rev().map(|x| body(x as f32)));
        cover.pack(&mut data, Vec3::Y, 0.5);
        assert_eq!(&data[..2], &[8., 0.5]);
        for (i, slot) in data[4..].chunks_exact(16).enumerate() {
            assert_eq!(slot[0], (i + 1) as f32);
        }

        let door = (
            Vec3::new(0., 2., 1.),
            Vec3::new(1., 2., 0.05),
            Quat::from_rotation_y(std::f32::consts::FRAC_PI_2),
        );
        cover.replace(Vec3::ZERO, [body(35.), body(f32::NAN), door].into_iter());
        cover.pack(&mut data, Vec3::new(-0.1, 1., 0.), 1.);
        assert_eq!(data[0], 1.);
        assert!(data.iter().all(|v| v.is_finite()));
        assert!(data[20..].iter().all(|&v| v == 0.));
        // The narrow axis turned toward +X. Its normalized slope is -2.
        assert!((data[16] - 20.).abs() < 1e-4);
        assert!((data[19] + 0.5).abs() < 1e-5);

        cover.replace(Vec3::ZERO, std::iter::empty());
        cover.pack(&mut data, Vec3::Y, 1.);
        assert_eq!(data[0], 0.);
        assert!(data[4..].iter().all(|&v| v == 0.));
    }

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
