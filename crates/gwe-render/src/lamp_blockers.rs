use super::rt_objects::Objects;
use super::{MaterialBatch, Vec3, WorldBlendMode, WorldMesh, WORLD_VERTEX_FLOATS};

#[derive(Default)]
pub(super) struct Blockers {
    lamps: Vec<[f32; 8]>,
    bytes: Vec<u8>,
    triangles: Vec<[(f32, [Vec3; 3]); 8]>,
}

impl Blockers {
    pub(super) fn build(
        mesh: &WorldMesh,
        batches: &[MaterialBatch],
        lamps: &[[f32; 8]],
        dynamic: &Objects,
    ) -> Self {
        if lamps.is_empty() {
            return Self::default();
        }
        // Keep candidates by dominant face axis, oriented toward the lamp so
        // opposite walls are distinct even when winding is inconsistent.
        let empty = [(0.0f32, [Vec3::ZERO; 3]); 8];
        let mut candidates = vec![[empty; 6]; lamps.len()];
        for batch in batches
            .iter()
            .filter(|b| b.blend == WorldBlendMode::Opaque && !b.water)
        {
            let start = batch.index_start as usize;
            for tri in mesh.indices[start..start + batch.index_count as usize].chunks_exact(3) {
                if tri.iter().any(|&v| v as usize >= mesh.vertex_count()) {
                    continue;
                }
                let [a, b, c] = [0, 1, 2].map(|i| {
                    Vec3::from_slice(&mesh.vertices[tri[i] as usize * WORLD_VERTEX_FLOATS..])
                });
                let normal = (b - a).cross(c - a);
                let area = normal.length();
                if !area.is_finite() || area < 0.5 {
                    continue;
                }
                // This table never follows vertex updates. The local depth
                // map and the optional RT layer carry the live silhouette.
                if dynamic.moving_triangle(tri) {
                    continue;
                }
                let center = (a + b + c) / 3.0;
                let lo = a.min(b).min(c);
                let hi = a.max(b).max(c);
                let n = normal.abs();
                let axis = if n.x >= n.y && n.x >= n.z {
                    0
                } else if n.y >= n.z {
                    1
                } else {
                    2
                };
                for (lamp, groups) in lamps.iter().zip(&mut candidates) {
                    let p = Vec3::from_slice(lamp);
                    if p.distance_squared(p.clamp(lo, hi)) >= lamp[3] * lamp[3] {
                        continue;
                    }
                    // Rank by approximate projected solid angle. Ignore the fixture itself.
                    let d = p - center;
                    let facing = normal.dot(d);
                    let projection = facing.abs();
                    if projection < 0.08 * area {
                        continue;
                    }
                    let d2 = d.length_squared().max(0.25);
                    let score = projection / (d2 * d2.sqrt());
                    let side =
                        usize::from(facing.is_sign_negative() != normal[axis].is_sign_negative());
                    let list = &mut groups[axis * 2 + side];
                    if score <= list[7].0 {
                        continue;
                    }
                    // Both ray tests are two-sided. Reversed faces and split vertices
                    // at material seams should only consume one of the eight slots.
                    if list
                        .iter()
                        .take_while(|entry| entry.0 > 0.0)
                        .any(|(_, face)| {
                            face.contains(&a) && face.contains(&b) && face.contains(&c)
                        })
                    {
                        continue;
                    }
                    let i = list.partition_point(|entry| entry.0 >= score);
                    list[i..].rotate_right(1);
                    list[i] = (score, [a, b, c]);
                }
            }
        }
        // Give each direction a chance to cover a two-triangle quad before
        // filling spare slots by score. Keep the packed table dense.
        let mut best = Vec::with_capacity(lamps.len());
        for groups in candidates {
            let mut selected = empty;
            let mut count = 0;
            for range in [0..2, 2..8] {
                let mut pool = groups
                    .iter()
                    .flat_map(|group| &group[range.clone()])
                    .filter(|entry| entry.0 > 0.0)
                    .collect::<Vec<_>>();
                pool.sort_by(|a, b| b.0.total_cmp(&a.0));
                for entry in pool.into_iter().take(8 - count) {
                    selected[count] = *entry;
                    count += 1;
                }
                if count == 8 {
                    break;
                }
            }
            best.push(selected);
        }
        let mut bytes = Vec::with_capacity(lamps.len() * 8 * 48);
        // Keep exact positions until selection ends, then pack edges for both ray tests.
        for (score, tri) in best.iter_mut().flatten() {
            let [a, b, c] = *tri;
            *tri = [a, b - a, c - a];
            for v in *tri {
                for f in v.extend(*score).to_array() {
                    bytes.extend_from_slice(&f.to_le_bytes());
                }
            }
        }
        Self {
            lamps: lamps.to_vec(),
            bytes,
            triangles: best,
        }
    }

    // Match lamp_blocked in lighting.wgsl, including the 25 mm endpoint bias.
    pub(super) fn blocked(&self, index: usize, pos: Vec3) -> bool {
        let delta = Vec3::from_slice(&self.lamps[index]) - pos;
        let bias = 0.025 / delta.length().max(0.001);
        for &(score, [a, e1, e2]) in &self.triangles[index] {
            if score == 0.0 {
                break;
            }
            let h = delta.cross(e2);
            let det = e1.dot(h);
            if det.abs() < 1e-6 {
                continue;
            }
            let s = pos - a;
            let q = s.cross(e1);
            let u = s.dot(h) / det;
            let v = delta.dot(q) / det;
            let t = e2.dot(q) / det;
            if u >= 0.0 && v >= 0.0 && u + v <= 1.0 && t > bias && t < 1.0 - bias {
                return true;
            }
        }
        false
    }

