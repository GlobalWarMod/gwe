//! Bounding-volume hierarchy over the world visuals for per-cascade shadow
//! caster queries (plan 92 R3).
//!
//! The old per-cascade shadow pass walked `world.bounds` once per cascade
//! (`views * cascades` full scans per frame). This module builds a static
//! binary AABB tree once per world and answers all cascades of a view in a
//! **single traversal** carrying a cascade intersection mask: a subtree whose
//! bounding box misses every remaining cascade frustum is never descended.
//! Visuals with invalid bounds are kept in a conservative `unbounded` list
//! that every cascade includes, matching the pre-BVH behaviour (an invalid
//! AABB was always kept).

use gwe_assets_xray::{Frustum, VisualBounds};

/// Maximum number of visuals in a leaf node.
const LEAF_SIZE: usize = 4;

/// One node of the static BVH. A leaf has `count > 0` and references
/// `leaves[start..start + count]`; an inner node references its two children.
#[derive(Clone, Copy, Debug, Default)]
struct Node {
    min: [f32; 3],
    max: [f32; 3],
    left: u32,
    right: u32,
    start: u32,
    count: u32,
}

/// Statistics of one multi-cascade query (reported per shadow rebuild).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ShadowQueryStats {
    /// BVH nodes whose AABB was tested against the remaining cascade mask.
    pub nodes_visited: u32,
    /// Visual AABBs tested against the cascade frustums.
    pub visuals_tested: u32,
}

/// Static AABB tree of the world visuals plus the invalid-bounds list.
#[derive(Clone, Debug, Default)]
pub(crate) struct ShadowBvh {
    nodes: Vec<Node>,
    /// Visual indices (into `bounds`) in leaf order.
    leaves: Vec<u32>,
    /// Bounds with invalid / non-finite AABB: always considered a caster.
    unbounded: Vec<u32>,
    // Freely moving props are tested separately against their live bounds.
    mobile: Vec<u32>,
}

impl ShadowBvh {
    /// Builds the BVH once per world over the valid bounds (`index_count >= 3`
    /// visuals are collected here; empty visuals are ignored by the query).
    pub(crate) fn build(bounds: &[VisualBounds]) -> Self {
        Self::with_mobile(bounds, &[])
    }

    pub(crate) fn with_mobile(bounds: &[VisualBounds], sorted_ids: &[u32]) -> Self {
        let mut mobile = Vec::with_capacity(sorted_ids.len());
        let mut order: Vec<u32> = Vec::with_capacity(bounds.len());
        let mut unbounded = Vec::new();
        for (i, b) in bounds.iter().enumerate() {
            if b.index_count < 3 {
                continue;
            }
            if !sorted_ids.is_empty() && sorted_ids.binary_search(&b.visual).is_ok() {
                mobile.push(i as u32);
            } else if b.is_valid() && bounds_are_finite(b) {
                order.push(i as u32);
            } else {
                unbounded.push(b.visual);
            }
        }
        let mut nodes = Vec::with_capacity(order.len().max(1));
        let mut leaves = Vec::with_capacity(order.len());
        if !order.is_empty() {
            let centroids: Vec<[f32; 3]> = bounds
                .iter()
                .map(|b| [(b.min[0] + b.max[0]) * 0.5, (b.min[1] + b.max[1]) * 0.5, (b.min[2] + b.max[2]) * 0.5])
                .collect();
            build_node(&mut order, &centroids, bounds, &mut nodes, &mut leaves);
        }
        Self {
            nodes,
            leaves,
            unbounded,
            mobile,
        }
    }

