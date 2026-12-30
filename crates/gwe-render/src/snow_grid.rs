//! Static XZ topology for the local snow surface.

const CELLS: usize = 128;
const SIDE: usize = CELLS + 1;
const RATIO: usize = 4;
const FINE_STEP: f32 = 1.0 / 32.0;
const COARSE_STEP: f32 = FINE_STEP * RATIO as f32;
const INNER_CELLS: usize = CELLS / RATIO;
const INNER_MIN: usize = (CELLS - INNER_CELLS) / 2;
const INNER_MAX: usize = INNER_MIN + INNER_CELLS;
const SEAM_TRIANGLES: usize = 4 * INNER_CELLS * (RATIO - 1);

pub(crate) struct SnowGrid {
    /// X and Z in metres relative to the anchor.
    pub(crate) offsets: Vec<[f32; 2]>,
    pub(crate) indices: Vec<u32>,
}

impl SnowGrid {
    pub(crate) fn new(quality: u8) -> Self {
        if quality == 0 {
            return Self {
                offsets: Vec::new(),
                indices: Vec::new(),
            };
        }

        let refined = quality >= 2;
        let mut vertex_count = SIDE * SIDE;
        let mut triangle_count = 2 * CELLS * CELLS;
        if refined {
            vertex_count += SIDE * SIDE - (INNER_CELLS + 1).pow(2);
            triangle_count += 2 * (CELLS * CELLS - INNER_CELLS.pow(2)) + SEAM_TRIANGLES;
        }
        let mut offsets = Vec::with_capacity(vertex_count);
        let mut indices = Vec::with_capacity(triangle_count * 3);
        let mut coarse = vec![0; SIDE * SIDE];

        // Emit each level in row order for locality. The fine level owns every
        // vertex on the shared boundary, including the coarse-grid corners.
        for z in 0..SIDE {
            for x in 0..SIDE {
                if refined
                    && (INNER_MIN..=INNER_MAX).contains(&x)
                    && (INNER_MIN..=INNER_MAX).contains(&z)
                {
                    continue;
                }
                coarse[z * SIDE + x] = offsets.len() as u32;
                offsets.push(offset(x, z, COARSE_STEP));
            }
        }
        let fine_start = offsets.len() as u32;
        let fine_index = |x: usize, z: usize| fine_start + (z * SIDE + x) as u32;
        if refined {
            for z in 0..SIDE {
                for x in 0..SIDE {
                    offsets.push(offset(x, z, FINE_STEP));
                }
            }
            for z in INNER_MIN..=INNER_MAX {
                for x in INNER_MIN..=INNER_MAX {
                    coarse[z * SIDE + x] =
                        fine_index((x - INNER_MIN) * RATIO, (z - INNER_MIN) * RATIO);
                }
            }
        }

        for z in 0..CELLS {
            for x in 0..CELLS {
                let (inner_x, inner_z) = (
                    (INNER_MIN..INNER_MAX).contains(&x),
                    (INNER_MIN..INNER_MAX).contains(&z),
                );
                if refined && inner_x && inner_z {
                    continue;
                }

                let mut corners = [[x, z], [x, z + 1], [x + 1, z + 1], [x + 1, z]];
                let seam = match (refined && inner_x, refined && inner_z) {
                    (_, true) if x == INNER_MAX => Some(0),
                    (true, _) if z + 1 == INNER_MIN => Some(1),
                    (_, true) if x + 1 == INNER_MIN => Some(2),
                    (true, _) if z == INNER_MAX => Some(3),
                    _ => None,
                };
                if let Some(edge) = seam {
                    corners.rotate_left(edge);
                    let [[ax, az], [bx, bz], [cx, cz], [dx, dz]] = corners;
                    let mut previous = coarse[az * SIDE + ax];
                    let pivot = coarse[dz * SIDE + dx];
                    // Fan the coarse cell from its opposite corner so each
                    // fine boundary segment has an identical coarse edge.
                    for step in 1..=RATIO {
                        let x = (ax - INNER_MIN) * (RATIO - step) + (bx - INNER_MIN) * step;
                        let z = (az - INNER_MIN) * (RATIO - step) + (bz - INNER_MIN) * step;
                        let next = fine_index(x, z);
                        indices.extend_from_slice(&[pivot, previous, next]);
                        previous = next;
                    }
                    indices.extend_from_slice(&[pivot, previous, coarse[cz * SIDE + cx]]);
                } else {
                    let [a, b, c, d] = corners.map(|[x, z]| coarse[z * SIDE + x]);
                    indices.extend_from_slice(&[a, b, c, a, c, d]);
                }
            }
        }
        if refined {
            for z in 0..CELLS {
                for x in 0..CELLS {
                    let a = fine_index(x, z);
                    let b = fine_index(x, z + 1);
                    let c = fine_index(x + 1, z + 1);
                    let d = fine_index(x + 1, z);
                    indices.extend_from_slice(&[a, b, c, a, c, d]);
                }
            }
        }
        Self { offsets, indices }
    }
}

