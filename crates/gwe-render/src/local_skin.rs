use super::{BindGroup, IndexFormat, RenderPassEncoder, Renderer, SkinnedGpu};
use crate::crowd::Actor;

fn poses<'a>(actors: &'a [Actor], skin: &SkinnedGpu) -> impl Iterator<Item = u32> + 'a {
    let mask = skin.geometry.mask;
    actors
        .iter()
        .enumerate()
        .filter_map(move |(i, actor)| (actor.mask & mask != 0).then_some(i as u32))
}

/// Reserve the prefix of the shared visibility stream for local lights.
/// Camera and cascade culling can both reject valid local shadow casters.
pub(super) fn append_indices(
    out: &mut Vec<u32>,
    main: &SkinnedGpu,
    parts: &[SkinnedGpu],
    actors: &[Actor],
) {
    for skin in std::iter::once(main).chain(parts) {
        out.extend(poses(actors, skin));
    }
}

impl Renderer {
    pub(super) fn record_local_skin(
        &self,
        pe: &mut dyn RenderPassEncoder,
        skin_bg: &BindGroup,
        batch_bg: &BindGroup,
    ) {
        let Some(main) = &self.skinned else { return };
        let mut first = 0;
        for skin in std::iter::once(main).chain(&self.skin_parts) {
            let bind = |pe: &mut dyn RenderPassEncoder, batched: bool| {
                let pipeline = match (batched, skin.material.alpha_test) {
                    (false, false) => &self.shadow_skin_pipeline,
                    (false, true) => &self.shadow_skin_alpha_pipeline,
                    (true, false) => &self.shadow_skin_batch_pipeline,
                    (true, true) => &self.shadow_skin_batch_alpha_pipeline,
                };
                pe.set_pipeline(pipeline);
                pe.set_vertex_buffer(0, &skin.vb, 0);
                pe.set_index_buffer(&skin.ib, IndexFormat::Uint32, 0);
                pe.set_bind_group(0, if batched { batch_bg } else { skin_bg }, &[]);
                if skin.material.alpha_test {
                    pe.set_bind_group(2, &skin.alpha_bind_group, &[]);
                }
            };
            if !skin.instance_bind_groups.is_empty() {
                bind(pe, false);
                for instance in &skin.instance_bind_groups {
                    pe.set_bind_group(1, instance, &[]);
                    pe.draw_indexed(0..skin.index_count, 0, 0..1);
                }
            }
            if main.batch_instances_count == 0 {
                continue;
            }
            if let Some(batch) = &main.batch_bind_group {
                let end = first + poses(&self.crowd_actors, skin).count() as u32;
                if first < end {
                    bind(pe, true);
                    pe.set_bind_group(1, batch, &[]);
                    pe.draw_indexed(0..skin.index_count, 0, first..end);
                    first = end;
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct RayActors {
    candidates: Vec<(f32, usize)>,
    pub(super) stride: usize,
    pub(super) parts: Vec<(usize, glam::Mat4)>,
    pub(super) boxes: Vec<[f32; 16]>,
    meshes: Vec<(u64, Vec<Influences>, Vec<u32>)>,
    mesh_bytes: usize,
    positions: Vec<[f32; 3]>,
    indices: Vec<u32>,
}

struct Influences {
    position: glam::Vec3,
    bones: [u16; 4],
    weights: [f32; 4],
}

impl RayActors {
    pub(super) fn select(
        &mut self,
        actors: &[Actor],
        eye: glam::Vec3,
        range: f32,
    ) -> &[(f32, usize)] {
        // A receiver and a ray can each reach one radius from the camera.
        // Include off-screen casters, but never sort the entire simulated crowd.
        let limit = (2.0 * range + 2.0).powi(2);
        self.candidates.clear();
        for (i, actor) in actors.iter().enumerate() {
            let d = actor.model.w_axis.truncate().distance_squared(eye);
            if actor.mask != 0 && d <= limit && actor.model.is_finite() {
                self.candidates.push((d, i));
            }
        }
        let order = |a: &(f32, usize), b: &(f32, usize)| {
            a.0.total_cmp(&b.0)
                .then_with(|| actors[a.1].id.cmp(&actors[b.1].id))
        };
        if self.candidates.len() > 128 {
            self.candidates.select_nth_unstable_by(128, order);
            self.candidates.truncate(128);
        }
        self.candidates.sort_unstable_by(order);
        &self.candidates
    }
}

#[test]
fn ray_instances_prioritize_nearby_visible_bodies_and_clear() {
    use glam::{Mat4, Vec3};
    let mut list = RayActors::default();
    let mut actors: Vec<_> = (0..160)
        .rev()
        .map(|i| Actor {
            model: Mat4::from_translation(Vec3::Z * (i as f32 / 10.)),
            mask: 1,
            id: i,
        })
        .collect();
    actors[159].mask = 0;
    actors[158].model.w_axis.x = f32::NAN;
    let selected = list.select(&actors, Vec3::ZERO, 9.);
    assert_eq!(selected.len(), 128);
    assert_eq!(actors[selected[0].1].model.w_axis.z, 0.2);
    assert_eq!(list.select(&actors, Vec3::ZERO, 1.).len(), 39);
    assert!(list.select(&[], Vec3::ZERO, 9.).is_empty());
}

// Use the dominant axis of elongated limbs when that reduces empty space.
// Compare against the original axis-aligned fit for compact, irregular parts.
fn fit_box(points: &[glam::Vec3]) -> glam::Mat4 {
    use glam::{Mat4, Quat, Vec3};
    let fit = |rotation: Quat| {
        let mut lo = Vec3::splat(f32::INFINITY);
        let mut hi = -lo;
        for &p in points {
            let v = rotation.conjugate() * p;
            lo = lo.min(v);
            hi = hi.max(v);
        }
        Mat4::from_scale_rotation_translation(
            (hi - lo).max(Vec3::splat(0.035)),
            rotation,
            rotation * ((lo + hi) * 0.5),
        )
    };
    let aligned = fit(Quat::IDENTITY);
    let farthest = |origin: Vec3| {
        *points
            .iter()
            .max_by(|a, b| {
                a.distance_squared(origin)
                    .total_cmp(&b.distance_squared(origin))
            })
            .unwrap()
    };
    let a = farthest(points[0]);
    let Some(axis) = (farthest(a) - a).try_normalize() else {
        return aligned;
    };
    // Power iteration avoids tilting a long limb toward opposite corners.
    // Search roll as well for flat parts such as boots. This runs at mesh load.
    let mean = points.iter().copied().sum::<Vec3>() / points.len() as f32;
    let mut principal = axis;
    for _ in 0..6 {
        let v = points.iter().fold(Vec3::ZERO, |sum, &p| {
            let d = p - mean;
            sum + d * d.dot(principal)
        });
        principal = v.try_normalize().unwrap_or(principal);
    }
    let mut best = aligned;
    for direction in [axis, principal] {
        let base = Quat::from_rotation_arc(Vec3::Y, direction);
        for i in 0..6 {
            let candidate =
                fit(base * Quat::from_rotation_y(i as f32 * std::f32::consts::PI / 12.));
            if candidate.determinant() < best.determinant() {
                best = candidate;
            }
        }
    }
    if best.determinant() < 0.99 * aligned.determinant() {
        best
    } else {
        aligned
    }
}

impl RayActors {
    /// Fit bind-space boxes once. Dominant weights keep joints from expanding
    /// both adjacent limbs; rank by volume to omit fingers and small details.
    pub(super) fn fit(&mut self, mesh: &crate::SkinnedMesh) {
        use glam::Vec3;
        self.meshes.clear();
        self.mesh_bytes = 0;
        self.add_mesh(1, mesh);
        self.stride = mesh.bone_count as usize;
        self.parts.clear();
        let mut bounds = vec![Vec::new(); self.stride];
        for v in &mesh.vertices {
            let k = (0..4)
                .max_by(|&a, &b| v.weights[a].total_cmp(&v.weights[b]))
                .unwrap();
            let bone = if v.weights[k] > 0. {
                v.bones[k] as usize
            } else {
                0
            };
            let pos = Vec3::from_array(v.position);
            if bone < self.stride && pos.is_finite() {
                bounds[bone].push(pos);
            }
        }
        for (bone, points) in bounds.iter().enumerate() {
            if !points.is_empty() {
                self.parts.push((bone, fit_box(points)));
            }
        }
        self.parts
            .sort_by(|a, b| b.1.determinant().total_cmp(&a.1.determinant()));
        self.parts.truncate(16);
    }

    pub(super) fn add_mesh(&mut self, bit: u64, mesh: &crate::SkinnedMesh) {
        let bytes =
            mesh.vertices.len() * std::mem::size_of::<Influences>() + mesh.indices.len() * 4;
        if self.mesh_bytes + bytes > 16 * 1024 * 1024
            || mesh.indices.is_empty()
            || mesh.indices.len() > 65536 * 3
        {
            return;
        }
        self.mesh_bytes += bytes;
        let vertices = mesh
            .vertices
            .iter()
            .map(|v| {
                let sum: f32 = v.weights.iter().sum();
                let weights = if sum > 1e-6 {
                    v.weights.map(|w| w / sum)
                } else {
                    [1., 0., 0., 0.]
                };
                Influences {
                    position: glam::Vec3::from_array(v.position),
                    bones: v.bones,
                    weights,
                }
            })
            .collect();
        self.meshes.push((bit, vertices, mesh.indices.clone()));
    }

    pub(super) fn triangles(&self) -> (&[[f32; 3]], &[u32]) {
        (&self.positions, &self.indices)
    }

    // Consume nearest candidates before the box pass. Never publish only
    // part of an actor when its equipment would exceed the remaining budget.
    pub(super) fn skin(
        &mut self,
        palettes: &[f32],
        actors: &[Actor],
        distance: f32,
        limit: usize,
        detail: u32,
        budget: f32,
    ) {
        use glam::{Mat4, Vec3};
        self.positions.clear();
        self.indices.clear();
        let tier = detail.min(2) as usize;
        let max_indices = (([16384., 32768., 65536.][tier] * budget) as usize).min(limit) * 3;
        let mut slots = ([1., 2., 4.][tier] * budget).ceil() as usize;
        let radius = distance.max(0.) * budget;
        if max_indices == 0 || radius == 0. || self.stride == 0 {
            return;
        }
        let mut matrices = [Mat4::IDENTITY; 256];
        if self.stride > matrices.len() {
            return;
        }
        self.candidates.retain(|&(d2, i)| {
            if slots == 0 || d2 > radius * radius {
                return true;
            }
            let actor = &actors[i];
            let parts = self
                .meshes
                .iter()
                .filter(|(bit, _, _)| actor.mask & *bit != 0);
            let mut covered = 0;
            let mut nv = self.positions.len();
            let mut ni = self.indices.len();
            for (bit, vertices, indices) in parts.clone() {
                covered |= *bit;
                nv += vertices.len();
                ni += indices.len();
            }
            if covered != actor.mask || nv > max_indices || ni > max_indices {
                return true;
            }
            let start = i * self.stride * 16;
            let Some(pose) = palettes.get(start..start + self.stride * 16) else {
                return true;
            };
            for (m, values) in matrices.iter_mut().zip(pose.chunks_exact(16)) {
                *m = Mat4::from_cols_slice(values);
            }
            let before = (self.positions.len(), self.indices.len());
            for (_, vertices, indices) in parts {
                let base = self.positions.len() as u32;
                for vertex in vertices {
                    let mut p = Vec3::ZERO;
                    for k in 0..4 {
                        let w = vertex.weights[k];
                        if w != 0. {
                            let bone = matrices[vertex.bones[k] as usize];
                            p += bone.transform_point3(vertex.position) * w;
                        }
                    }
                    let world = actor.model.transform_point3(p);
                    if !world.is_finite() {
                        self.positions.truncate(before.0);
                        self.indices.truncate(before.1);
                        return true;
                    }
                    self.positions.push(world.to_array());
                }
                self.indices
                    .extend(indices.iter().map(|&index| base + index));
            }
            slots -= 1;
            false
        });
    }

    pub(super) fn animate(
        &mut self,
        palettes: &[f32],
        actors: &[Actor],
        detail: u32,
        range: u32,
        budget: f32,
    ) -> &[[f32; 16]] {
        use glam::{Mat4, Vec3};
        let tier = detail.min(2) as usize;
        let near = [3.0f32, 6.0, 12.0][tier] * budget;
        // Clip by distance before stabilising slot order. Merely moving the
        // camera past two stationary NPCs should not invalidate the TLAS.
        let capacity = match range {
            0..=4 => 32,
            5..=9 => 64,
            _ => 128,
        };
        self.candidates
            .truncate((capacity as f32 * budget) as usize);
        // Keep individual bones only for the closest bodies. Reserve two
        // merged boxes per remaining NPC within the same instance budget.
        let slots = ([256., 384., 512.][tier] * budget) as usize;
        let full = slots.saturating_sub(2 * self.candidates.len())
            / self.parts.len().saturating_sub(2).max(1);
        let cutoff = self.candidates.get(full).copied();
        self.candidates.sort_unstable_by_key(|&(_, i)| actors[i].id);
        self.boxes.clear();
        for &(d2, i) in &self.candidates {
            let far = d2 > near * near
                || (self.parts.len() > 2
                    && cutoff.is_some_and(|(d, j)| (d2, actors[i].id) >= (d, actors[j].id)));
            let mut bounds = [(Vec3::splat(f32::INFINITY), Vec3::splat(f32::NEG_INFINITY)); 2];
            for &(bone, bind) in &self.parts {
                let start = (i * self.stride + bone) * 16;
                let Some(cols) = palettes.get(start..start + 16) else {
                    continue;
                };
                let skin = Mat4::from_cols_slice(cols);
                let world = actors[i].model * skin * bind;
                if !far {
                    self.boxes.push(world.to_cols_array());
                    continue;
                }
                // Merge posed legs and upper body separately. Round distant
                // extents so tiny idle motions reuse the previous TLAS.
                let group = usize::from(bind.w_axis.y >= 0.85);
                let center = world.w_axis.truncate();
                let extent =
                    (world.x_axis.abs() + world.y_axis.abs() + world.z_axis.abs()).truncate() * 0.5;
                let (lo, hi) = &mut bounds[group];
                *lo = lo.min(center - extent);
                *hi = hi.max(center + extent);
            }
            if far {
                let step = [0.125, 0.08, 0.05][tier];
                for (lo, hi) in bounds {
                    if !lo.is_finite() || !hi.is_finite() {
                        continue;
                    }
                    let center = (((lo + hi) * 0.5) / step).round() * step;
                    let size = ((hi - lo) / step).round().max(Vec3::ONE) * step;
                    self.boxes.push(
                        (Mat4::from_translation(center) * Mat4::from_scale(size)).to_cols_array(),
                    );
                }
            }
        }
        &self.boxes
    }
}

#[test]
fn nearest_actor_uses_original_palette_slot_and_dominant_bone() {
    use glam::{Mat4, Vec3};
    let mut list = RayActors::default();
    let mut mesh = crate::SkinnedMesh::default();
    mesh.bone_count = 2;
    for x in [-0.5, 0.5] {
        mesh.vertices.push(crate::SkinnedVertex {
            position: [x, 1., 0.],
            weights: [0.2, 0.8, 0., 0.],
            bones: [0, 1, 0, 0],
            ..Default::default()
        });
    }
    list.fit(&mesh);
    let actors = [
        Actor {
            model: Mat4::from_translation(Vec3::Z * 5.),
            mask: 1,
            id: 1,
        },
        Actor {
            model: Mat4::from_translation(Vec3::Z),
            mask: 1,
            id: 2,
        },
    ];
    list.select(&actors, Vec3::ZERO, 9.);
    let mut palette = [Mat4::IDENTITY.to_cols_array(); 4];
    palette[3] = Mat4::from_translation(Vec3::X * 2.).to_cols_array();
    let boxes = list.animate(palette.as_flattened(), &actors, 1, 9, 1.);
    assert_eq!(boxes.len(), 2);
    assert_eq!(&boxes[1][12..15], &[2., 1., 1.]);
    assert_eq!(&boxes[0][12..15], &[0., 1., 5.]);
    assert!(list.animate(&[], &actors, 1, 9, 1.).is_empty());
}

#[test]
fn angled_limb_fit_contains_vertices_without_large_empty_corners() {
    use glam::Vec3;
    let points = [Vec3::ZERO, Vec3::new(1., 1., 0.), Vec3::new(0.5, 0.51, 0.)];
    let fit = fit_box(&points);
    assert!(fit.determinant() < 0.01);
    for p in points {
        assert!(fit.inverse().transform_point3(p).abs().max_element() < 0.501);
    }
}

#[test]
fn distant_bones_merge_and_ignore_idle_jitter() {
    use glam::{Mat4, Vec3};
    let mut list = RayActors::default();
    list.stride = 3;
    for (i, y) in [0.4, 1.2, 1.6].into_iter().enumerate() {
        list.parts.push((
            i,
            Mat4::from_translation(Vec3::Y * y) * Mat4::from_scale(Vec3::splat(0.25)),
        ));
    }
    let actors = [Actor {
        model: Mat4::from_translation(Vec3::Z * 8.),
        mask: 1,
        id: 7,
    }];
    list.select(&actors, Vec3::ZERO, 9.);
    let mut palette = [Mat4::IDENTITY.to_cols_array(); 3];
    let far = list
        .animate(palette.as_flattened(), &actors, 1, 9, 1.)
        .to_vec();
    assert_eq!(far.len(), 2);
    palette[0][12] = 0.001;
    assert_eq!(
        list.animate(palette.as_flattened(), &actors, 1, 9, 1.),
        far.as_slice()
    );
    palette[0][12] = 0.5;
    assert_ne!(
        list.animate(palette.as_flattened(), &actors, 1, 9, 1.),
        far.as_slice()
    );
    assert_eq!(
        list.animate(palette.as_flattened(), &actors, 2, 9, 1.)
            .len(),
        3
    );
}

#[test]
fn crowd_budget_prioritizes_nearest_before_id_order() {
    use glam::{Mat4, Vec3};
    let mut list = RayActors::default();
    list.stride = 16;
    for i in 0..16 {
        list.parts
            .push((i, Mat4::from_translation(Vec3::Y * (i % 2) as f32)));
    }
    let actors: Vec<_> = (0..128)
        .map(|id| Actor {
            model: Mat4::from_translation(Vec3::Z * (128 - id) as f32 * 0.01),
            mask: 1,
            id,
        })
        .collect();
    let palette = vec![Mat4::IDENTITY.to_cols_array(); 16 * actors.len()];
    for (budget, limit, count) in [(1., 512, 128), (0.25, 128, 32)] {
        list.select(&actors, Vec3::ZERO, 12. * budget);
        let boxes = list.animate(palette.as_flattened(), &actors, 2, 12, budget);
        assert!(boxes.len() <= limit && boxes.len() > count * 2);
        assert!(boxes.iter().rev().take(16).all(|b| b[14] == 0.01));
        assert_eq!(list.candidates.len(), count);
    }
}

#[test]
fn flat_rotated_part_fits_without_diagonal_inflation() {
    use glam::{Quat, Vec3};
    let mut points = Vec::new();
    for x in [-0.2, 0.2] {
        for y in [-0.6, 0.6] {
            for z in [-0.04, 0.04] {
                points
                    .push(Quat::from_rotation_y(std::f32::consts::FRAC_PI_4) * Vec3::new(x, y, z));
            }
        }
    }
    let fit = fit_box(&points);
    assert!(fit.determinant() < 0.04);
    for p in points {
        assert!(fit.inverse().transform_point3(p).abs().max_element() < 0.501);
    }
}

#[test]
fn skin_uses_pose_and_mask_and_preserves_overflow_proxies() {
    use glam::{Mat4, Vec3};
    let mut list = RayActors::default();
    let mesh = crate::SkinnedMesh {
        vertices: [Vec3::ZERO, Vec3::X, Vec3::Y]
            .map(|p| crate::SkinnedVertex {
                position: p.to_array(),
                bones: [0, 1, 0, 0],
                weights: [2., 2., 0., 0.],
                ..Default::default()
            })
            .to_vec(),
        indices: vec![0, 1, 2],
        bone_count: 2,
    };
    list.fit(&mesh);
    list.add_mesh(2, &mesh);
    let actors = [
        Actor {
            model: Mat4::from_translation(Vec3::Z * 2.),
            mask: 1,
            id: 1,
        },
        Actor {
            model: Mat4::from_translation(Vec3::Z),
            mask: 3,
            id: 2,
        },
    ];
    let mut pose = [Mat4::IDENTITY.to_cols_array(); 4];
    pose[3] = Mat4::from_translation(Vec3::X * 4.).to_cols_array();
    list.select(&actors, Vec3::ZERO, 9.);
    list.skin(pose.as_flattened(), &actors, 5., 2, 2, 1.);
    assert_eq!(list.positions[0], [2., 0., 1.]);
    assert_eq!(list.indices, [0, 1, 2, 3, 4, 5]);
    assert_eq!(
        list.animate(pose.as_flattened(), &actors, 2, 9, 1.).len(),
        1
    );
    list.select(&actors, Vec3::ZERO, 9.);
    list.skin(pose.as_flattened(), &actors, 5., 1, 2, 0.25);
    assert!(list.indices.is_empty());
    assert_eq!(list.candidates.len(), 2);
}
