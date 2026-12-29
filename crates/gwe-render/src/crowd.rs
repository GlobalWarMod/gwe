//! Indexed crowd LOD and view-local draw lists. All passes share the pose upload.
use crate::{Camera, ShadowCascades, ShadowSettings, SkinnedMesh, SkinnedVertex};
use glam::{Mat4, Vec3, Vec4};
use std::borrow::Cow;
use std::ops::Range;

const LEVELS: usize = 5;
pub(crate) const PASSES: usize = 5;
/// Work limits for one population of characters sharing a skeleton.
#[derive(Clone, Copy, Debug)]
pub struct CrowdOptions {
    /// Screen-space colour detail and simplified shadow silhouettes.
    pub lod: bool,
    /// Conservative animated light-volume tests, independent per cascade.
    pub cull: bool,
    /// Maximum total resident mesh, texture and batch bytes. Zero disables the extra limit.
    pub byte_limit: u64,
    /// Maximum imported vertices per mesh, including seam splits. Zero uses the device guard.
    pub vertex_limit: u32,
    /// When a byte limit is set, leave space for this many posed actors at load.
    pub reserve_instances: u32,
}
impl Default for CrowdOptions {
    fn default() -> Self {
        Self {
            lod: true,
            cull: true,
            byte_limit: 0,
            vertex_limit: 0,
            reserve_instances: 0,
        }
    }
}
/// Last submitted work and currently allocated payload. Counts exclude HUD and legacy draws.
#[derive(Default, Debug, Clone, Copy)]
pub struct CrowdStats {
    pub meshes: u32,
    pub vertices: u64,
    pub mesh_bytes: u64,
    pub texture_bytes: u64,
    pub storage_bytes: u64,
    pub draws: u64,
    pub color_triangles: u64,
    pub color_lods: [u64; LEVELS],
    pub shadow_triangles: [u64; 4],
    pub rejected: [u64; 4],
}
impl CrowdStats {
    pub fn bytes(&self) -> u64 {
        self.mesh_bytes + self.texture_bytes + self.storage_bytes
    }
}
#[derive(Clone, Copy, Debug)]
struct Box3 {
    lo: Vec3,
    hi: Vec3,
}
impl Box3 {
    fn empty() -> Self {
        Self {
            lo: Vec3::splat(f32::INFINITY),
            hi: Vec3::splat(f32::NEG_INFINITY),
        }
    }
    fn add(&mut self, p: Vec3) {
        self.lo = self.lo.min(p);
        self.hi = self.hi.max(p);
    }
    fn center(self) -> Vec3 {
        (self.lo + self.hi) * 0.5
    }
    fn half(self) -> Vec3 {
        (self.hi - self.lo) * 0.5
    }
    fn transform(self, m: Mat4) -> Self {
        let c = m.transform_point3(self.center());
        let h = self.half();
        let r = m.x_axis.truncate().abs() * h.x
            + m.y_axis.truncate().abs() * h.y
            + m.z_axis.truncate().abs() * h.z;
        Self {
            lo: c - r,
            hi: c + r,
        }
    }
    #[cfg(test)]
    fn intersects(self, light: Mat4) -> bool {
        let b = self.transform(light);
        // Keep contact with every plane, including the caster depth extrusion.
        !(b.lo.x > 1.0001
            || b.lo.y > 1.0001
            || b.lo.z > 1.0001
            || b.hi.x < -1.0001
            || b.hi.y < -1.0001
            || b.hi.z < -0.0001)
    }
}

// Pack the same clip coordinate from all four orthographic lights into
// one SIMD vector. A box needs one centre/half-extent calculation per view.
struct CascadeClip([Mat4; 3]);

impl CascadeClip {
    fn new(lights: &[Mat4; 4]) -> Self {
        Self(std::array::from_fn(|axis| {
            let [a, b, c, d] = lights.map(|light| light.row(axis));
            Mat4::from_cols(a, b, c, d).transpose()
        }))
    }

    fn rejected(&self, bounds: Box3) -> u32 {
        let p = bounds.center().extend(1.);
        let h = bounds.half();
        let outside = |m: &Mat4, min| {
            let center = *m * p;
            let radius = m.x_axis.abs() * h.x + m.y_axis.abs() * h.y + m.z_axis.abs() * h.z;
            (center - radius).cmpgt(Vec4::splat(1.0001)) | (center + radius).cmplt(Vec4::splat(min))
        };
        (outside(&self.0[0], -1.0001) | outside(&self.0[1], -1.0001) | outside(&self.0[2], -0.0001))
            .bitmask()
    }
}