    /// Collects the shadow-caster visual ids of every cascade in one
    /// traversal: `out[c]` receives the visual ids whose AABB intersects
    /// `frustums[c]` (invalid bounds and all visuals of the `unbounded` list
    /// are included in every cascade). `hidden[visual] == true` visuals are
    /// skipped. `out` must have at least `frustums.len()` entries; each is
    /// cleared first.
    pub(crate) fn casters(
        &self,
        bounds: &[VisualBounds],
        frustums: &[Frustum],
        hidden: &[bool],
        out: &mut [Vec<u32>],
        stats: &mut ShadowQueryStats,
    ) {
        *stats = ShadowQueryStats::default();
        let n = frustums.len().min(out.len());
        for slot in out.iter_mut().take(n) {
            slot.clear();
        }
        if n == 0 {
            return;
        }
        let full_mask: u32 = if n >= 32 { u32::MAX } else { (1u32 << n) - 1 };
        if !self.nodes.is_empty() {
            self.visit(0, bounds, frustums, hidden, full_mask, out, stats);
        }
        for &index in &self.mobile {
            let b = &bounds[index as usize];
            if hidden.get(b.visual as usize).copied().unwrap_or(false) {
                continue;
            }
            stats.visuals_tested += 1;
            for (f, slot) in frustums.iter().zip(out.iter_mut()) {
                if !b.is_valid() || !bounds_are_finite(b) || f.intersects_aabb(b.min, b.max) {
                    slot.push(b.visual);
                }
            }
        }
        // Invalid bounds are always kept for every cascade (conservative).
        for &visual in &self.unbounded {
            if hidden.get(visual as usize).copied().unwrap_or(false) {
                continue;
            }
            stats.visuals_tested += 1;
            for slot in out.iter_mut().take(n) {
                slot.push(visual);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn visit(
        &self,
        node_idx: u32,
        bounds: &[VisualBounds],
        frustums: &[Frustum],
        hidden: &[bool],
        mask: u32,
        out: &mut [Vec<u32>],
        stats: &mut ShadowQueryStats,
    ) {
        let Some(node) = self.nodes.get(node_idx as usize) else {
            return;
        };
        stats.nodes_visited += 1;
        let mut sub_mask = 0u32;
        for (c, frustum) in frustums.iter().enumerate() {
            if mask & (1 << c) != 0 && frustum.intersects_aabb(node.min, node.max) {
                sub_mask |= 1 << c;
            }
        }
        if sub_mask == 0 {
            return;
        }
        if node.count > 0 {
            let start = node.start as usize;
            let end = start + node.count as usize;
            for &bi in self.leaves.get(start..end).unwrap_or(&[]) {
                let Some(b) = bounds.get(bi as usize) else {
                    continue;
                };
                stats.visuals_tested += 1;
                if hidden.get(b.visual as usize).copied().unwrap_or(false) {
                    continue;
                }
                for (c, frustum) in frustums.iter().enumerate() {
                    if sub_mask & (1 << c) == 0 {
                        continue;
                    }
                    if b.is_valid() && !frustum.intersects_aabb(b.min, b.max) {
                        continue;
                    }
                    out[c].push(b.visual);
                }
            }
        } else {
            self.visit(node.left, bounds, frustums, hidden, sub_mask, out, stats);
            self.visit(node.right, bounds, frustums, hidden, sub_mask, out, stats);
        }
    }

    /// Number of BVH nodes (diagnostics / tests).
    #[cfg(test)]
    pub(crate) fn node_count(&self) -> usize {
        self.nodes.len()
    }
}

fn bounds_are_finite(b: &VisualBounds) -> bool {
    b.min.iter().chain(b.max.iter()).all(|v| v.is_finite())
        && (0..3).all(|k| b.min[k] <= b.max[k])
}

fn build_node(
    order: &mut [u32],
    centroids: &[[f32; 3]],
    bounds: &[VisualBounds],
    nodes: &mut Vec<Node>,
    leaves: &mut Vec<u32>,
) -> u32 {
    let idx = nodes.len() as u32;
    nodes.push(Node::default());
    let mut node = Node {
        min: [f32::INFINITY; 3],
        max: [f32::NEG_INFINITY; 3],
        ..Node::default()
    };
    let mut cmin = [f32::INFINITY; 3];
    let mut cmax = [f32::NEG_INFINITY; 3];
    for &i in order.iter() {
        let b = &bounds[i as usize];
        let c = centroids[i as usize];
        for k in 0..3 {
            node.min[k] = node.min[k].min(b.min[k]);
            node.max[k] = node.max[k].max(b.max[k]);
            cmin[k] = cmin[k].min(c[k]);
            cmax[k] = cmax[k].max(c[k]);
        }
    }
    if order.len() <= LEAF_SIZE {
        node.start = leaves.len() as u32;
        node.count = order.len() as u32;
        leaves.extend_from_slice(order);
        nodes[idx as usize] = node;
        return idx;
    }
    let mut axis = 0usize;
    for k in 1..3 {
        if cmax[k] - cmin[k] > cmax[axis] - cmin[axis] {
            axis = k;
        }
    }
    let mid = order.len() / 2;
    order.select_nth_unstable_by(mid, |&a, &b| {
        centroids[a as usize][axis].total_cmp(&centroids[b as usize][axis])
    });
    let (left_slice, right_slice) = order.split_at_mut(mid);
    let left = build_node(left_slice, centroids, bounds, nodes, leaves);
    let right = build_node(right_slice, centroids, bounds, nodes, leaves);
    node.left = left;
    node.right = right;
    node.count = 0;
    nodes[idx as usize] = node;
    idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use gwe_assets_xray::BoundsSource;

    fn bounds_at(visual: u32, center: [f32; 3], half: f32) -> VisualBounds {
        VisualBounds {
            visual,
            vtype: 1,
            shader_id: 0,
            min: [center[0] - half, center[1] - half, center[2] - half],
            max: [center[0] + half, center[1] + half, center[2] + half],
            center,
            radius: half * 3f32.sqrt(),
            sector: Some(0),
            batch: None,
            index_count: 6,
            source: BoundsSource::OgfHeader,
        }
    }

    fn frustum(eye: [f32; 3], forward: [f32; 3], near: f32, far: f32) -> Frustum {
        Frustum::from_camera(eye, forward, [0.0, 1.0, 0.0], 60.0, 16.0 / 9.0, near, far)
    }

    /// Brute-force oracle: every visual tested against every cascade frustum.
    fn oracle(
        bounds: &[VisualBounds],
        frustums: &[Frustum],
        hidden: &[bool],
    ) -> Vec<Vec<u32>> {
        let mut out = vec![Vec::new(); frustums.len()];
        for b in bounds {
            if b.index_count < 3 || hidden.get(b.visual as usize).copied().unwrap_or(false) {
                continue;
            }
            for (c, f) in frustums.iter().enumerate() {
                if b.is_valid() && !f.intersects_aabb(b.min, b.max) {
                    continue;
                }
                out[c].push(b.visual);
            }
        }
        for list in out.iter_mut() {
            list.sort_unstable();
        }
        out
    }

    #[test]
    fn multi_cascade_query_matches_brute_force_and_prunes_subtrees() {
        // 64 separated boxes in an 8x8 grid on the ground.
        let mut bounds = Vec::new();
        for x in 0..8 {
            for z in 0..8 {
                let visual = x * 8 + z;
                bounds.push(bounds_at(
                    visual,
                    [x as f32 * 20.0, 1.0, z as f32 * 20.0],
                    0.5,
                ));
            }
        }
        let bvh = ShadowBvh::build(&bounds);
        assert!(bvh.node_count() > 0);
        // Cascade 0 looks at the near corner (only a few boxes), cascade 1 at
        // the far corner; the two frustums cover disjoint regions.
        let f0 = frustum([0.0, 2.0, 0.0], [0.0, 0.0, 1.0], 0.1, 15.0);
        let f1 = frustum([140.0, 2.0, 140.0], [-1.0, 0.0, -1.0], 0.1, 30.0);
        let frustums = [f0, f1];
        let hidden = vec![false; bounds.len()];
        let mut out = [Vec::new(), Vec::new()];
        let mut stats = ShadowQueryStats::default();
        bvh.casters(&bounds, &frustums, &hidden, &mut out, &mut stats);
        let expect = oracle(&bounds, &frustums, &hidden);
        let mut got0 = out[0].clone();
        got0.sort_unstable();
        let mut got1 = out[1].clone();
        got1.sort_unstable();
        assert_eq!(got0, expect[0], "cascade 0 casters");
        assert_eq!(got1, expect[1], "cascade 1 casters");
        let total_matches = expect[0].len() + expect[1].len();
        assert!(total_matches > 0, "the test frustums must hit some boxes");
        assert!(
            (stats.visuals_tested as usize) < bounds.len() * frustums.len(),
            "BVH must prune: tested {} vs brute force {}",
            stats.visuals_tested,
            bounds.len() * frustums.len()
        );
        assert!(stats.nodes_visited > 0);
        // Hidden visuals are excluded from every cascade.
        let mut hidden_one = vec![false; bounds.len()];
        if let Some(&first) = expect[0].first() {
            hidden_one[first as usize] = true;
            bvh.casters(&bounds, &frustums, &hidden_one, &mut out, &mut stats);
            assert!(!out[0].contains(&first), "hidden caster skipped");
            let expect_hidden = oracle(&bounds, &frustums, &hidden_one);
            let mut got0 = out[0].clone();
            got0.sort_unstable();
            let mut got1 = out[1].clone();
            got1.sort_unstable();
            assert_eq!(got0, expect_hidden[0]);
            assert_eq!(got1, expect_hidden[1]);
        }
    }

    #[test]
    fn invalid_bounds_are_kept_for_every_cascade() {
        let mut bounds = vec![
            bounds_at(0, [0.0, 1.0, 0.0], 0.5),
            bounds_at(1, [500.0, 1.0, 500.0], 0.5),
        ];
        // Make visual 1's box invalid (non-finite).
        bounds[1].min = [f32::NAN; 3];
        bounds[1].max = [f32::NAN; 3];
        let bvh = ShadowBvh::build(&bounds);
        let frustums = [
            frustum([0.0, 2.0, 0.0], [0.0, 0.0, -1.0], 0.1, 10.0),
            frustum([600.0, 2.0, 600.0], [-1.0, 0.0, -1.0], 0.1, 10.0),
        ];
        let hidden = vec![false; bounds.len()];
        let mut out = [Vec::new(), Vec::new()];
        let mut stats = ShadowQueryStats::default();
        bvh.casters(&bounds, &frustums, &hidden, &mut out, &mut stats);
        let expect = oracle(&bounds, &frustums, &hidden);
        assert!(out[0].contains(&1) && out[1].contains(&1), "invalid kept");
        let mut got0 = out[0].clone();
        got0.sort_unstable();
        let mut got1 = out[1].clone();
        got1.sort_unstable();
        assert_eq!(got0, expect[0]);
        assert_eq!(got1, expect[1]);
    }
}