fn offset(x: usize, z: usize, step: f32) -> [f32; 2] {
    let half = CELLS as f32 * 0.5;
    [(x as f32 - half) * step, (z as f32 - half) * step]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    #[test]
    fn triangle_and_vertex_budgets() {
        let disabled = SnowGrid::new(0);
        assert!(disabled.offsets.is_empty());
        assert!(disabled.indices.is_empty());

        let coarse = SnowGrid::new(1);
        assert_eq!(coarse.offsets.len(), 16_641);
        assert_eq!(coarse.indices.len(), 32_768 * 3);

        let fine = SnowGrid::new(2);
        assert_eq!(fine.offsets.len(), 32_193);
        assert_eq!(fine.indices.len(), 63_872 * 3);
    }

    #[test]
    fn coverage_and_upwards_winding() {
        for quality in [1, 2] {
            let grid = SnowGrid::new(quality);
            let mut cell_areas = vec![0.0; CELLS * CELLS];
            for triangle in grid.indices.chunks_exact(3) {
                let [a, b, c] =
                    [triangle[0], triangle[1], triangle[2]].map(|i| grid.offsets[i as usize]);
                let twice_area = (b[1] - a[1]) * (c[0] - a[0]) - (b[0] - a[0]) * (c[1] - a[1]);
                assert!(twice_area > 0.0);

                let x = ((a[0].min(b[0]).min(c[0]) + 8.0) / COARSE_STEP) as usize;
                let z = ((a[1].min(b[1]).min(c[1]) + 8.0) / COARSE_STEP) as usize;
                assert!(x < CELLS && z < CELLS);
                assert!(a[0].max(b[0]).max(c[0]) <= (x + 1) as f32 * COARSE_STEP - 8.0);
                assert!(a[1].max(b[1]).max(c[1]) <= (z + 1) as f32 * COARSE_STEP - 8.0);
                cell_areas[z * CELLS + x] += twice_area;
            }
            assert!(cell_areas
                .into_iter()
                .all(|area| area == 2.0 * COARSE_STEP.powi(2)));
        }
    }

    #[test]
    fn seam_edges_are_shared_and_vertices_are_unique() {
        let grid = SnowGrid::new(2);
        let mut points = HashSet::new();
        for [x, z] in &grid.offsets {
            assert!((-8.0..=8.0).contains(x) && (-8.0..=8.0).contains(z));
            assert!(points.insert((x.to_bits(), z.to_bits())));
        }

        let mut used = HashSet::new();
        let mut edges = HashMap::<_, (usize, i32)>::new();
        for triangle in grid.indices.chunks_exact(3) {
            let [a, b, c] = [triangle[0], triangle[1], triangle[2]];
            used.extend([a, b, c]);
            for (p, q) in [(a, b), (b, c), (c, a)] {
                let entry = edges.entry((p.min(q), p.max(q))).or_default();
                entry.0 += 1;
                entry.1 += if p < q { 1 } else { -1 };
            }
        }
        assert_eq!(used.len(), grid.offsets.len());
        let mut boundary_count = 0;
        for ((p, q), (count, direction)) in edges {
            let a = grid.offsets[p as usize];
            let b = grid.offsets[q as usize];
            if (a[0].abs() == 8.0 && a[0] == b[0]) || (a[1].abs() == 8.0 && a[1] == b[1]) {
                assert_eq!(count, 1);
                assert_eq!((a[0] - b[0]).abs() + (a[1] - b[1]).abs(), COARSE_STEP);
                boundary_count += 1;
            } else {
                assert_eq!((count, direction), (2, 0), "edge {a:?} to {b:?}");
            }
        }
        assert_eq!(boundary_count, 4 * CELLS);
    }
}
