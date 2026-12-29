use super::{Mat4, Vec3, WORLD_VERTEX_FLOATS};

struct Body {
    current: Mat4,
    drawn: Mat4,
    half: Vec3,
}

pub(super) const RIGID_FLOATS: usize = 40;
pub(super) const RIGID_LIMIT: usize = 8;
use std::ops::Range;

const MAX_INDICES: usize = 65_536 * 3;

#[derive(Default)]
pub(super) struct Objects {
    ranges: Vec<Range<usize>>,
    sources: Vec<u32>,
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
    overflow: bool,
    bodies: std::collections::BTreeMap<usize, Body>,
}

impl Objects {
    pub fn new(mut ranges: Vec<Range<usize>>) -> Self {
        ranges.retain(|r| !r.is_empty());
        ranges.sort_unstable_by_key(|r| r.start);
        ranges.dedup_by(|later, earlier| {
            if later.start > earlier.end {
                return false;
            }
            earlier.end = earlier.end.max(later.end);
            true
        });
        Self {
            ranges,
            ..Self::default()
        }
    }

    fn contains(&self, range: Range<usize>) -> bool {
        let i = self.ranges.partition_point(|r| r.end <= range.start);
        self.ranges
            .get(i)
            .is_some_and(|r| r.start <= range.start && range.end <= r.end)
    }

    // A single movable vertex invalidates a triangle in any static shadow cache.
    pub(super) fn moving_triangle(&self, tri: &[u32]) -> bool {
        !self.ranges.is_empty()
            && tri
                .iter()
                .any(|&v| self.contains(v as usize..v as usize + 1))
    }

    pub fn split(&mut self, part: &[u32], fixed: &mut Vec<u32>) {
        if self.ranges.is_empty() {
            fixed.extend_from_slice(part);
            return;
        }
        for tri in part.chunks_exact(3) {
            if !self.moving_triangle(tri) {
                fixed.extend_from_slice(tri);
            } else if self.indices.len() < MAX_INDICES {
                self.indices.extend_from_slice(tri);
            } else {
                self.overflow = true;
            }
        }
    }

    pub fn finish(&mut self, positions: &[[f32; 3]]) {
        if self.overflow {
            log::warn!("RT moving objects exceed 65536 triangles, disabling their RT geometry");
            self.indices.clear();
            return;
        }
        // Keep only referenced vertices, including fixed corners of mixed triangles.
        self.sources.clone_from(&self.indices);
        self.sources.sort_unstable();
        self.sources.dedup();
        self.positions = self
            .sources
            .iter()
            .map(|&v| positions[v as usize])
            .collect();
        for index in &mut self.indices {
            *index = self.sources.binary_search(index).unwrap() as u32;
        }
    }

    pub fn update(&mut self, range: Range<usize>, data: &[f32]) -> bool {
        if !self.contains(range.clone()) {
            self.positions.clear();
            self.indices.clear();
            self.sources.clear();
            return false;
        }
        let first = self
            .sources
            .partition_point(|&v| (v as usize) < range.start);
        for (i, &v) in self.sources.iter().enumerate().skip(first) {
            if v as usize >= range.end {
                break;
            }
            let start = (v as usize - range.start) * WORLD_VERTEX_FLOATS;
            self.positions[i].copy_from_slice(&data[start..start + 3]);
        }
        true
    }

    pub fn pose(&mut self, vertices: Range<usize>, rest: Vec3, half: Vec3, pose: Mat4) {
        if !self.contains(vertices.clone()) || !pose.is_finite() || !half.is_finite() {
            return;
        }
        let body = self.bodies.entry(vertices.start).or_insert_with(|| Body {
            current: pose,
            drawn: Mat4::from_translation(rest),
            half,
        });
        body.current = pose;
    }

