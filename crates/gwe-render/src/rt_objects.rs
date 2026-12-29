use super::WORLD_VERTEX_FLOATS;
use std::ops::Range;

const MAX_INDICES: usize = 65_536 * 3;

#[derive(Default)]
pub(super) struct Objects {
    ranges: Vec<Range<usize>>,
    sources: Vec<u32>,
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
    overflow: bool,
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

    pub fn split(&mut self, part: &[u32], fixed: &mut Vec<u32>) {
        if self.ranges.is_empty() {
            fixed.extend_from_slice(part);
            return;
        }
        for tri in part.chunks_exact(3) {
            if !tri
                .iter()
                .any(|&v| self.contains(v as usize..v as usize + 1))
            {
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
    fn overflow_never_publishes_partial_geometry() {
        let mut objects = Objects::new(vec![0..3]);
        objects.split(&vec![0; MAX_INDICES + 3], &mut Vec::new());
        objects.finish(&[[0.; 3]; 3]);
        assert!(objects.triangles().1.is_empty());
    }
}
