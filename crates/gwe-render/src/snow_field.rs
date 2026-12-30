use std::mem::size_of;

use glam::Vec3;

use crate::world::{MaterialBatch, WorldBlendMode, WorldMesh, WORLD_VERTEX_FLOATS};

// The geometric face must have at least this much upward incidence.
const MIN_UP: f64 = 0.55;
const BASE_CELL_METERS: f64 = 2.0;

/// A sparse, multi-resolution index over the level's static snow supports.
#[derive(Default)]
pub(crate) struct SnowField {
    triangles: Vec<Triangle>,
    layers: Vec<Layer>,
}

struct Triangle {
    positions: [Vec3; 3],
    max_y: f32,
}

struct Layer {
    cell_size: f64,
    entries: Vec<BinEntry>,
}

/// Compact cell key and triangle ID. Each triangle belongs to one resolution,
/// with at most four entries regardless of its projected size.
#[derive(Clone, Copy)]
struct BinEntry {
    cell: [i16; 2],
    triangle: u32,
}

impl SnowField {
    #[cfg(test)]
    pub(crate) fn build(mesh: &WorldMesh, batches: &[MaterialBatch]) -> Self {
        Self::build_filtered(mesh, batches, |_| false)
    }

    pub(crate) fn build_filtered(
        mesh: &WorldMesh,
        batches: &[MaterialBatch],
        skip: impl Fn(&[u32]) -> bool,
    ) -> Self {
        let mut field = Self::default();
        for batch in batches {
            if batch.blend != WorldBlendMode::Opaque || batch.water {
                continue;
            }

            let start = batch.index_start as usize;
            let count = batch.index_count as usize;
            if start % 3 != 0 || count % 3 != 0 {
                continue;
            }
            let Some(indices) = start
                .checked_add(count)
                .and_then(|end| mesh.indices.get(start..end))
            else {
                continue;
            };

            for indices in indices.chunks_exact(3) {
                let Some(triangle) = Triangle::from_mesh(mesh, indices) else {
                    continue;
                };
                if !skip(indices) {
                    field.insert(triangle);
                }
            }
        }

        field.layers.retain(|layer| !layer.entries.is_empty());
        for layer in &mut field.layers {
            layer.entries.sort_unstable_by(|a, b| {
                a.cell.cmp(&b.cell).then_with(|| {
                    field.triangles[b.triangle as usize]
                        .max_y
                        .total_cmp(&field.triangles[a.triangle as usize].max_y)
                })
            });
            layer.entries.shrink_to_fit();
        }
        field.triangles.shrink_to_fit();
        field
    }

    fn insert(&mut self, triangle: Triangle) {
        let Ok(id) = u32::try_from(self.triangles.len()) else {
            return;
        };
        let [a, b, c] = triangle.positions;
        let min = a.min(b).min(c);
        let max = a.max(b).max(c);
        let mut cell_size = BASE_CELL_METERS;
        let mut layer = 0;
        loop {
            if let (Some(first), Some(last)) = (
                cell_at(min.x, min.z, cell_size),
                cell_at(max.x, max.z, cell_size),
            ) {
                if i32::from(last[0]) - i32::from(first[0]) <= 1
                    && i32::from(last[1]) - i32::from(first[1]) <= 1
                {
                    while self.layers.len() <= layer {
                        self.layers.push(Layer {
                            cell_size: BASE_CELL_METERS * 2.0_f64.powi(self.layers.len() as i32),
                            entries: Vec::new(),
                        });
                    }
                    for x in first[0]..=last[0] {
                        for z in first[1]..=last[1] {
                            self.layers[layer].entries.push(BinEntry {
                                cell: [x, z],
                                triangle: id,
                            });
                        }
                    }
                    self.triangles.push(triangle);
                    return;
                }
            }
            cell_size *= 2.0;
            layer += 1;
        }
    }

