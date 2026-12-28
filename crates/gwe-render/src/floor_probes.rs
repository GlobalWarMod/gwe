use crate::world::{
    MaterialBatch, WorldBlendMode, WorldMesh, WorldTexture, WorldTextureFormat, WORLD_VERTEX_FLOATS,
};
use glam::{Vec2, Vec3, Vec3Swizzles};
use std::mem::size_of;

const BUDGET: usize = 256 * 1024 * 1024;
// A periodic directory bounds storage even for widely separated geometry.
// Aliases only add candidates: the exact triangle test rejects distant hits.
const SIDE: usize = 512;
const LARGE: usize = SIDE * SIDE;

// A column query at the character's feet. Only the first opaque hit can
// contribute, even if its lightmap is absent. Never average across columns.
#[derive(Default)]
pub(super) struct FloorProbes {
    offsets: Vec<u32>,
    ids: Vec<u32>,
    positions: Vec<Vec3>,
    faces: Vec<Face>,
}

struct Face {
    vertices: [u32; 3],
    energy: [[u8; 3]; 3],
    // Albedo times slope and the second lightmap's static sun visibility
    // are stored separately. Weather can change without rebuilding probes.
    diffuse: [u8; 3],
    sun_mask: [u8; 3],
}

fn cell(p: Vec3) -> (i32, i32) {
    ((p.x * 0.5).floor() as i32, (p.z * 0.5).floor() as i32)
}

fn bucket((x, z): (i32, i32)) -> usize {
    (x as usize & (SIDE - 1)) + SIDE * (z as usize & (SIDE - 1))
}

fn visit_cells(p: [Vec3; 3], mut visit: impl FnMut(usize)) {
    let (x, z) = cell(p[0].min(p[1]).min(p[2]));
    let (u, v) = cell(p[0].max(p[1]).max(p[2]));
    if x.abs_diff(u) > 32 || z.abs_diff(v) > 32 {
        visit(LARGE);
        return;
    }
    for i in x..=u {
        for j in z..=v {
            visit(bucket((i, j)));
        }
    }
}

// Reserve exact vector payloads before filling them. A failure at any stage
// drops all previous allocations; a partial set of blockers is never published.
fn reserve<T>(
    v: &mut Vec<T>,
    count: usize,
    used: &mut usize,
    limit: usize,
) -> Result<(), &'static str> {
    let bytes = count.checked_mul(size_of::<T>()).ok_or("size overflow")?;
    if bytes > limit.saturating_sub(*used) {
        return Err("budget exceeded");
    }
    v.try_reserve_exact(count)
        .map_err(|_| "allocation failed")?;
    *used += v.capacity() * size_of::<T>();
    if *used > limit {
        return Err("budget exceeded");
    }
    Ok(())
}

// Sample RGB only, without expanding an entire BC atlas in CPU memory.
fn rgb(t: &WorldTexture, uv: Vec2) -> Vec3 {
    use WorldTextureFormat::*;
    let x = (uv.x * t.width as f32) as i64;
    let y = (uv.y * t.height as f32) as i64;
    let x = x.clamp(0, t.width as i64 - 1) as usize;
    let y = y.clamp(0, t.height as i64 - 1) as usize;
    let w = t.width as usize;
    match t.format {
        Rgba8 => {
            let b = &t.data[4 * (y * w + x)..];
            Vec3::new(b[0] as f32, b[1] as f32, b[2] as f32) / 255.0
        }
        Bc1 | Bc2 | Bc3 => {
            let stride = t.format.block_bytes().unwrap() as usize;
            let block = (y / 4) * w.div_ceil(4) + x / 4;
            let b = &t.data[(block + 1) * stride - 8..];
            let a = u16::from_le_bytes([b[0], b[1]]);
            let c = u16::from_le_bytes([b[2], b[3]]);
            let unpack = |v: u16| {
                Vec3::new(
                    (v >> 11) as f32 / 31.,
                    ((v >> 5) & 63) as f32 / 63.,
                    (v & 31) as f32 / 31.,
                )
            };
            let (lo, hi) = (unpack(a), unpack(c));
            match (b[4 + y % 4] >> (2 * (x % 4))) & 3 {
                0 => lo,
                1 => hi,
                i if t.format == Bc1 && a <= c => {
                    if i == 2 {
                        (lo + hi) * 0.5
                    } else {
                        Vec3::ZERO
                    }
                }
                i => lo.lerp(hi, (i - 1) as f32 / 3.),
            }
        }
        _ => Vec3::ZERO,
    }
}

