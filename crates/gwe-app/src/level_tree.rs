//! World-space baking of instanced tree visuals (`MT_TREE_ST`, `MT_TREE_PM`).
//!
//! A compiled level stores all tree instances in shared `level.geom` vertex /
//! index slices (`OGF_GCONTAINER`); every instance places its copy of the
//! local-space vertices with its own `OGF_TREEDEF2` transform (`Fmatrix
//! xform`, `c_scale`, `c_bias`; X-Ray `FTreeVisual::Render` feeds it to the
//! `deffer_tree*` vertex shader). The renderer here draws plain world-space
//! batches, so each instance gets its own transformed copy of its vertex
//! slice (§2 of the level-visual diagnostic report).
//!
//! The decoded merged vertex layout is `pos(3) uv(2) normal(3) lm_uv(2)` =
//! [`WORLD_VERTEX_FLOATS`] floats; positions and normals are transformed,
//! UVs / lightmap UVs are copied unchanged (local UVs do not depend on the
//! instance placement, as in X-Ray).

use gwe_assets_xray::ogf::OgfTreeDef;
use gwe_render::WORLD_VERTEX_FLOATS;

/// Result of baking one tree instance into the merged world vertex array.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct BakedTree {
    /// First vertex id of the copy inside the merged vertex array.
    pub base: u32,
    /// Vertices copied.
    pub count: u32,
    /// World-space AABB of the transformed positions:
    /// `[min.x, min.y, min.z, max.x, max.y, max.z]`.
    pub bbox: [f32; 6],
}

/// Appends a world-space copy of `count` vertices of the decoded merged vertex
/// array (`vertices`, [`WORLD_VERTEX_FLOATS`] floats per vertex) starting at
/// vertex id `src_base`, transforming positions with [`OgfTreeDef::transform_point`]
/// and normals with [`OgfTreeDef::transform_normal`]. Returns the new vertex
/// slot base, the copied count and the transformed AABB.
///
/// `count` is clamped to the vertices actually present; a zero count appends
/// nothing and returns `base == count == 0` with an empty bbox.
pub(crate) fn bake_tree_vertices(
    vertices: &mut Vec<f32>,
    src_base: u32,
    count: u32,
    xform: &OgfTreeDef,
) -> BakedTree {
    let stride = WORLD_VERTEX_FLOATS;
    let total = (vertices.len() / stride) as u32;
    let count = count.min(total.saturating_sub(src_base));
    if count == 0 {
        return BakedTree {
            base: 0,
            count: 0,
            bbox: [0.0; 6],
        };
    }
    let new_base = total;
    vertices.reserve(count as usize * stride);
    let mut bbox = [f32::INFINITY, f32::INFINITY, f32::INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY];
    let mut v = [0.0f32; WORLD_VERTEX_FLOATS];
    for i in 0..count {
        let src = (src_base + i) as usize * stride;
        v.copy_from_slice(&vertices[src..src + stride]);
        let p = xform.transform_point([v[0], v[1], v[2]]);
        let n = xform.transform_normal([v[5], v[6], v[7]]);
        v[0] = p[0];
        v[1] = p[1];
        v[2] = p[2];
        v[5] = n[0];
        v[6] = n[1];
        v[7] = n[2];
        for k in 0..3 {
            if p[k] < bbox[k] {
                bbox[k] = p[k];
            }
            if p[k] > bbox[3 + k] {
                bbox[3 + k] = p[k];
            }
        }
        vertices.extend_from_slice(&v);
    }
    BakedTree {
        base: new_base,
        count,
        bbox,
    }
}