    pub(crate) fn height(&self, x: f32, z: f32) -> Option<f32> {
        if !x.is_finite() || !z.is_finite() {
            return None;
        }
        let mut highest = f32::NEG_INFINITY;
        for layer in &self.layers {
            let Some(cell) = cell_at(x, z, layer.cell_size) else {
                continue;
            };
            let start = layer.entries.partition_point(|entry| entry.cell < cell);
            for entry in &layer.entries[start..] {
                if entry.cell != cell {
                    break;
                }
                let triangle = &self.triangles[entry.triangle as usize];
                if triangle.max_y <= highest {
                    break;
                }
                if let Some(y) = triangle.height(f64::from(x), f64::from(z)) {
                    highest = highest.max(y);
                }
            }
        }
        highest.is_finite().then_some(highest)
    }

    pub(crate) fn bytes(&self) -> usize {
        self.triangles.capacity() * size_of::<Triangle>()
            + self.layers.capacity() * size_of::<Layer>()
            + self
                .layers
                .iter()
                .map(|layer| layer.entries.capacity() * size_of::<BinEntry>())
                .sum::<usize>()
    }
}

fn cell_at(x: f32, z: f32, cell_size: f64) -> Option<[i16; 2]> {
    let coordinate = |value: f32| {
        let cell = (f64::from(value) / cell_size).floor();
        (f64::from(i16::MIN)..=f64::from(i16::MAX))
            .contains(&cell)
            .then_some(cell as i16)
    };
    Some([coordinate(x)?, coordinate(z)?])
}

impl Triangle {
    fn from_mesh(mesh: &WorldMesh, indices: &[u32]) -> Option<Self> {
        let vertex = |index: u32| {
            let start = (index as usize).checked_mul(WORLD_VERTEX_FLOATS)?;
            mesh.vertices
                .get(start..start.checked_add(WORLD_VERTEX_FLOATS)?)
        };
        let vertices = [
            vertex(indices[0])?,
            vertex(indices[1])?,
            vertex(indices[2])?,
        ];
        let positions = vertices.map(Vec3::from_slice);
        let normals = vertices.map(|v| Vec3::from_slice(&v[5..8]));
        if positions.iter().chain(&normals).any(|v| !v.is_finite()) {
            return None;
        }

        let [a, b, c] = positions.map(|p| p.as_dvec3());
        let mut normal = (b - a).cross(c - a);
        // As in the floor probes, the exported winding and shading normals
        // can disagree. The latter identify the front of the geometric face.
        let shading_normal = normals.iter().map(|n| n.as_dvec3()).sum::<glam::DVec3>();
        if normal.dot(shading_normal) < 0.0 {
            normal = -normal;
        }
        if normal.y <= 0.0 || normal.y < MIN_UP * normal.length() {
            return None;
        }

        Some(Self {
            positions,
            max_y: positions[0].y.max(positions[1].y).max(positions[2].y),
        })
    }

