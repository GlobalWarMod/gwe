use super::{MaterialBatch, Vec3, WorldBlendMode, WorldMesh, WORLD_VERTEX_FLOATS};

#[derive(Default)]
pub(super) struct Blockers {
    lamps: Vec<[f32; 8]>,
    bytes: Vec<u8>,
}

impl Blockers {
    pub(super) fn build(mesh: &WorldMesh, batches: &[MaterialBatch], lamps: &[[f32; 8]]) -> Self {
        if lamps.is_empty() {
            return Self::default();
        }
        let mut best = vec![[(0.0f32, [Vec3::ZERO; 3]); 8]; lamps.len()];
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
                let center = (a + b + c) / 3.0;
                let lo = a.min(b).min(c);
                let hi = a.max(b).max(c);
                for (lamp, list) in lamps.iter().zip(&mut best) {
                    let p = Vec3::from_slice(lamp);
                    if p.distance_squared(p.clamp(lo, hi)) >= lamp[3] * lamp[3] {
                        continue;
                    }
                    // Rank by approximate projected solid angle. Ignore the fixture itself.
                    let d = p - center;
                    let projection = normal.dot(d).abs();
                    if projection < 0.08 * area {
                        continue;
                    }
                    let d2 = d.length_squared().max(0.25);
                    let score = projection / (d2 * d2.sqrt());
                    if score <= list[7].0 {
                        continue;
                    }
                    let i = list.partition_point(|entry| entry.0 >= score);
                    list[i..].rotate_right(1);
                    list[i] = (score, [a, b - a, c - a]);
                }
            }
        }
        let mut bytes = Vec::with_capacity(lamps.len() * 8 * 48);
        for (score, tri) in best.into_iter().flatten() {
            for v in tri {
                for f in v.extend(score).to_array() {
                    bytes.extend_from_slice(&f.to_le_bytes());
                }
            }
        }
        Self {
            lamps: lamps.to_vec(),
            bytes,
        }
    }

    pub(super) fn table(&self, lamps: &[[f32; 8]]) -> Option<&[u8]> {
        (!self.bytes.is_empty() && lamps == self.lamps).then_some(&self.bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn lamp_blockers_follow_opaque_world_and_reject_moved_lights() {
        let (mesh, _, mut batches) = super::super::tests::test_world();
        let mut lamps = [[0., 1., 2., 10., 1., 1., 1., 0.]];
        let b = Blockers::build(&mesh, &batches, &lamps);
        let table = b.table(&lamps).unwrap();
        assert_eq!(table.len(), 384);
        assert!(table.iter().any(|&x| x != 0));
        lamps[0][0] += 1.;
        assert!(b.table(&lamps).is_none());
        for batch in &mut batches {
            batch.blend = WorldBlendMode::AlphaTest;
        }
        assert!(Blockers::build(&mesh, &batches, &lamps)
            .bytes
            .iter()
            .all(|&x| x == 0));
    }
}