impl FloorProbes {
    pub(super) fn build(
        mesh: &WorldMesh,
        textures: &[WorldTexture],
        batches: &[MaterialBatch],
    ) -> Option<Self> {
        let mut bytes = 0;
        match Self::try_build(mesh, textures, batches, BUDGET, &mut bytes) {
            Ok(out) => {
                log::info!(
                    "floor probes: vertices={} faces={} links={} large={} bytes={} limit={}",
                    out.positions.len(),
                    out.faces.len(),
                    out.ids.len(),
                    out.ids.len() - out.offsets[LARGE] as usize,
                    bytes,
                    BUDGET
                );
                Some(out)
            }
            Err(reason) => {
                log::warn!("floor probes disabled: {reason}, triangles={} allocated_bytes={} limit={} retained_bytes=0",
                    mesh.triangle_count(),bytes,BUDGET);
                None
            }
        }
    }

    fn try_build(
        mesh: &WorldMesh,
        textures: &[WorldTexture],
        batches: &[MaterialBatch],
        limit: usize,
        bytes: &mut usize,
    ) -> Result<Self, &'static str> {
        let mut out = Self::default();
        reserve(&mut out.positions, mesh.vertex_count(), bytes, limit)?;
        out.positions.extend(
            mesh.vertices
                .chunks_exact(WORLD_VERTEX_FLOATS)
                .map(Vec3::from_slice),
        );
        reserve(&mut out.offsets, LARGE + 2, bytes, limit)?;
        out.offsets.resize(LARGE + 2, 0);
        let mut count = 0usize;
        for b in batches.iter().filter(|b| b.blend == WorldBlendMode::Opaque) {
            let start = b.index_start as usize;
            for tri in mesh.indices[start..start + b.index_count as usize].chunks_exact(3) {
                if tri.iter().any(|&v| v as usize >= out.positions.len()) {
                    return Err("invalid vertex index");
                }
                let p = [0, 1, 2].map(|i| out.positions[tri[i] as usize]);
                let normal = (p[1] - p[0]).cross(p[2] - p[0]);
                if !normal.is_finite() {
                    return Err("invalid triangle");
                }
                if normal.y.abs() < 1e-8 {
                    continue;
                }
                count += 1;
                // Under the budget even the densest single bucket fits u32.
                if count > limit / size_of::<Face>() {
                    return Err("budget exceeded");
                }
                visit_cells(p, |i| out.offsets[i] += 1);
            }
        }
        reserve(&mut out.faces, count, bytes, limit)?;
        // Inclusive ends become starts by filling backwards in the second pass.
        let mut links = 0u32;
        for end in &mut out.offsets {
            links = links.checked_add(*end).ok_or("too many links")?;
            *end = links;
        }
        reserve(&mut out.ids, links as usize, bytes, limit)?;
        out.ids.resize(links as usize, 0);
        for b in batches.iter().filter(|b| b.blend == WorldBlendMode::Opaque) {
            let start = b.index_start as usize;
            let base = &textures[b.texture as usize];
            // Low-frequency material colour avoids copying texture detail onto actors.
            let mut diffuse = Vec3::ZERO;
            for i in 0..16 {
                diffuse += rgb(base, (Vec2::new((i % 4) as f32, (i / 4) as f32) + 0.5) / 4.) / 16.;
            }
            for tri in mesh.indices[start..start + b.index_count as usize].chunks_exact(3) {
                let verts =
                    [0, 1, 2].map(|i| &mesh.vertices[tri[i] as usize * WORLD_VERTEX_FLOATS..]);
                let p = verts.map(Vec3::from_slice);
                let normal = (p[1] - p[0]).cross(p[2] - p[0]);
                if !normal.is_finite() || normal.y.abs() < 1e-8 {
                    continue;
                }
                let mut energy = [[0; 3]; 3];
                let mut sun_mask = [0; 3];
                let slope = normal.normalize().y.abs();
                if let Some(lm) = textures.get(b.lightmap as usize) {
                    let k = if b.lightmap_base_uv { 3 } else { 8 };
                    let uvs = verts.map(|v| {
                        let uv = Vec2::from_slice(&v[k..]);
                        if b.lightmap_base_uv {
                            uv - uv.floor()
                        } else {
                            uv
                        }
                    });
                    // Match world_gbuffer.wgsl. Without a visibility page,
                    // avoid inventing sunlight under an unlit roof.
                    if let Some(hemi) = textures.get(b.hemi as usize) {
                        sun_mask = uvs.map(|uv| (rgb(hemi, uv).y * 255.).round() as u8);
                    }
                    energy = uvs.map(|uv| {
                        let e = diffuse * rgb(lm, uv) * slope * 2.;
                        e.to_array().map(|x| (x * 255.).round() as u8)
                    });
                }
                let id = out.faces.len() as u32;
                out.faces.push(Face {
                    vertices: [tri[0], tri[1], tri[2]],
                    energy,
                    diffuse: (diffuse * slope)
                        .to_array()
                        .map(|x| (x * 255.).round() as u8),
                    sun_mask,
                });
                visit_cells(p, |i| {
                    out.offsets[i] -= 1;
                    out.ids[out.offsets[i] as usize] = id;
                });
            }
        }
        Ok(out)
    }

    fn sample(&self, pos: Vec3, sunlight: Vec3) -> Vec3 {
        let mut nearest = 1.5;
        let mut light = Vec3::ZERO;
        let bucket_ids =
            |i: usize| &self.ids[self.offsets[i] as usize..self.offsets[i + 1] as usize];
        for &id in bucket_ids(bucket(cell(pos)))
            .iter()
            .rev()
            .chain(bucket_ids(LARGE).iter().rev())
        {
            let Face {
                vertices,
                energy,
                diffuse,
                sun_mask,
            } = &self.faces[id as usize];
            let p = vertices.map(|i| self.positions[i as usize]);
            let a = (p[1] - p[0]).xz();
            let b = (p[2] - p[0]).xz();
            let d = (pos - p[0]).xz();
            let det = a.perp_dot(b);
            let u = d.perp_dot(b) / det;
            let v = a.perp_dot(d) / det;
            let w = 1. - u - v;
            if u.min(v).min(w) < -1e-5 {
                continue;
            }
            let distance = pos.y - (w * p[0].y + u * p[1].y + v * p[2].y);
            if distance < -0.05 || distance >= nearest {
                continue;
            }
            nearest = distance;
            let [r, s, t] = energy.map(|e| Vec3::from_array(e.map(f32::from)) / 255.);
            let visibility =
                Vec3::from_array(sun_mask.map(f32::from)).dot(Vec3::new(w, u, v)) * (2. / 255.);
            let reflected =
                sunlight * Vec3::from_array(diffuse.map(f32::from)) * (visibility / 255.);
            light = (r * w + s * u + t * v + reflected) * (1. - distance.max(0.) / 1.5);
        }
        light
    }

    // Skin shaders ignore alpha. Transport RGB8 as an exact negative integer
    // in the existing instance record, identical for both submission paths.
    pub(super) fn tint(&self, pos: Vec3, mut tint: [f32; 4], env: &crate::Environment) -> [f32; 4] {
        let incidence = Vec3::from_array(env.sun_dir).normalize_or_zero().y.max(0.);
        let sunlight = Vec3::from_array(env.sun_color) * (env.sun_intensity.max(0.) * incidence);
        let [r, g, b] = self
            .sample(pos, sunlight)
            .to_array()
            .map(|x| (x.clamp(0., 1.) * 255.).round() as u32);
        tint[3] = -((r | (g << 8) | (b << 16)) as f32);
        tint
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floor_probes_decode_rgb_blocks() {
        for format in [
            WorldTextureFormat::Bc1,
            WorldTextureFormat::Bc2,
            WorldTextureFormat::Bc3,
        ] {
            let n = format.block_bytes().unwrap() as usize;
            let mut data = vec![0; 2 * n];
            data[2 * n - 8..].copy_from_slice(&[0, 248, 31, 0, 4, 0, 0, 0]);
            let t = WorldTexture::compressed(8, 4, format, 1, data);
            assert_eq!(rgb(&t, Vec2::new(0.5, 0.)), Vec3::X);
            assert_eq!(rgb(&t, Vec2::new(0.625, 0.)), Vec3::Z);
        }
    }

    #[test]
    fn floor_probes_follow_sun_and_material_only_on_exposed_surfaces() {
        let mut mesh = WorldMesh::default();
        for (x, z) in [(-2., -2.), (2., -2.), (0., 2.)] {
            mesh.vertices
                .extend_from_slice(&[x, 0., z, 0., 0., 0., 1., 0., 0., 0.]);
        }
        mesh.indices = (0..3).collect();
        let textures = [
            WorldTexture::rgba8(1, 1, vec![255, 0, 0, 255]),
            WorldTexture::rgba8(1, 1, vec![0, 0, 0, 255]),
            WorldTexture::rgba8(1, 1, vec![0, 128, 0, 255]),
        ];
        let sample = |hemi| {
            FloorProbes::build(
                &mesh,
                &textures,
                &[MaterialBatch {
                    index_count: 3,
                    texture: 0,
                    lightmap: 1,
                    hemi,
                    ..Default::default()
                }],
            )
            .unwrap()
        };
        let sun = crate::Environment {
            sun_dir: Vec3::Y.to_array(),
            sun_color: [1.; 3],
            sun_intensity: 0.5,
            ..Default::default()
        };
        let open = sample(2);
        let tint = |env| open.tint(Vec3::ZERO, [1.; 4], &env)[3];
        assert_eq!(tint(sun), -128.);
        assert_eq!(
            tint(crate::Environment {
                sun_intensity: 0.,
                ..sun
            }),
            0.
        );
        assert_eq!(
            tint(crate::Environment {
                sun_dir: Vec3::NEG_Y.to_array(),
                ..sun
            }),
            0.
        );
        assert_eq!(sample(1).sample(Vec3::ZERO, Vec3::ONE), Vec3::ZERO);
        assert_eq!(sample(u32::MAX).sample(Vec3::ZERO, Vec3::ONE), Vec3::ZERO);
    }

    #[test]
    fn floor_probes_stop_at_an_unlit_slab() {
        let mut mesh = WorldMesh::default();
        for y in [-0.5, 0.] {
            for (x, z) in [(-2., -2.), (2., -2.), (0., 2.)] {
                mesh.vertices
                    .extend_from_slice(&[x, y, z, 0., 0., 0., 1., 0., 0., 0.]);
            }
        }
        mesh.indices = (0..6).collect();
        let textures = [
            WorldTexture::rgba8(1, 1, vec![255; 4]),
            WorldTexture::rgba8(1, 1, vec![255, 0, 0, 255]),
        ];
        let mut batches = [
            MaterialBatch {
                index_count: 3,
                texture: 0,
                lightmap: 1,
                ..Default::default()
            },
            MaterialBatch {
                index_start: 3,
                index_count: 3,
                texture: 0,
                ..Default::default()
            },
        ];
        let mut bytes = 0;
        let complete =
            FloorProbes::try_build(&mesh, &textures, &batches, BUDGET, &mut bytes).unwrap();
        assert_eq!(complete.faces.len(), 2);
        assert!(bytes <= BUDGET);
        let mut failed_bytes = 0;
        let partial =
            FloorProbes::try_build(&mesh, &textures, &batches, bytes - 1, &mut failed_bytes);
        assert!(matches!(partial, Err("budget exceeded")));
        assert!(failed_bytes < bytes);
        let probes = FloorProbes::build(&mesh, &textures, &batches).unwrap();
        assert_eq!(probes.sample(Vec3::ZERO, Vec3::ONE), Vec3::ZERO);
        assert_eq!(probes.sample(Vec3::NEG_Y * 0.5, Vec3::ONE), Vec3::X);
        assert_eq!(probes.sample(Vec3::X * 1.9, Vec3::ONE), Vec3::ZERO);
        // Same directory bucket, a kilometre away from the floor.
        assert_eq!(
            probes.sample(Vec3::new(1024., -0.5, 0.), Vec3::ONE),
            Vec3::ZERO
        );
        batches[1].blend = WorldBlendMode::AlphaTest;
        let probes = FloorProbes::build(&mesh, &textures, &batches).unwrap();
        assert!((probes.sample(Vec3::ZERO, Vec3::ONE).x - 2. / 3.).abs() < 1e-5);
        assert_eq!(probes.sample(Vec3::Y, Vec3::ONE), Vec3::ZERO);
        assert_eq!(
            probes.tint(Vec3::NEG_Y * 0.5, [1.; 4], &crate::Environment::default()),
            [1., 1., 1., -255.]
        );
    }
}
