//! Precomputed visibility mask of the first-person body model (plan 48,
//! wave 2C; requirements plan 46 §3.5 / plan 47).
//!
//! The body model (`actor_visual` of the worn suit, or `[actor] visual`
//! without a suit) is the full third-person character mesh: head, torso, arms
//! and legs. In the first person only the lower part is wanted. "Hiding bones"
//! at runtime does not work for a skinned mesh — a vertex is weighted to up to
//! four bones and its triangles stay in the index buffer — so the mask is
//! applied **once at load time**:
//!
//! * every vertex gets its dominant bone (the influence with the largest
//!   weight);
//! * a triangle is kept when at least [`BodyMask::min_votes`] of its three
//!   vertices have a visible dominant bone;
//! * the kept triangles form a new index buffer and the vertices no longer
//!   referenced by any kept triangle are removed from the vertex buffer (the
//!   mesh is compacted, so the GPU never skins them).
//!
//! The hot path never touches the mask: the filtered [`SkinnedMesh`] is
//! uploaded once to `HudLayer::Body` and the bone palette is the full
//! skeleton, so the kept part still deforms with the animated hips/knees/feet.
//!
//! # Presets
//!
//! * [`BodyMask::lower_body`] (`--body-mask lower`, the default): legs and
//!   pelvis with the waist closed at the cut. The spine, arms and head are
//!   hidden so the camera stays outside the mesh.
//! * [`BodyMask::all`] (`--body-mask all`): no filtering — the whole model
//!   (diagnostics / screenshots; the arms and head are then drawn too).
//! * [`BodyMask::from_bones`]: any custom bone list (the mask is data, not a
//!   hardcoded `if`), so a different skeleton only needs a different list.

use gwe_render::{SkinnedMesh, SkinnedVertex};

/// Name of the default (`LowerBody`) preset.
pub const LOWER_BODY_PRESET: &str = "lower";

/// Bone names of the `LowerBody` preset — real `bip01_*` bones of the GW
/// character skeletons (`meshes/actors/stalker_hero/stalker_hero_1.ogf` and
/// the `actor_visual` suit models).
pub const LOWER_BODY_BONES: &[&str] = &[
    "bip01_pelvis",
    "bip01_l_thigh",
    "bip01_r_thigh",
    "bip01_l_calf",
    "bip01_r_calf",
    "bip01_l_foot",
    "bip01_r_foot",
    "bip01_l_toe0",
    "bip01_r_toe0",
];

/// Default minimum number of a triangle's vertices whose dominant bone must be
/// visible for the triangle to be kept (`2` of 3 — a triangle straddling the
/// waist keeps the two lower vertices' side).
pub const DEFAULT_MIN_VOTES: u8 = 2;

/// Visibility mask of the first-person body model (data + presets).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyMask {
    /// Preset / configuration name (logs, stats, `--body-mask`).
    pub name: String,
    /// Visible bones (lower-case names); `None` = the whole model is visible.
    pub bones: Option<Vec<String>>,
    /// Minimum number of visible-dominant vertices of a triangle (`1..=3`).
    pub min_votes: u8,
}

impl BodyMask {
    /// Default preset: legs and pelvis with a closed waist.
    pub fn lower_body() -> Self {
        Self::from_bones(LOWER_BODY_PRESET, LOWER_BODY_BONES)
    }

    /// No filtering: the whole model (diagnostics / screenshots).
    pub fn all() -> Self {
        Self {
            name: "all".to_string(),
            bones: None,
            min_votes: 1,
        }
    }

    /// Custom mask from an explicit bone-name list (case-insensitive).
    pub fn from_bones(name: &str, bones: &[&str]) -> Self {
        Self {
            name: name.to_ascii_lowercase(),
            bones: Some(bones.iter().map(|b| b.to_ascii_lowercase()).collect()),
            min_votes: DEFAULT_MIN_VOTES,
        }
    }

    /// Overrides the triangle vote threshold (clamped to `1..=3`).
    #[allow(dead_code)]
    pub fn with_min_votes(mut self, votes: u8) -> Self {
        self.min_votes = votes.clamp(1, 3);
        self
    }

    /// `true` when the bone `name` is visible under this mask.
    pub fn is_visible_bone(&self, name: &str) -> bool {
        match &self.bones {
            None => true,
            Some(bones) => bones.iter().any(|b| b.eq_ignore_ascii_case(name)),
        }
    }

    /// `true` when the mask keeps everything (`BodyMask::all`).
    #[allow(dead_code)]
    pub fn is_unfiltered(&self) -> bool {
        self.bones.is_none()
    }
}