/// Largest per-axis difference between a baked AABB and an `OGF_HEADER` box
/// (both `[min.x, min.y, min.z, max.x, max.y, max.z]`); `None` when either box
/// is non-finite.
pub(crate) fn bbox_max_diff(a: [f32; 6], b: [f32; 6]) -> Option<f32> {
    if !a.iter().chain(b.iter()).all(|v| v.is_finite()) {
        return None;
    }
    let mut m = 0.0f32;
    for i in 0..6 {
        m = m.max((a[i] - b[i]).abs());
    }
    Some(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vertex layout constants match `gwe_render` (pos 0..3, uv 3..5,
    /// normal 5..8, lm_uv 8..10).
    fn vertex(pos: [f32; 3], uv: [f32; 2], nrm: [f32; 3], lm: [f32; 2]) -> [f32; 10] {
        [
            pos[0], pos[1], pos[2], uv[0], uv[1], nrm[0], nrm[1], nrm[2], lm[0], lm[1],
        ]
    }

    /// Translation-only transform, as in the factory level (`xform` row 3 =
    /// `(224.871, 6.31, -260.492)`).
    fn translation(t: [f32; 3]) -> OgfTreeDef {
        let mut d = OgfTreeDef::default();
        d.xform[3][0] = t[0];
        d.xform[3][1] = t[1];
        d.xform[3][2] = t[2];
        d
    }

    #[test]
    fn bake_applies_translation_and_keeps_uvs() {
        let mut verts: Vec<f32> = Vec::new();
        let a = vertex([1.0, 2.0, 3.0], [0.25, 0.5], [0.0, 1.0, 0.0], [0.1, 0.2]);
        let b = vertex([-1.0, 4.0, -2.0], [0.75, 0.5], [1.0, 0.0, 0.0], [0.3, 0.4]);
        verts.extend_from_slice(&a);
        verts.extend_from_slice(&b);
        // Leading unrelated vertex: source starts at id 1, so add a dummy.
        let dummy = vertex([9.0, 9.0, 9.0], [0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 0.0]);
        let mut verts2 = Vec::new();
        verts2.extend_from_slice(&dummy);
        verts2.extend_from_slice(&verts);
        let t = translation([100.0, -5.0, 20.0]);
        let out = bake_tree_vertices(&mut verts2, 1, 2, &t);
        assert_eq!(out.base, 3);
        assert_eq!(out.count, 2);
        // Vertices 0..2 untouched; 3..5 are the transformed copies.
        let copy0 = &verts2[3 * 10..4 * 10];
        assert_eq!(&copy0[0..3], &[101.0, -3.0, 23.0]);
        assert_eq!(&copy0[3..5], &[0.25, 0.5], "uv unchanged");
        assert_eq!(&copy0[5..8], &[0.0, 1.0, 0.0], "translation keeps normals");
        assert_eq!(&copy0[8..10], &[0.1, 0.2], "lightmap uv unchanged");
        let copy1 = &verts2[4 * 10..5 * 10];
        assert_eq!(&copy1[0..3], &[99.0, -1.0, 18.0]);
        assert_eq!(&copy1[5..8], &[1.0, 0.0, 0.0]);
        assert_eq!(out.bbox, [99.0, -3.0, 18.0, 101.0, -1.0, 23.0]);
    }

    #[test]
    fn bake_rotates_normals_with_the_upper_3x3_inverse_transpose() {
        // 90 deg yaw about Y: (x, y, z) -> (z, y, -x) in X-Ray row-vector form
        // (`p'_j = sum_i p_i m[i][j]`), i.e. rows of the upper 3x3 are
        // [0,0,-1], [0,1,0], [1,0,0].
        let mut d = OgfTreeDef::default();
        d.xform = [
            [0.0, 0.0, -1.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [1.0, 0.0, 0.0, 0.0],
            [10.0, 0.0, 5.0, 1.0],
        ];
        assert_eq!(d.transform_point([1.0, 2.0, 3.0]), [13.0, 2.0, 4.0]);
        // Rotation keeps normals unit length and rotates them identically.
        let n = d.transform_normal([1.0, 0.0, 0.0]);
        assert!((n[0]).abs() < 1e-6 && n[1].abs() < 1e-6 && (n[2] + 1.0).abs() < 1e-6, "n = {n:?}");
        // Non-uniform scale: normals must stay perpendicular to their plane.
        // Scale x by 2 in the same rotation: a normal along X becomes 0.5 * X.
        let mut s = d;
        s.xform[0] = [0.0, 0.0, -0.5, 0.0];
        let n = s.transform_normal([1.0, 0.0, 0.0]);
        assert!((n[0]).abs() < 1e-6 && (n[2] + 1.0).abs() < 1e-6, "n = {n:?}");
        // Singular matrix falls back to the direction transform.
        let mut z = OgfTreeDef::default();
        z.xform[0][0] = 0.0;
        let n = z.transform_normal([0.0, 1.0, 0.0]);
        assert_eq!(n, [0.0, 1.0, 0.0]);
        // Non-finite transform is reported as unusable.
        let mut bad = OgfTreeDef::default();
        bad.xform[2][1] = f32::NAN;
        assert!(!bad.is_finite());
    }

    #[test]
    fn transform_helpers_match_xray_row_vector_convention() {
        // `Fmatrix::transform_tiny`: p'_j = sum_i p_i * m[i][j] + m[3][j];
        // `transform_dir` drops the translation.
        let mut d = OgfTreeDef::default();
        d.xform = [
            [1.0, 2.0, 3.0, 0.0],
            [4.0, 5.0, 6.0, 0.0],
            [7.0, 8.0, 9.0, 0.0],
            [10.0, 11.0, 12.0, 1.0],
        ];
        let p = d.transform_point([1.0, 0.0, 0.0]);
        assert_eq!(p, [1.0 + 10.0, 2.0 + 11.0, 3.0 + 12.0]);
        let p = d.transform_point([0.0, 1.0, 0.0]);
        assert_eq!(p, [4.0 + 10.0, 5.0 + 11.0, 6.0 + 12.0]);
        let p = d.transform_point([0.0, 0.0, 1.0]);
        assert_eq!(p, [7.0 + 10.0, 8.0 + 11.0, 9.0 + 12.0]);
        assert_eq!(d.transform_dir([0.0, 0.0, 1.0]), [7.0, 8.0, 9.0]);
    }

    #[test]
    fn bake_clamps_to_available_vertices() {
        let mut verts = vec![0.0f32; 10 * 2];
        let out = bake_tree_vertices(&mut verts, 1, 5, &OgfTreeDef::default());
        assert_eq!(out.count, 1, "only one vertex after src_base");
        let out = bake_tree_vertices(&mut verts, 10, 5, &OgfTreeDef::default());
        assert_eq!((out.base, out.count), (0, 0));
    }

    #[test]
    fn bbox_diff_is_per_axis_max() {
        let a = [0.0, 0.0, 0.0, 1.0, 1.0, 1.0];
        let b = [0.05, 0.0, -0.02, 1.0, 1.1, 1.0];
        assert!((bbox_max_diff(a, b).unwrap() - 0.1).abs() < 1e-6);
        assert!(bbox_max_diff([f32::NAN; 6], b).is_none());
    }
}