/// Each camera sees only part of its stable, square shadow maps.
/// Project the receiver pyramid onto the plane perpendicular to the light.
/// A caster anywhere along the light ray has the same projection, even if
/// its colour draw is behind the camera or beyond the actor distance limit.
pub(crate) struct ReceiverClip {
    eye: Vec3,
    axes: [ReceiverAxis; 6],
}

struct ReceiverAxis {
    normal: Vec3,
    min: Vec4,
    max: Vec4,
}

impl ReceiverClip {
    pub(crate) fn new(
        camera: &Camera,
        aspect: f32,
        shadows: &ShadowCascades,
        settings: ShadowSettings,
    ) -> Option<Self> {
        let forward = (camera.target - camera.position).normalize_or_zero();
        if shadows.count == 0
            || !(0.0..=10.0).contains(&(camera.fov_y_deg.to_radians() * 0.5).tan())
            || !aspect.is_finite()
            || !camera.position.is_finite()
            || !camera.near.is_finite()
            || camera.near <= 0.
            || forward.cross(camera.up).length_squared() < 1e-8
        {
            return None;
        }
        // Unit-depth rays from the origin avoid subtracting two large
        // world positions. Include the eye even for later cascades: forward
        // shaders clamp vertex depth before clipping triangles at the eye.
        let local = Camera {
            position: Vec3::ZERO,
            target: forward,
            ..*camera
        };
        let [.., a, b, c, d] = crate::frustum_slice_corners(&local, aspect, 0., 1.);
        let lights = shadows.cascades.map(|s| s.view_proj);
        let light = lights[0].row(2).truncate().normalize_or_zero();
        let far = Vec4::from_array(shadows.cascades.map(|s| s.split_far));
        // Allow both PCF axes plus one texel for snapping to the sample
        // centre. Deferred world position reconstruction subtracts terms
        // of order |eye| / near before division by 1 / depth.
        let precision = 32. * f32::EPSILON * (1. + camera.position.abs().max_element());
        let pad = Vec4::from_array(lights.map(|m| {
            let texel = 2. / (settings.resolution as f32 * m.row(0).truncate().length());
            settings.normal_bias + std::f32::consts::SQRT_2 * (settings.pcf_radius + 1) as f32 * texel
        })) + precision * (Vec4::ONE + far / camera.near);
        // The projected hull edges are either corner rays or edges of
        // the far rectangle. Degenerate directions give a zero normal.
        let axes = [a, b, c, d, b - a, d - a].map(|edge| {
            let normal = light.cross(edge).normalize_or_zero();
            let rays = Vec4::new(normal.dot(a), normal.dot(b), normal.dot(c), normal.dot(d));
            // Each snapped light view has a slightly different rounded
            // basis. Cover its full depth extrusion along this axis.
            let guard = pad + Vec4::from_array(lights.map(|m| {
                let z = m.row(2).truncate();
                normal.dot(z).abs() / z.length_squared()
            }));
            ReceiverAxis {
                normal,
                min: far * rays.min_element().min(0.) - guard,
                max: far * rays.max_element().max(0.) + guard,
            }
        });
        Some(Self {
            eye: camera.position,
            axes,
        })
    }

    fn rejected(&self, bounds: Box3) -> u32 {
        let p = bounds.center() - self.eye;
        let h = bounds.half();
        let mut mask = 0;
        for axis in &self.axes {
            let center = axis.normal.dot(p);
            let radius = axis.normal.abs().dot(h);
            mask |= (Vec4::splat(center - radius).cmpgt(axis.max)
                | Vec4::splat(center + radius).cmplt(axis.min))
                .bitmask();
        }
        mask
    }
}