    fn height(&self, x: f64, z: f64) -> Option<f32> {
        let [a, b, c] = self.positions.map(|p| p.as_dvec3());
        let ab = b - a;
        let ac = c - a;
        let area = ab.x * ac.z - ab.z * ac.x;

        let edge = |from: glam::DVec3, to: glam::DVec3| {
            let delta = to - from;
            (delta.x * (z - from.z) - delta.z * (x - from.x)) / area
        };
        let weights = [edge(b, c), edge(c, a), edge(a, b)];
        if weights.iter().any(|&weight| weight < 0.0) {
            return None;
        }

        // Two independent weights locate the point on the triangle plane.
        let y = a.y + weights[1] * ab.y + weights[2] * ac.y;
        let min_y = a.y.min(b.y).min(c.y) as f32;
        Some((y as f32).clamp(min_y, self.max_y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(mesh: &mut WorldMesh, points: [[f32; 3]; 3], normal_y: f32) -> MaterialBatch {
        let index_start = mesh.indices.len() as u32;
        for [x, y, z] in points {
            mesh.indices.push(mesh.vertex_count() as u32);
            mesh.vertices
                .extend([x, y, z, 0.0, 0.0, 0.0, normal_y, 0.0, 0.0, 0.0]);
        }
        MaterialBatch {
            index_start,
            index_count: 3,
            ..Default::default()
        }
    }

    fn flat(mesh: &mut WorldMesh, y: f32, normal_y: f32) -> MaterialBatch {
        add(
            mesh,
            [[-2.0, y, -2.0], [2.0, y, -2.0], [-2.0, y, 2.0]],
            normal_y,
        )
    }

    #[test]
    fn highest_opaque_upward_support_with_interpolation() {
        let mut mesh = WorldMesh::default();
        let lower = flat(&mut mesh, -1.0, 1.0);
        let slope = add(
            &mut mesh,
            [[-2.0, 1.0, -2.0], [2.0, 3.0, -2.0], [-2.0, 1.0, 2.0]],
            1.0,
        );
        let mut leaves = flat(&mut mesh, 5.0, 1.0);
        leaves.blend = WorldBlendMode::AlphaTest;
        let mut water = flat(&mut mesh, 6.0, 1.0);
        water.water = true;
        let mut glass = flat(&mut mesh, 8.0, 1.0);
        glass.blend = WorldBlendMode::AlphaBlend;
        let underside = flat(&mut mesh, 4.0, -1.0);
        let steep = add(
            &mut mesh,
            [[-2.0, 5.0, -2.0], [2.0, 13.0, -2.0], [-2.0, 5.0, 2.0]],
            1.0,
        );
        let field = SnowField::build(
            &mesh,
            &[leaves, slope, steep, lower, underside, water, glass],
        );
        assert_eq!(field.height(0.0, 0.0), Some(2.0));
        assert_eq!(field.height(-1.0, -1.0), Some(1.5));
        assert_eq!(field.height(-2.0, 2.0), Some(1.0));
        assert_eq!(field.height(0.5, 0.5), None);
        assert!(field.bytes() > 0);
    }

    #[test]
    fn skips_filtered_and_invalid_geometry() {
        let mut mesh = WorldMesh::default();
        let ground = flat(&mut mesh, -3.0, 1.0);
        let moving = flat(&mut mesh, 3.0, 1.0);
        let bad_index = flat(&mut mesh, 5.0, 1.0);
        mesh.indices[bad_index.index_start as usize] = u32::MAX;
        let bad_position = flat(&mut mesh, 7.0, 1.0);
        let vertex = mesh.indices[bad_position.index_start as usize];
        mesh.vertices[vertex as usize * WORLD_VERTEX_FLOATS] = f32::NAN;
        let outside = MaterialBatch {
            index_start: 300,
            index_count: 3,
            ..ground
        };
        let bad_count = MaterialBatch {
            index_count: 2,
            ..ground
        };
        let field = SnowField::build_filtered(
            &mesh,
            &[ground, moving, bad_index, bad_position, outside, bad_count],
            |indices| indices[0] == mesh.indices[moving.index_start as usize],
        );
        assert_eq!(field.height(-1.0, -1.0), Some(-3.0));
        assert_eq!(field.height(f32::NAN, 0.0), None);
        assert_eq!(field.height(0.0, f32::INFINITY), None);
        assert_eq!(SnowField::build(&mesh, &[]).height(0.0, 0.0), None);
        assert_eq!(SnowField::default().bytes(), 0);
    }

    #[test]
    fn large_and_local_triangles_overlap_without_unbounded_cell_expansion() {
        let mut mesh = WorldMesh::default();
        let local = flat(&mut mesh, 2.0, 1.0);
        let broad = add(
            &mut mesh,
            [
                [-1.0e20, 1.0, -1.0e20],
                [1.0e20, 1.0, -1.0e20],
                [-1.0e20, 1.0, 1.0e20],
            ],
            1.0,
        );
        let field = SnowField::build(&mesh, &[local, broad]);
        assert_eq!(field.height(-1.0, -1.0), Some(2.0));
        assert_eq!(field.height(-2.0e19, -2.0e19), Some(1.0));
        assert_eq!(field.height(2.0e19, 2.0e19), None);
        assert!(field.layers.iter().all(|layer| layer.entries.len() <= 4));
    }
}