/// Summary of what the mask did to the model (printed once at load, tests).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MaskStats {
    /// Preset / mask name.
    pub preset: String,
    /// Vertices of the decoded (unfiltered) model.
    pub source_vertices: usize,
    /// Triangles of the decoded (unfiltered) model.
    pub source_triangles: usize,
    /// Vertices of the filtered (compacted) mesh.
    pub kept_vertices: usize,
    /// Triangles of the filtered mesh.
    pub kept_triangles: usize,
    /// Triangles dropped by the mask.
    pub removed_triangles: usize,
    /// Vertices dropped by the compaction (referenced by no kept triangle).
    pub removed_vertices: usize,
    /// Bones of the skeleton (the palette size).
    pub bones: usize,
    /// Mask bones found in the skeleton.
    pub visible_bones: Vec<String>,
    /// Mask bones missing from the skeleton (typos / another skeleton).
    pub missing_bones: Vec<String>,
    /// Triangles per dominant bone of the **source** mesh, in bone order.
    pub bone_triangles: Vec<(String, usize)>,
}

impl MaskStats {
    /// One-line summary for the load report.
    pub fn line(&self) -> String {
        format!(
            "body mask '{}': {} -> {} triangles ({} removed), {} -> {} vertices ({} unreferenced), {} bones, visible bones [{}]{}",
            self.preset,
            self.source_triangles,
            self.kept_triangles,
            self.removed_triangles,
            self.source_vertices,
            self.kept_vertices,
            self.removed_vertices,
            self.bones,
            self.visible_bones.join(", "),
            if self.missing_bones.is_empty() {
                String::new()
            } else {
                format!(", missing [{}]", self.missing_bones.join(", "))
            }
        )
    }

    /// Dominant-bone histogram of the source mesh, most-used bones first.
    pub fn histogram(&self) -> Vec<(String, usize)> {
        let mut out = self.bone_triangles.clone();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out
    }
}

/// Dominant bone (largest weight) of a skinned vertex; bone 0 when every
/// weight is zero or non-finite (the uploader treats that as full weight on
/// bone 0 too).
pub fn dominant_bone(v: &SkinnedVertex) -> usize {
    let mut best = 0usize;
    let mut best_w = -1.0f32;
    for (i, w) in v.weights.iter().enumerate() {
        let w = if w.is_finite() { *w } else { 0.0 };
        if w > best_w {
            best_w = w;
            best = i;
        }
    }
    v.bones[best] as usize
}