    // Consume pending simulation changes once per primary history frame.
    pub fn capture(&mut self, dest: &mut [f32], eye: Vec3) -> usize {
        let mut count = 0;
        for body in self.bodies.values_mut() {
            let previous = std::mem::replace(&mut body.drawn, body.current);
            if previous == body.current {
                continue;
            }
            let center = body.current.w_axis.truncate();
            let old = previous.w_axis.truncate();
            let radius = body.half.length() + 0.02;
            if center.distance_squared(eye).min(old.distance_squared(eye)) > (16. + radius).powi(2)
            {
                continue;
            }
            if count == RIGID_LIMIT {
                // Invalidate only the union of excess bodies, including the last slot.
                let slot = &mut dest[(count - 1) * RIGID_FLOATS..];
                let lo = Vec3::from_slice(&slot[32..]);
                let hi = if slot[35] < 0. {
                    Vec3::from_slice(&slot[36..])
                } else {
                    Vec3::from_slice(&slot[28..])
                };
                let pad = Vec3::splat(slot[35].max(0.));
                let low = (lo.min(hi) - pad).min(center.min(old) - Vec3::splat(radius));
                let high = (hi.max(lo) + pad).max(center.max(old) + Vec3::splat(radius));
                slot[32..35].copy_from_slice(&low.to_array());
                slot[35] = -1.;
                slot[36..39].copy_from_slice(&high.to_array());
                continue;
            }
            let slot = &mut dest[count * RIGID_FLOATS..];
            slot[..16].copy_from_slice(&body.current.inverse().to_cols_array());
            slot[16..32].copy_from_slice(&previous.to_cols_array());
            slot[32..36].copy_from_slice(&center.extend(radius).to_array());
            slot[36..39].copy_from_slice(&body.half.to_array());
            count += 1;
        }
        count
    }

    pub fn reset_motion(&mut self) {
        self.bodies.clear();
    }

    pub fn triangles(&self) -> (&[[f32; 3]], &[u32]) {
        (&self.positions, &self.indices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_props_keep_static_gap_and_follow_partial_raster_writes() {
        let mut objects = Objects::new(vec![6..9, 0..3]);
        let mut fixed = Vec::new();
        objects.split(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 2, 3, 6], &mut fixed);
        objects.finish(&[[1.; 3]; 9]);
        assert_eq!(fixed, [3, 4, 5]);
        assert_eq!(objects.indices, [0, 1, 2, 4, 5, 6, 2, 3, 4]);
        let mut frame = [0.; WORLD_VERTEX_FLOATS];
        frame[..3].copy_from_slice(&[4., 5., 6.]);
        assert!(objects.update(6..7, &frame));
        assert_eq!(objects.positions[4], [4., 5., 6.]);
        assert_eq!(objects.positions[3], [1.; 3]);
        assert!(!objects.update(3..4, &frame));
        assert!(objects.triangles().0.is_empty() && objects.triangles().1.is_empty());
    }

    #[test]
    fn rigid_history_uses_drawn_pose_across_multiple_physics_ticks() {
        let mut objects = Objects::new(vec![2..6]);
        let mut data = [0.; RIGID_FLOATS * RIGID_LIMIT];
        for x in [1., 2.] {
            objects.pose(
                2..6,
                Vec3::ZERO,
                Vec3::ONE,
                Mat4::from_translation(Vec3::X * x),
            );
        }
        assert_eq!(objects.capture(&mut data, Vec3::ZERO), 1);
        assert_eq!(data[28], 0.);
        assert_eq!(data[32], 2.);
        assert_eq!(objects.capture(&mut data, Vec3::ZERO), 0);
        let turn = Mat4::from_rotation_y(std::f32::consts::FRAC_PI_2);
        objects.pose(2..6, Vec3::ZERO, Vec3::ONE, turn);
        assert_eq!(objects.capture(&mut data, Vec3::ZERO), 1);
        let prev = Mat4::from_cols_slice(&data[16..]) * Mat4::from_cols_slice(&data);
        assert!(
            prev.transform_point3(turn.transform_point3(Vec3::X))
                .distance(Vec3::X * 3.)
                < 1e-5
        );
    }

    #[test]
    fn overflow_never_publishes_partial_geometry() {
        let mut objects = Objects::new(vec![0..3]);
        objects.split(&vec![0; MAX_INDICES + 3], &mut Vec::new());
        objects.finish(&[[0.; 3]; 3]);
        assert!(objects.triangles().1.is_empty());
    }
}
