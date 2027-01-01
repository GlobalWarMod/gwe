use std::collections::BTreeMap;

use glam::Vec3;
use gwe_render::{SkinnedMesh, SkinnedVertex};

type Point = [i32; 3];
type Edge = (Point, Point);

fn point(vertex: &SkinnedVertex) -> Point {
    // OGF splits render vertices at UV and normal seams.
    vertex
        .position
        .map(|value| (value * 10_000.0).round() as i32)
}

fn edges(mesh: &SkinnedMesh) -> BTreeMap<Edge, (usize, [u32; 2])> {
    let mut edges = BTreeMap::new();
    for triangle in mesh.indices.chunks_exact(3) {
        for [a, b] in [
            [triangle[0], triangle[1]],
            [triangle[1], triangle[2]],
            [triangle[2], triangle[0]],
        ] {
            let from = point(&mesh.vertices[a as usize]);
            let to = point(&mesh.vertices[b as usize]);
            if from == to {
                continue;
            }
            let key = if from < to { (from, to) } else { (to, from) };
            let entry = edges.entry(key).or_insert((0, [a, b]));
            entry.0 += 1;
        }
    }
    edges
}

/// Close only closed, manifold boundaries introduced by the lower-body mask.
/// An existing opening or ambiguous join is left alone.
pub(super) fn close_cuts(source: &SkinnedMesh, mesh: &mut SkinnedMesh) -> usize {
    let source_edges = edges(source);
    let mut outgoing = BTreeMap::<Point, Vec<(Point, u32)>>::new();
    let mut incoming = BTreeMap::<Point, usize>::new();
    for (key, (count, [a, b])) in edges(mesh) {
        if count != 1 || source_edges.get(&key).map(|edge| edge.0) != Some(2) {
            continue;
        }
        let start = &mesh.vertices[b as usize];
        let end = &mesh.vertices[a as usize];
        // Restrict closure to the waist and upper legs.
        if start.position[1].min(end.position[1]) < 0.75 {
            continue;
        }
        outgoing
            .entry(point(start))
            .or_default()
            .push((point(end), b));
        *incoming.entry(point(end)).or_default() += 1;
    }

    let before = mesh.indices.len();
    while let Some((&start, _)) = outgoing.first_key_value() {
        let mut current = start;
        let mut ring = Vec::new();
        while let Some(next) = outgoing.remove(&current) {
            if next.len() != 1 || incoming.get(&current) != Some(&1) {
                break;
            }
            let (end, index) = next[0];
            ring.push(index);
            if end == start {
                append_cap(mesh, &ring);
                break;
            }
            current = end;
        }
    }
    (mesh.indices.len() - before) / 3
}

fn append_cap(mesh: &mut SkinnedMesh, ring: &[u32]) {
    const EPSILON: f32 = 1.0e-8;
    if ring.len() < 3 {
        return;
    }
    let positions: Vec<_> = ring
        .iter()
        .map(|&index| Vec3::from_array(mesh.vertices[index as usize].position))
        .collect();
    let origin = positions[0];
    let normal = positions
        .windows(2)
        .map(|pair| (pair[0] - origin).cross(pair[1] - origin))
        .sum::<Vec3>()
        .normalize_or_zero();
    if normal == Vec3::ZERO {
        return;
    }
    let edge_test = |a: usize, b: usize, p: usize| {
        (positions[b] - positions[a])
            .cross(positions[p] - positions[a])
            .dot(normal)
    };
    let mut polygon: Vec<_> = (0..ring.len()).collect();
    let mut triangles = Vec::new();
    while polygon.len() >= 3 {
        let Some((ear, triangle)) = (0..polygon.len()).find_map(|i| {
            let a = polygon[(i + polygon.len() - 1) % polygon.len()];
            let b = polygon[i];
            let c = polygon[(i + 1) % polygon.len()];
            if edge_test(a, b, c) <= EPSILON {
                return None;
            }
            let blocked = polygon.iter().copied().any(|p| {
                p != a
                    && p != b
                    && p != c
                    && edge_test(a, b, p) >= -EPSILON
                    && edge_test(b, c, p) >= -EPSILON
                    && edge_test(c, a, p) >= -EPSILON
            });
            (!blocked).then_some((i, [a, b, c]))
        }) else {
            return;
        };
        triangles.push(triangle);
        polygon.remove(ear);
    }

    let base = mesh.vertices.len() as u32;
    for &index in ring {
        let mut vertex = mesh.vertices[index as usize];
        vertex.normal = normal.to_array();
        mesh.vertices.push(vertex);
    }
    for triangle in triangles {
        mesh.indices
            .extend(triangle.map(|index| base + index as u32));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closes_a_mask_cut_and_preserves_boundary_skinning() {
        let vertices = [
            [0.0, 1.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 1.0],
            [0.0, 0.5, 0.0],
            [0.0, 1.5, 0.0],
        ]
        .into_iter()
        .map(|position| SkinnedVertex {
            position,
            bones: [1, 0, 0, 0],
            weights: [0.75, 0.25, 0.0, 0.0],
            ..SkinnedVertex::default()
        })
        .collect::<Vec<_>>();
        let mut mesh = SkinnedMesh {
            vertices,
            indices: vec![0, 1, 3, 1, 2, 3, 2, 0, 3],
            bone_count: 2,
        };
        let mut source = mesh.clone();
        let original = mesh.indices.clone();
        assert_eq!(close_cuts(&source, &mut mesh), 0);
        source.indices.extend([1, 0, 4, 2, 1, 4, 0, 2, 4]);
        assert_eq!(close_cuts(&source, &mut mesh), 1);
        assert!(mesh.indices.starts_with(&original));
        let cap = &mesh.vertices[5..];
        assert_eq!(cap.len(), 3);
        assert!(
            cap.iter()
                .all(|v| v.weights == [0.75, 0.25, 0.0, 0.0] && v.normal[1] > 0.99)
        );
        assert_eq!(close_cuts(&source, &mut mesh), 0);
    }
}