/// Applies `mask` to `mesh` and returns the filtered, compacted mesh plus the
/// statistics. `bone_names[i]` is the name of bone `i` (lower-case, as stored
/// by `gwe-anim`'s skeleton).
///
/// The returned mesh keeps the original `bone_count`, so the caller's bone
/// palette (the full skeleton) is unchanged and the kept part still deforms.
pub fn filter_mesh(
    mesh: &SkinnedMesh,
    bone_names: &[&str],
    mask: &BodyMask,
) -> (SkinnedMesh, MaskStats) {
    let vertex_count = mesh.vertices.len();
    let triangle_count = mesh.indices.len() / 3;
    let mut stats = MaskStats {
        preset: mask.name.clone(),
        source_vertices: vertex_count,
        source_triangles: triangle_count,
        bones: mesh.bone_count as usize,
        ..MaskStats::default()
    };
    if let Some(bones) = &mask.bones {
        for name in bones {
            if bone_names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                stats.visible_bones.push(name.clone());
            } else {
                stats.missing_bones.push(name.clone());
            }
        }
    }

    // Dominant bone of every vertex (one pass, reused for the histogram and
    // the triangle votes).
    let mut dominant = Vec::with_capacity(vertex_count);
    for v in &mesh.vertices {
        dominant.push(dominant_bone(v));
    }
    let visible_bone: Vec<bool> = (0..mesh.bone_count as usize)
        .map(|i| mask.is_visible_bone(bone_names.get(i).copied().unwrap_or("")))
        .collect();
    stats.bone_triangles = (0..mesh.bone_count as usize)
        .map(|i| {
            (
                bone_names.get(i).copied().unwrap_or("").to_string(),
                0usize,
            )
        })
        .collect();

    // Triangle pass: vote + dominant-bone histogram of the source mesh.
    // Match duplicate vertices across UV seams in the source mesh.
    let waist = (mask == &BodyMask::lower_body())
        .then(|| bone_names.iter().position(|b| b.eq_ignore_ascii_case("bip01_pelvis")))
        .flatten();
    let mut excluded = std::collections::HashSet::new();
    let key = |v: &SkinnedVertex| v.position.map(|x| (x * 10000.0).round() as i32);
    let mut remap = vec![u32::MAX; vertex_count];
    let mut kept_indices: Vec<u32> = Vec::with_capacity(mesh.indices.len());
    let mut kept_vertices = 0usize;
    let min_votes = mask.min_votes.clamp(1, 3) as u32;
    for tri in mesh.indices.chunks_exact(3) {
        let idx = [tri[0] as usize, tri[1] as usize, tri[2] as usize];
        let mut dom = [0usize; 3];
        let mut votes = 0u32;
        for (k, &i) in idx.iter().enumerate() {
            let b = dominant.get(i).copied().unwrap_or(0);
            dom[k] = b;
            if visible_bone.get(b).copied().unwrap_or(false) {
                votes += 1;
            }
        }
        // Dominant bone of the triangle: majority of its three vertices.
        let majority = if dom[0] == dom[1] || dom[0] == dom[2] {
            dom[0]
        } else if dom[1] == dom[2] {
            dom[1]
        } else {
            dom[0]
        };
        if let Some(slot) = stats.bone_triangles.get_mut(majority) {
            slot.1 += 1;
        }
        if votes < min_votes {
            if waist.is_some() {
                excluded.extend(idx.iter().filter_map(|&i| mesh.vertices.get(i).map(key)));
            }
            continue;
        }
        for &i in &idx {
            if let Some(slot) = remap.get_mut(i) {
                if *slot == u32::MAX {
                    *slot = kept_vertices as u32;
                    kept_vertices += 1;
                }
                kept_indices.push(*slot);
            }
        }
    }

    // Compact the vertex buffer: only the vertices referenced by a kept
    // triangle survive, placed at the index `remap` assigned them (first
    // reference order — the compacted index buffer points here).
    let mut vertices: Vec<SkinnedVertex> = vec![SkinnedVertex::default(); kept_vertices];
    for (i, v) in mesh.vertices.iter().enumerate() {
        let new = remap[i];
        if new != u32::MAX {
            vertices[new as usize] = *v;
        }
    }

    // Fold the last ring of trousers to a single pelvis-bound point. Keeping
    // each corner's original UV avoids sampling unrelated atlas regions.
    if let Some(pelvis) = waist {
        let rim: Vec<_> = vertices.iter_mut().filter(|v| excluded.contains(&key(v))).collect();
        if rim.len() >= 3 {
            let center = rim.iter().map(|v| glam::Vec3::from(v.position)).sum::<glam::Vec3>()
                / rim.len() as f32;
            for v in rim {
                v.position = center.to_array();
                v.normal = [0.0, 1.0, 0.0];
                v.bones = [pelvis as u16, 0, 0, 0];
                v.weights = [1.0, 0.0, 0.0, 0.0];
            }
        }
    }

    stats.kept_vertices = vertices.len();
    stats.kept_triangles = kept_indices.len() / 3;
    stats.removed_triangles = stats.source_triangles - stats.kept_triangles;
    stats.removed_vertices = vertex_count - vertices.len();
    let filtered = SkinnedMesh {
        vertices,
        indices: kept_indices,
        bone_count: mesh.bone_count,
    };
    (filtered, stats)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vertex(bone: u16, weight: f32, pos: [f32; 3]) -> SkinnedVertex {
        SkinnedVertex {
            position: pos,
            uv: [0.0, 0.0],
            normal: [0.0, 1.0, 0.0],
            bones: [bone, 0, 0, 0],
            weights: [weight, 0.0, 0.0, 0.0],
        }
    }

    /// 4 bones: pelvis (0), head (1), l_thigh (2), l_foot (3); 4 triangles:
    /// two lower (pelvis/thigh, thigh/foot) and two upper (head, head+pelvis).
    fn split_mesh() -> (SkinnedMesh, Vec<&'static str>) {
        let names = vec!["bip01_pelvis", "bip01_head", "bip01_l_thigh", "bip01_l_foot"];
        let vertices = vec![
            vertex(0, 1.0, [0.0, 1.0, 0.0]),  // 0 pelvis
            vertex(2, 1.0, [0.1, 0.6, 0.0]),  // 1 thigh
            vertex(3, 1.0, [0.1, 0.1, 0.0]),  // 2 foot
            vertex(1, 1.0, [0.0, 1.7, 0.0]),  // 3 head
            vertex(1, 1.0, [0.0, 1.75, 0.1]), // 4 head
            vertex(0, 1.0, [0.0, 1.2, 0.1]),  // 5 pelvis
        ];
        let indices = vec![
            0, 1, 2, // pelvis + thigh + foot: all visible -> kept
            1, 2, 0, // same vertices, other winding -> kept
            3, 4, 5, // head + head + pelvis: 1 vote -> dropped
            3, 4, 3, // head only -> dropped
        ];
        (
            SkinnedMesh {
                vertices,
                indices,
                bone_count: 4,
            },
            names,
        )
    }

    #[test]
    fn dominant_bone_picks_the_largest_weight() {
        let mut v = SkinnedVertex::default();
        v.bones = [3, 1, 2, 0];
        v.weights = [0.1, 0.6, 0.2, 0.1];
        assert_eq!(dominant_bone(&v), 1);
        v.weights = [f32::NAN, 0.0, 0.0, 0.0];
        assert_eq!(dominant_bone(&v), 3, "zero/NaN weights fall back to bone 0");
    }

    #[test]
    fn lower_body_mask_drops_the_head_and_compacts_vertices() {
        let (mesh, names) = split_mesh();
        let (filtered, stats) = filter_mesh(&mesh, &names, &BodyMask::lower_body());
        assert_eq!(stats.source_triangles, 4);
        assert_eq!(stats.kept_triangles, 2);
        assert_eq!(stats.removed_triangles, 2);
        assert_eq!(stats.source_vertices, 6);
        assert_eq!(stats.kept_vertices, 3, "thigh, foot and the pelvis vertex they share");
        assert_eq!(stats.removed_vertices, 3);
        assert_eq!(stats.bones, 4);
        assert_eq!(stats.missing_bones.len(), LOWER_BODY_BONES.len() - 3);
        assert!(stats.missing_bones.iter().any(|b| b == "bip01_r_thigh"));
        assert!(!LOWER_BODY_BONES.contains(&"bip01_spine"));
        assert!(stats.visible_bones.contains(&"bip01_pelvis".to_string()));
        assert!(stats.visible_bones.contains(&"bip01_l_thigh".to_string()));
        assert!(stats.visible_bones.contains(&"bip01_l_foot".to_string()));
        assert!(!stats.visible_bones.contains(&"bip01_head".to_string()));
        assert_eq!(filtered.vertices.len(), 3);
        assert_eq!(filtered.indices.len(), 6);
        assert_eq!(filtered.bone_count, 4, "the palette stays the full skeleton");
        filtered.validate().expect("filtered mesh is valid");
        for v in &filtered.vertices {
            assert!(v.position[1] < 1.5, "no head vertex survives: {v:?}");
        }
        // The source histogram counts the upper triangles under the head bone.
        let hist = stats.histogram();
        let head = hist
            .iter()
            .find(|(n, _)| n == "bip01_head")
            .cloned()
            .expect("head bone in the histogram");
        assert_eq!(head.1, 2);
    }

    #[test]
    fn all_mask_keeps_everything() {
        let (mesh, names) = split_mesh();
        let (filtered, stats) = filter_mesh(&mesh, &names, &BodyMask::all());
        assert_eq!(stats.kept_triangles, 4);
        assert_eq!(stats.removed_triangles, 0);
        assert_eq!(stats.kept_vertices, 6);
        assert!(stats.missing_bones.is_empty());
        assert_eq!(filtered.indices, mesh.indices);
        assert_eq!(filtered.vertices.len(), mesh.vertices.len());
    }

    #[test]
    fn custom_bone_list_and_vote_threshold_are_configurable() {
        let (mesh, names) = split_mesh();
        // Only the head is visible: the mixed triangle (head, head, pelvis)
        // has 2 votes, so it survives `min_votes = 1` and `2`; the all-head
        // triangle survives `min_votes = 3` only.
        let mask = BodyMask::from_bones("head only", &["bip01_head"]).with_min_votes(1);
        let (_, stats) = filter_mesh(&mesh, &names, &mask);
        assert_eq!(stats.kept_triangles, 2, "the all-head + the mixed triangle");
        let mask = BodyMask::from_bones("head only", &["bip01_head"]).with_min_votes(2);
        let (_, stats) = filter_mesh(&mesh, &names, &mask);
        assert_eq!(stats.kept_triangles, 2, "same two triangles (2 of 3 head votes)");
        let mask = BodyMask::from_bones("head only", &["bip01_head"]).with_min_votes(3);
        let (_, stats) = filter_mesh(&mesh, &names, &mask);
        assert_eq!(stats.kept_triangles, 1, "only the all-head triangle");
        // Unknown bones are reported as missing, not silently ignored.
        let mask = BodyMask::from_bones("typo", &["bip01_unknown"]);
        let (_, stats) = filter_mesh(&mesh, &names, &mask);
        assert_eq!(stats.missing_bones, vec!["bip01_unknown".to_string()]);
        assert_eq!(stats.kept_triangles, 0);
    }
}