// Edge contractions stay within a cell and use an original vertex. Never merge
// disconnected shells. Boundary vertices (including split UV/normal seams)
// are pinned. The same VB and skinning inputs serve every index range.
fn root(parent: &mut [u32], mut i: u32) -> u32 {
    while parent[i as usize] != i {
        let p = parent[i as usize];
        parent[i as usize] = parent[p as usize];
        i = parent[i as usize];
    }
    i
}
fn compatible(a: &SkinnedVertex, b: &SkinnedVertex, shadow: bool) -> bool {
    if !shadow && Vec3::from_array(a.normal).dot(Vec3::from_array(b.normal)) < 0.76 {
        return false;
    }
    // Large skin-weight differences stretch even short edges in motion.
    for (&bone, &weight) in a.bones.iter().zip(&a.weights) {
        if weight > 0.15 {
            let other: f32 = b
                .bones
                .iter()
                .zip(b.weights)
                .filter(|(k, _)| **k == bone)
                .map(|(_, w)| w)
                .sum();
            if (weight - other).abs() > 0.15 {
                return false;
            }
        }
    }
    true
}
// The depth-only proxy can weld UV and normal seams, but only where every
// animation will place both vertices at exactly the same position.
fn shadow_topology(mesh: &SkinnedMesh) -> Vec<u32> {
    let mut canonical = std::collections::HashMap::with_capacity(mesh.vertices.len());
    let mut remap = Vec::with_capacity(mesh.vertices.len());
    for (i, v) in mesh.vertices.iter().enumerate() {
        let key = (
            v.position.map(f32::to_bits),
            v.bones,
            v.weights.map(f32::to_bits),
        );
        remap.push(*canonical.entry(key).or_insert(i as u32));
    }
    mesh.indices.iter().map(|&id| remap[id as usize]).collect()
}
fn boundaries(edges: &mut [u32], indices: &[u32]) {
    edges.fill(0);
    for t in indices.chunks_exact(3) {
        for j in 0..3 {
            edges[t[j] as usize] ^= t[(j + 1) % 3] ^ t[(j + 2) % 3];
        }
    }
}
fn simplify(
    mesh: &SkinnedMesh,
    source: &[u32],
    edges: &[u32],
    origin: Vec3,
    cell: f32,
    shadow: bool,
    out: &mut Vec<u32>,
) -> f32 {
    let v = &mesh.vertices;
    let keys: Vec<_> = v
        .iter()
        .map(|p| {
            ((Vec3::from_array(p.position) - origin) / cell)
                .floor()
                .as_ivec3()
        })
        .collect();
    let mut parent: Vec<u32> = (0..v.len() as u32).collect();
    for t in source.chunks_exact(3) {
        for (i, j) in [(t[0], t[1]), (t[1], t[2]), (t[2], t[0])] {
            if keys[i as usize] != keys[j as usize] {
                continue;
            }
            let a = root(&mut parent, i);
            let b = root(&mut parent, j);
            if a == b {
                continue;
            }
            let (mut x, mut y) = (a.min(b) as usize, a.max(b) as usize);
            if edges[y] != 0 {
                std::mem::swap(&mut x, &mut y);
            }
            if edges[y] != 0
                || !compatible(&v[x], &v[y], shadow)
                || !compatible(&v[y], &v[x], shadow)
            {
                continue;
            }
            parent[y] = x as u32;
        }
    }
    let mut err = 0.0f32;
    for i in 0..parent.len() {
        let r = root(&mut parent, i as u32);
        if r as usize != i {
            let a = Vec3::from_array(v[i].position);
            err = err.max(a.distance(Vec3::from_array(v[r as usize].position)));
        }
    }
    for t in source.chunks_exact(3) {
        let [a, b, c] = [
            parent[t[0] as usize],
            parent[t[1] as usize],
            parent[t[2] as usize],
        ];
        if a != b && b != c && a != c {
            out.extend_from_slice(&[a, b, c]);
        }
    }
    err
}

#[derive(Default, Debug, Clone)]
pub(crate) struct Draw {
    pub indices: Range<u32>,
    pub instances: Range<u32>,
}
#[derive(Default)]
struct Pass {
    bins: [Vec<u32>; LEVELS],
    draws: Vec<Draw>,
}
#[derive(Default)]
pub(crate) struct Geometry {
    ranges: [Range<u32>; LEVELS],
    errors: [f32; LEVELS],
    // Per bone, bind-space centre and half extent. Prepared once at import.
    boxes: Vec<(usize, Vec4, Vec4)>,
    frame_bounds: Vec<Option<Box3>>,
    passes: Vec<Pass>,
    history: Vec<Vec<(u64, usize)>>,
    // Scratch space shared between views, used only if selection changed order.
    by_id: std::collections::HashMap<u64, usize>,
    pub(crate) index_bytes: u64,
    pub(crate) texture_bytes: u64,
    pub(crate) mask: u64,
}
impl Geometry {
    #[cfg(feature = "visibility-tests")]
    pub(crate) fn probe_bounds(&self, index: usize) -> Option<(Vec3, Vec3)> {
        self.frame_bounds.get(index)?.map(|b| (b.lo, b.hi))
    }