    // The geometry belongs to the uploaded world. A temporary lamp override
    // disables use of this table but must not prevent a later restore.
    pub(super) fn upload_bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(super) fn table(&self, lamps: &[[f32; 8]]) -> Option<&[u8]> {
        (!self.bytes.is_empty() && lamps == self.lamps).then_some(&self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn smoke_segment_stops_at_wall_but_ignores_endpoints() {
        let mut triangles = [(0., [Vec3::ZERO; 3]); 8];
        triangles[0] = (1., [Vec3::new(-1., -1., 1.), Vec3::X * 3., Vec3::Y * 3.]);
        let b = Blockers {
            lamps: vec![[0., 0., 2., 4., 1., 1., 1., 0.]],
            triangles: vec![triangles],
            ..Default::default()
        };
        assert!(b.blocked(0, Vec3::ZERO));
        assert!(!b.blocked(0, Vec3::Z * 0.99));
        assert!(!b.blocked(0, Vec3::Z * 1.5));
        assert!(!b.blocked(0, Vec3::X * 3.));
    }

    #[test]
    fn tessellated_near_wall_leaves_both_halves_of_opposite_wall() {
        let (mut mesh, _, mut batches) = super::super::tests::test_world();
        mesh.vertices.clear();
        mesh.indices.clear();
        for (x, y, z, size) in [
            (-1., -1., 1., 1.),
            (0., -1., 1., 1.),
            (-1., 0., 1., 1.),
            (0., 0., 1., 1.),
            (-1., -1., -4., 2.),
        ] {
            let base = mesh.vertex_count() as u32;
            for (dx, dy) in [(0., 0.), (size, 0.), (size, size), (0., size)] {
                let mut vertex = [0.; WORLD_VERTEX_FLOATS];
                vertex[..3].copy_from_slice(&[x + dx, y + dy, z]);
                mesh.vertices.extend(vertex);
            }
            mesh.indices.extend([0, 1, 2, 0, 2, 3].map(|i| base + i));
        }
        batches[0].index_count = mesh.indices.len() as u32;
        let lamps = [[0., 0., 0., 10., 1., 1., 1., 0.]];
        let b = Blockers::build(&mesh, &batches[..1], &lamps, &Objects::default());
        for x in [-0.5, 0.5] {
            assert!(b.blocked(0, Vec3::new(x, 0., -5.)));
        }
        assert!(b.triangles[0][7].0 > 0.);
    }

    #[test]
    fn repeated_faces_leave_room_for_a_distant_wall() {
        let (mut mesh, _, mut batches) = super::super::tests::test_world();
        mesh.vertices.extend_from_within(..3 * WORLD_VERTEX_FLOATS);
        mesh.indices = [0, 1, 2, 10, 9, 8, 1, 2, 0].repeat(3);
        mesh.indices.extend([4, 5, 6]);
        batches[0].index_count = mesh.indices.len() as u32;
        let lamps = [[-2., 1., 2., 10., 1., 1., 1., 0.]];
        let b = Blockers::build(&mesh, &batches[..1], &lamps, &Objects::default());
        assert!(b.blocked(0, Vec3::new(7., 0., -2.)));
        assert_eq!(b.triangles[0][2].0, 0.);
    }

    #[test]
    fn movable_doors_do_not_leave_static_lamp_shadows() {
        let (mesh, _, batches) = super::super::tests::test_world();
        let lamps = [[0., 1., 2., 10., 1., 1., 1., 0.]];
        let fixed = Blockers::build(&mesh, &batches, &lamps, &Objects::default());
        // The two triangles on the right share vertex 4. Even a partial
        // update to that corner must evict both from the static table.
        let moving = Objects::new(vec![4..5]);
        let live = Blockers::build(&mesh, &batches, &lamps, &moving);
        for y in [0., 2.] {
            assert!(fixed.blocked(0, Vec3::new(4., y, -2.)));
            assert!(!live.blocked(0, Vec3::new(4., y, -2.)));
            assert!(live.blocked(0, Vec3::new(-4., y, -2.)));
        }
    }

    #[test]
    fn lamp_blockers_follow_opaque_world_and_reject_moved_lights() {
        let (mesh, _, mut batches) = super::super::tests::test_world();
        let mut lamps = [[0., 1., 2., 10., 1., 1., 1., 0.]];
        let b = Blockers::build(&mesh, &batches, &lamps, &Objects::default());
        let table = b.table(&lamps).unwrap();
        assert_eq!(table.len(), 384);
        assert!(table.iter().any(|&x| x != 0));
        lamps[0][0] += 1.;
        assert!(b.table(&lamps).is_none());
        for batch in &mut batches {
            batch.blend = WorldBlendMode::AlphaTest;
        }
        assert!(
            Blockers::build(&mesh, &batches, &lamps, &Objects::default())
                .bytes
                .iter()
                .all(|&x| x == 0)
        );
    }
}
