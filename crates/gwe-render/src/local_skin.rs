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
    stride: usize,
    parts: Vec<(usize, glam::Mat4)>,
    boxes: Vec<[f32; 16]>,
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
    let oriented = fit(Quat::from_rotation_arc(Vec3::Y, axis));
    if oriented.determinant() < 0.99 * aligned.determinant() {
        oriented
    } else {
        aligned
    }
}

impl RayActors {
    /// Fit bind-space boxes once. Dominant weights keep joints from expanding
    /// both adjacent limbs; rank by volume to omit fingers and small details.
    pub(super) fn fit(&mut self, mesh: &crate::SkinnedMesh) {
        use glam::Vec3;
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

    pub(super) fn animate(
        &mut self,
        palettes: &[f32],
        actors: &[Actor],
        detail: u32,
        range: u32,
    ) -> &[[f32; 16]] {
        use glam::{Mat4, Vec3};
        let near = [3.0f32, 6.0, 12.0][detail.min(2) as usize];
        // Clip by distance before stabilising slot order. Merely moving the
        // camera past two stationary NPCs should not invalidate the TLAS.
        self.candidates.truncate(match range {
            0..=4 => 32,
            5..=9 => 64,
            _ => 128,
        });
        self.candidates.sort_unstable_by_key(|&(_, i)| actors[i].id);
        self.boxes.clear();
        for &(d2, i) in &self.candidates {
            let far = d2 > near * near;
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
                let step = [0.125, 0.08, 0.05][detail.min(2) as usize];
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
    let boxes = list.animate(palette.as_flattened(), &actors, 1, 9);
    assert_eq!(boxes.len(), 2);
    assert_eq!(&boxes[1][12..15], &[2., 1., 1.]);
    assert_eq!(&boxes[0][12..15], &[0., 1., 5.]);
    assert!(list.animate(&[], &actors, 1, 9).is_empty());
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
    let far = list.animate(palette.as_flattened(), &actors, 1, 9).to_vec();
    assert_eq!(far.len(), 2);
    palette[0][12] = 0.001;
    assert_eq!(
        list.animate(palette.as_flattened(), &actors, 1, 9),
        far.as_slice()
    );
    palette[0][12] = 0.5;
    assert_ne!(
        list.animate(palette.as_flattened(), &actors, 1, 9),
        far.as_slice()
    );
    assert_eq!(list.animate(palette.as_flattened(), &actors, 2, 9).len(), 3);
}