    pub(crate) fn build(
        mesh: &SkinnedMesh,
        texture_bytes: u64,
        make_lods: bool,
        max_indices: usize,
    ) -> (Self, Cow<'_, [u32]>) {
        let mut g = Self {
            texture_bytes,
            mask: 1,
            ..Self::default()
        };
        // An oversized mesh skips simplification. Borrow the original
        // indices unless we actually have an extra LOD to append.
        let mut indices = Cow::Borrowed(mesh.indices.as_slice());
        g.ranges[0] = 0..indices.len() as u32;
        let mut boxes = vec![Box3::empty(); mesh.bone_count as usize];
        let mut bounds = Box3::empty();
        let mut safe = true;
        for v in &mesh.vertices {
            let p = Vec3::from_array(v.position);
            bounds.add(p);
            let sum = v.weights.iter().sum::<f32>();
            if !sum.is_finite() || v.weights.iter().any(|w| *w < 0.) {
                safe = false;
                break;
            }
            if sum <= 1e-6 {
                boxes[v.bones[0] as usize].add(p);
            } else {
                for (bone, w) in v.bones.into_iter().zip(v.weights) {
                    if w > 0. {
                        boxes[bone as usize].add(p);
                    }
                }
            }
        }
        if safe {
            g.boxes = boxes
                .into_iter()
                .enumerate()
                .filter(|(_, b)| b.lo.is_finite())
                .map(|(i, b)| (i, b.center().extend(1.), b.half().extend(0.)))
                .collect();
        }
        let extent = (bounds.hi - bounds.lo).max_element();
        // Skip online preprocessing for oversized imports. Keep the validated
        // base mesh and avoid allocating an unbounded simplification workspace.
        if make_lods
            && safe
            && extent.is_finite()
            && extent > 1e-6
            && (3600..=6_000_000).contains(&indices.len())
            && mesh.vertices.len() <= 1_000_000
        {
            // XOR of neighbouring indices cancels on manifold interior edges.
            let mut edges = vec![0; mesh.vertices.len()];
            boundaries(&mut edges, &mesh.indices);
            let mut prev = indices.len();
            let mut error = 0.0f32;
            let mut scratch = Vec::new();
            for (i, div) in [128., 64., 32., 20.].into_iter().enumerate() {
                let level = i + 1;
                if indices.len() + 3 > max_indices {
                    break;
                }
                scratch.clear();
                let welded;
                let shadow = level == LEVELS - 1;
                let source = if shadow {
                    welded = shadow_topology(mesh);
                    boundaries(&mut edges, &welded);
                    &welded
                } else {
                    &mesh.indices
                };
                let e = simplify(
                    mesh,
                    source,
                    &edges,
                    bounds.lo,
                    extent / div,
                    shadow,
                    &mut scratch,
                );
                if scratch.len() < 3
                    || scratch.len() * 10 > prev * 9
                    || indices.len() + scratch.len() > max_indices
                {
                    continue;
                }
                let start = indices.len() as u32;
                indices.to_mut().extend_from_slice(&scratch);
                g.ranges[level] = start..indices.len() as u32;
                prev = scratch.len();
                error = error.max(e);
                g.errors[level] = error;
            }
        }
        g.index_bytes = indices.len() as u64 * 4;
        (g, indices)
    }
    pub(crate) fn draws(&self, view: usize, pass: usize) -> &[Draw] {
        self.passes
            .get(view * PASSES + pass)
            .map(|p| p.draws.as_slice())
            .unwrap_or_default()
    }
    pub(crate) fn counts(&self) -> [usize; LEVELS] {
        std::array::from_fn(|i| self.ranges[i].len() / 3)
    }

    fn level(&self, px: f32, limit: usize, prev: usize) -> usize {
        if !px.is_finite() || px <= 0. {
            return 0;
        }
        (1..=limit)
            .rev()
            .find(|&i| {
                !self.ranges[i].is_empty()
                    && self.errors[i] * px
                        <= if limit == LEVELS - 1 {
                            1.5
                        } else if i <= prev {
                            1.6
                        } else {
                            1.15
                        }
            })
            .unwrap_or(0)
    }
    // A convex combination of bone-transformed points lies inside the union
    // AABB. This covers deformations, carried parts and non-uniform scales.
    fn posed(&self, model: Mat4, pose: &[[f32; 16]]) -> Option<Box3> {
        if self.boxes.is_empty() {
            return None;
        }
        // Keep the entire inner loop in SIMD lanes. A mesh can have a
        // different set of contributing bones from the other outfit parts.
        let mut lo = Vec4::splat(f32::INFINITY);
        let mut hi = Vec4::splat(f32::NEG_INFINITY);
        for &(bone, center, h) in &self.boxes {
            let m = Mat4::from_cols_array(&pose[bone]);
            let p = m * center;
            let r = m.x_axis.abs() * h.x + m.y_axis.abs() * h.y + m.z_axis.abs() * h.z;
            lo = lo.min(p - r);
            hi = hi.max(p + r);
        }
        let world = Box3 {
            lo: lo.truncate(),
            hi: hi.truncate(),
        }
        .transform(model);
        (world.lo.is_finite() && world.hi.is_finite()).then_some(world)
    }
    pub(crate) fn prepare(
        &mut self,
        ctx: &Context<'_>,
        out: &mut Vec<u32>,
        stats: &mut CrowdStats,
    ) {
        let start = ctx.view * PASSES;
        let n = ctx.shadows.count as usize;
        if self.passes.len() < start + PASSES {
            self.passes.resize_with(start + PASSES, Pass::default);
        }
        for p in &mut self.passes[start..start + PASSES] {
            p.draws.clear();
            for bin in &mut p.bins {
                bin.clear()
            }
        }
        let history = &mut self.history;
        history.resize_with(history.len().max(ctx.view + 1), Vec::new);
        let prior = &mut history[ctx.view];
        let has_lods = ctx.options.lod && self.ranges[1..].iter().any(|r| !r.is_empty());
        let reordered = has_lods && prior.iter().zip(ctx.actors).any(|(&(id, _), a)| id != a.id);
        if reordered {
            self.by_id.clear();
            // Snapshot before truncating or overwriting any old slot.
            self.by_id
                .extend(prior.iter().enumerate().filter_map(|(i, &(id, l))| {
                    (l != 0 && ctx.actors.get(i).is_none_or(|a| a.id != id)).then_some((id, l))
                }));
        }
        prior.resize(ctx.actors.len(), (u64::MAX, 0));
        let forward = (ctx.cam.target - ctx.cam.position).normalize_or_zero();
        let focal = ctx.height as f32 * 0.5 / (ctx.cam.fov_y_deg.to_radians() * 0.5).tan();
        // DirectX clip space: -w <= x,y <= w, 0 <= z <= w. Use the
        // positive support vertex for each plane, including boxes crossing
        // the eye. Shadow tests stay independent of this camera.
        let vp = ctx.cam.view_proj(ctx.aspect);
        let [x, y, z, w] = std::array::from_fn(|i| vp.row(i));
        let planes = [w+x, w-x, w+y, w-y, z, w-z];
        let lights = ctx.shadows.cascades.map(|c| c.view_proj);
        let clip = (ctx.options.cull && n > 0).then(|| CascadeClip::new(&lights));
        let active = (1 << n) - 1;
        let texels = lights.map(|m| m.row(0).truncate().length() * 0.5 * ctx.resolution as f32);
        // Shadow detail depends on scale and texel density, not position.
        // Most actors have the same scale. Only reuse exact matches.
        let mut last_scale = f32::NAN;
        let mut proxies = [0; 4];
        if ctx.first_view {
            self.frame_bounds.resize(ctx.actors.len(), None);
        }
        for (i, actor) in ctx.actors.iter().enumerate() {
            if actor.mask & self.mask == 0 {
                self.history[ctx.view][i] = (actor.id, 0);
                continue;
            }
            let pose = &ctx.poses[i * ctx.bones..(i + 1) * ctx.bones];
            let model = actor.model;
            let scale = model
                .x_axis
                .truncate()
                .length()
                .max(model.y_axis.truncate().length())
                .max(model.z_axis.truncate().length());
            if ctx.first_view {
                self.frame_bounds[i] = self.posed(model, pose);
            }
            let bounds = self.frame_bounds[i];
            let mut level = 0;
            if let Some(b) = bounds.filter(|_| has_lods) {
                let depth =
                    (b.center() - ctx.cam.position).dot(forward) - b.half().dot(forward.abs());
                let (id, prior) = self.history[ctx.view][i];
                if depth > ctx.cam.near {
                    let old_level = if id == actor.id {
                        prior
                    } else if reordered {
                        self.by_id.get(&actor.id).copied().unwrap_or(0)
                    } else {
                        0
                    };
                    level = self.level(focal * scale / depth, LEVELS - 2, old_level);
                }
            }
            self.history[ctx.view][i] = (actor.id, level);
            let outside = bounds.is_some_and(|b| {
                let center = b.center().extend(1.);
                let half = b.half().extend(0.);
                let eye = ctx.cam.position;
                let nearest = eye.max(b.lo).min(b.hi);
                nearest.distance_squared(eye) > ctx.color_distance * ctx.color_distance
                    || planes.iter().any(|p| p.dot(center) + p.abs().dot(half) < -0.0001)
            });
            if !outside {
                self.passes[start].bins[level].push(i as u32);
            }
            let rejected = match (&clip, bounds) {
                (Some(clip), Some(b)) => {
                    let mask = clip.rejected(b);
                    match ctx.receivers {
                        Some(r) if mask & active != active => mask | r.rejected(b),
                        _ => mask,
                    }
                }
                _ => 0,
            };
            let use_proxy = has_lods && !ctx.alpha_test && bounds.is_some();
            if use_proxy && scale != last_scale {
                for c in 0..n {
                    proxies[c] = self.level(texels[c] * scale, LEVELS - 1, 0);
                }
                last_scale = scale;
            }
            for c in 0..n {
                if rejected & (1 << c) != 0 {
                    stats.rejected[c] += 1;
                    continue;
                }
                let proxy = if use_proxy { proxies[c] } else { 0 };
                self.passes[start + c + 1].bins[proxy].push(i as u32);
            }
        }
        for j in 0..=n {
            let pass = &mut self.passes[start + j];
            for (l, bin) in pass.bins.iter().enumerate() {
                if bin.is_empty() {
                    continue;
                }
                let head = out.len() as u32;
                out.extend_from_slice(bin);
                let indices = self.ranges[l].clone();
                let triangles = (indices.len() / 3) as u64 * bin.len() as u64;
                stats.draws += 1;
                if j == 0 {
                    stats.color_triangles += triangles;
                    stats.color_lods[l] += bin.len() as u64;
                } else {
                    stats.shadow_triangles[j - 1] += triangles;
                }
                pass.draws.push(Draw {
                    indices,
                    instances: head..out.len() as u32,
                });
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Actor {
    pub model: Mat4,
    pub mask: u64,
    pub id: u64,
}
pub(crate) struct Context<'a> {
    pub view: usize,
    pub first_view: bool,
    pub cam: &'a Camera,
    pub color_distance: f32,
    pub aspect: f32,
    pub height: u32,
    pub resolution: u32,
    pub shadows: &'a ShadowCascades,
    pub receivers: Option<&'a ReceiverClip>,
    pub actors: &'a [Actor],
    pub poses: &'a [[f32; 16]],
    pub bones: usize,
    pub options: CrowdOptions,
    pub alpha_test: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    fn grid() -> SkinnedMesh {
        let mut m = SkinnedMesh {
            bone_count: 1,
            ..Default::default()
        };
        for y in 0..65 {
            for x in 0..65 {
                m.vertices.push(SkinnedVertex {
                    position: [x as f32 / 64., y as f32 / 64., 0.],
                    normal: [0., 0., 1.],
                    ..Default::default()
                });
                if x < 64 && y < 64 {
                    let i = y * 65 + x;
                    m.indices
                        .extend_from_slice(&[i, i + 1, i + 65, i + 1, i + 66, i + 65]);
                }
            }
        }
        m
    }
    #[test]
    fn lod_ranges_pin_open_edges_and_stay_under_the_upload_limit() {
        let mesh = grid();
        let (geo, idx) = Geometry::build(&mesh, 0, true, mesh.indices.len() * 3);
        assert_eq!(geo.counts()[0], 8192);
        assert_eq!(&idx[..mesh.indices.len()], &mesh.indices);
        assert!(geo.counts()[3] > 0 && geo.counts()[3] < 4096);
        let far: Vec<_> = geo.ranges[3].clone().map(|i| idx[i as usize]).collect();
        for x in 0..65 {
            assert!(far.contains(&x));
            assert!(far.contains(&(x * 65)));
        }
        let (_, only_base) = Geometry::build(&mesh, 0, true, mesh.indices.len());
        assert!(matches!(only_base, Cow::Borrowed(_)));
        assert_eq!(only_base, mesh.indices);
    }
    #[test]
    fn posed_box_covers_blended_vertices_and_scaled_models() {
        let mut mesh = grid();
        mesh.bone_count = 2;
        mesh.vertices[0].weights = [0.6, 0.4, 0., 0.];
        mesh.vertices[0].bones[1] = 1;
        let (geo, _) = Geometry::build(&mesh, 0, false, usize::MAX);
        let pose = [
            Mat4::IDENTITY.to_cols_array(),
            Mat4::from_translation(Vec3::new(0., 2., 0.)).to_cols_array(),
        ];
        let b = geo.posed(Mat4::from_scale(Vec3::splat(2.)), &pose).unwrap();
        assert!(b.hi.y >= 4.);
        assert!(b.intersects(Mat4::IDENTITY));
        assert!(b.intersects(Mat4::from_translation(-4. * Vec3::Y)));
        assert!(!b.intersects(Mat4::from_translation(-6. * Vec3::Y)));
        assert!(!b.intersects(Mat4::from_translation(-Vec3::Z)));
    }
    #[test]
    fn cascade_mask_matches_individual_box_tests_including_clip_planes() {
        let lights = [
            Mat4::IDENTITY,
            Mat4::from_translation(Vec3::new(0.1, -0.5, 0.25)) * Mat4::from_rotation_y(0.67),
            Mat4::from_scale(Vec3::new(0.5, 1.5, 0.125)) * Mat4::from_rotation_z(-0.2),
            Mat4::from_rotation_x(1.7) * Mat4::from_translation(Vec3::new(-1., 2., 0.)),
        ];
        let clip = CascadeClip::new(&lights);
        for x in -8..=8 {
            for y in -8..=8 {
                for z in [-0.5, -0.0001, 0., 0.75, 1., 1.0001, 2.] {
                    let lo = Vec3::new(x as f32 * 0.25, y as f32 * 0.25, z);
                    for hi in [lo, lo + Vec3::new(0.25, 0.5, 0.125)] {
                        let b = Box3 { lo, hi };
                        let mask = clip.rejected(b);
                        for (i, &light) in lights.iter().enumerate() {
                            assert_eq!(mask & (1 << i) == 0, b.intersects(light));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn receiver_clip_keeps_casters_on_biased_pcf_taps_at_all_split_corners() {
        let eye = Vec3::new(175., 9., -246.);
        let cam = Camera::look_at(eye, eye + Vec3::new(-1., -0.3, 0.7), 28.);
        for sun in [Vec3::Y, Vec3::new(0.9, 0.1, 0.7), cam.target - eye] {
            for cascades in [1, 2, 4] {
                let settings = ShadowSettings {
                    enabled: true,
                    resolution: 256,
                    cascades,
                    pcf_radius: 2,
                    normal_bias: 0.75,
                    ..Default::default()
                };
                let shadows = crate::compute_shadow_cascades(&cam, 1., sun, settings);
                let clip = ReceiverClip::new(&cam, 1., &shadows, settings).unwrap();
                for i in 0..cascades as usize {
                    let c = shadows.cascades[i];
                    let x = c.view_proj.row(0).truncate();
                    let y = c.view_proj.row(1).truncate();
                    let texel = 2. / (settings.resolution as f32 * x.length());
                    for p in crate::frustum_slice_corners(&cam, 1., c.split_near, c.split_far) {
                        for dx in [-1., 1.] {
                            for dy in [-1., 1.] {
                                let dir = dx * x.normalize() + dy * y.normalize();
                                let caster = p + sun.normalize() * 20.
                                    + dir.normalize() * settings.normal_bias
                                    + dir * (2.5 * texel);
                                let b = Box3 { lo: caster, hi: caster };
                                assert_eq!(clip.rejected(b) & (1 << i), 0);
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn receiver_clip_excludes_unused_map_corners_but_keeps_intersecting_boxes() {
        let cam = Camera::look_at(Vec3::new(0., 2., 5.), Vec3::ZERO, 28.);
        let settings = ShadowSettings {
            enabled: true,
            cascades: 4,
            max_distance: 30.,
            ..Default::default()
        };
        let shadows = crate::compute_shadow_cascades(&cam, 1., Vec3::Y, settings);
        let clip = ReceiverClip::new(&cam, 1., &shadows, settings).unwrap();
        let mut b = Box3 {
            lo: Vec3::new(10., 4., -1.),
            hi: Vec3::new(12., 5., 1.),
        };
        assert!(b.intersects(shadows.cascades[3].view_proj));
        assert_eq!(clip.rejected(b) & 15, 15);
        b.lo.x = 0.;
        assert_eq!(clip.rejected(b) & 8, 0);
        assert!(ReceiverClip::new(&cam, 1., &ShadowCascades::default(), settings).is_none());
    }

    #[test]
    fn per_view_bins_share_pose_ids_and_keep_alpha_shadows() {
        let mesh = grid();
        let (mut geo, _) = Geometry::build(&mesh, 0, true, usize::MAX);
        let actors = [
            Actor {
                model: Mat4::IDENTITY,
                mask: 1,
                id: 7,
            },
            Actor {
                model: Mat4::from_translation(Vec3::X * 4.),
                mask: 1,
                id: 8,
            },
            Actor {
                model: Mat4::IDENTITY,
                mask: 2,
                id: 9,
            },
        ];
        let mut lights = ShadowCascades {
            count: 2,
            ..Default::default()
        };
        lights.cascades[1].view_proj = Mat4::from_translation(-4. * Vec3::X);
        let cam = Camera::look_at(Vec3::Z * 200., Vec3::ZERO, 65.);
        let poses = [Mat4::IDENTITY.to_cols_array(); 3];
        let mut ctx = Context {
            view: 0,
            first_view: true,
            cam: &cam,
            aspect: 1.,
            color_distance: f32::INFINITY,
            height: 1080,
            resolution: 16,
            shadows: &lights,
            receivers: None,
            actors: &actors,
            poses: &poses,
            bones: 1,
            options: Default::default(),
            alpha_test: false,
        };
        let mut stats = CrowdStats::default();
        let mut ids = Vec::new();
        geo.prepare(&ctx, &mut ids, &mut stats);
        assert_eq!(ids, [0, 1, 0, 1]);
        assert_eq!(stats.rejected, [1, 1, 0, 0]);
        assert!(stats.color_triangles < 16384);
        assert!(stats.shadow_triangles[0] < 8192);
        assert_eq!(geo.draws(0, 1)[0].instances, 2..3);
        let close = Camera::look_at(Vec3::Z * 0.5, Vec3::ZERO, 20.);
        ctx.view = 1;
        ctx.first_view = false;
        ctx.cam = &close;
        ctx.alpha_test = true;
        geo.prepare(&ctx, &mut ids, &mut stats);
        assert_eq!(geo.draws(1, 0)[0].indices, 0..24576);
        assert_eq!(geo.draws(1, 1)[0].indices, 0..24576);
        // Only actor 0 intersects this narrow camera. Actor 1 still
        // casts into its own light volume despite its missing colour draw.
        assert_eq!(&ids[4..], &[0, 0, 1]);
        assert_eq!(geo.draws(1, 2)[0].instances, 6..7);
        ctx.options.cull = false;
        ids.clear();
        geo.prepare(&ctx, &mut ids, &mut CrowdStats::default());
        assert_eq!(ids, [0, 0, 1, 0, 1]);
        ctx.color_distance = 0.1;
        ids.clear();
        geo.prepare(&ctx, &mut ids, &mut CrowdStats::default());
        assert_eq!(ids, [0, 1, 0, 1], "colour cutoff never drops a caster");
    }

    #[test]
    fn lod_hysteresis_follows_actor_generation_after_selection_shrinks() {
        let (mut geo, _) = Geometry::build(&grid(), 0, false, usize::MAX);
        geo.ranges[1] = 0..3;
        geo.errors[1] = 1.;
        let a = Actor {
            id: 8,
            mask: 1,
            model: Mat4::IDENTITY,
        };
        let b = Actor { id: 9, ..a };
        let actors = [a, b];
        let cam = Camera::look_at(Vec3::Z * 100., Vec3::ZERO, 90.);
        let mut ctx = Context {
            view: 0,
            first_view: true,
            cam: &cam,
            aspect: 1.,
            color_distance: f32::INFINITY,
            height: 200,
            resolution: 32,
            shadows: &Default::default(),
            receivers: None,
            actors: &actors,
            poses: &[Mat4::IDENTITY.to_cols_array(); 2],
            bones: 1,
            options: Default::default(),
            alpha_test: false,
        };
        let mut ids = Vec::new();
        geo.prepare(&ctx, &mut ids, &mut CrowdStats::default());
        assert_eq!(geo.history[0], [(8, 1), (9, 1)]);
        // 1.3 px lies between the thresholds for entering and leaving LOD 1.
        ctx.height = 260;
        ctx.actors = &actors[1..];
        geo.prepare(&ctx, &mut ids, &mut CrowdStats::default());
        assert_eq!(geo.history[0], [(9, 1)]);
        let replacement = [Actor {
            id: (1 << 32) | 9,
            ..b
        }];
        ctx.actors = &replacement;
        geo.prepare(&ctx, &mut ids, &mut CrowdStats::default());
        assert_eq!(geo.history[0][0].1, 0);
    }

    #[test]
    fn shadow_weld_preserves_incompatible_poses() {
        let mut mesh = SkinnedMesh {
            bone_count: 2,
            ..Default::default()
        };
        let a = SkinnedVertex::default();
        let b = SkinnedVertex { uv: [1., 1.], ..a };
        mesh.vertices = vec![
            a,
            b,
            SkinnedVertex {
                bones: [1, 0, 0, 0],
                ..b
            },
        ];
        mesh.indices = vec![0, 1, 2];
        assert_eq!(shadow_topology(&mesh), [0, 0, 2]);
    }
}
