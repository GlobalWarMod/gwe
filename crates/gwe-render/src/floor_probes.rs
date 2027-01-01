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
    // Faces with lightmaps occupy the prefix. Unlit faces block the same
    // rays but need no colour or sun data.
    lighting: Vec<Lighting>,
}

// Scoped to one uploaded world. Cache only the packed probe component,
// never the instance tint. Aliasing a slot costs a lookup, not precision.
#[derive(Default)]
pub(super) struct ProbeCache(Vec<ProbeEntry>);

#[derive(Clone, Copy)]
struct ProbeEntry {
    pos: Vec3,
    sunlight: Vec3,
    packed: f32,
}

impl ProbeCache {
    const SLOTS: usize = 1024;

    pub(super) fn sample(&mut self, pos: Vec3, sunlight: Vec3, sample: impl FnOnce() -> f32) -> f32 {
        if self.0.is_empty() {
            self.0.resize(Self::SLOTS, ProbeEntry {
                pos: Vec3::NAN,
                sunlight: Vec3::ZERO,
                packed: 0.,
            });
        }
        let bits = pos.x.to_bits().rotate_left(11) ^ pos.z.to_bits().rotate_left(23)
            ^ pos.y.to_bits();
        let slot = (bits.wrapping_mul(0x9e37_79b9) >> (32 - Self::SLOTS.trailing_zeros())) as usize;
        let entry = &mut self.0[slot];
        if entry.pos != pos || entry.sunlight != sunlight {
            *entry = ProbeEntry { pos, sunlight, packed: sample() };
        }
        entry.packed
    }
}

struct Face {
    vertices: [Index; 3],
}

struct Lighting {
    energy: [[u8; 3]; 3],
    // Albedo times slope and the second lightmap's static sun visibility
    // are stored separately. Weather can change without rebuilding probes.
    diffuse: [u8; 3],
    sun_mask: [u8; 3],
}

// Keep geometry and all lighting samples at their original precision. The
// budget allows fewer than 2^24 live vertices (12 bytes + at least a third
// of a 9-byte face and a 4-byte link per vertex).
#[derive(Clone, Copy, Default)]
struct Index([u8; 3]);

impl Index {
    fn new(index: u32) -> Self {
        debug_assert!(index < 1 << 24);
        let [a, b, c, _] = index.to_le_bytes();
        Self([a, b, c])
    }

    fn get(self) -> usize {
        let [a, b, c] = self.0;
        u32::from_le_bytes([a, b, c, 0]) as usize
    }
}

// Transient source -> compact index map at two bits per mesh vertex.
#[derive(Clone, Copy, Default)]
struct VertexBlock {
    used: u32,
    start: u32,
}

impl VertexBlock {
    fn index(self, source: u32) -> Index {
        let bit = 1u32 << (source % 32);
        debug_assert_ne!(self.used & bit, 0);
        Index::new(self.start + (self.used & (bit - 1)).count_ones())
    }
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

// Keep radiance contiguous for the primary GI and reflection rays.
// The optional second plane can be dropped as a whole on small devices.
#[derive(Default)]
pub(super) struct RayEnergy {
    baked: Vec<u32>,
    surfaces: Vec<u32>,
}

impl RayEnergy {
    pub(super) fn into_words(mut self) -> Vec<u32> {
        debug_assert_eq!(self.baked.len(), self.surfaces.len());
        self.baked.extend(self.surfaces);
        self.baked
    }
}

// Matches gi_static_surface in ray_indirect.wgsl. The top bit distinguishes
// material records from RGB radiance, whose top bit stays clear.
fn pack_surface(n: Vec3, albedo: Vec3) -> u32 {
    let l1 = n.abs().element_sum();
    if !l1.is_finite() || l1 == 0.0 {
        return 0;
    }
    let mut oct = n.truncate() / l1;
    if n.z < 0.0 {
        let fold = Vec2::ONE - Vec2::new(oct.y.abs(), oct.x.abs());
        oct = fold
            * Vec2::new(
                if oct.x < 0.0 { -1.0 } else { 1.0 },
                if oct.y < 0.0 { -1.0 } else { 1.0 },
            );
    }
    let [x, y] = (oct * 127.0)
        .round()
        .to_array()
        .map(|v| v as i8 as u8 as u32);
    let [r, g, b] = (albedo.clamp(Vec3::ZERO, Vec3::ONE) * 31.0)
        .round()
        .to_array()
        .map(|v| v as u32);
    0x8000_0000 | x | (y << 8) | (r << 16) | (g << 21) | (b << 26)
}

// Use the spare seven bits of each RGB radiance word. The high bit must
// stay clear so reduced-memory devices can identify a missing material
// plane. A zero code means there is no authored visibility to sample.
fn sky_code(hemi: &WorldTexture, uv: Vec2) -> u8 {
    use WorldTextureFormat::*;
    let x = ((uv.x * hemi.width as f32) as usize).min(hemi.width as usize - 1);
    let y = ((uv.y * hemi.height as f32) as usize).min(hemi.height as usize - 1);
    let texel = (y % 4) * 4 + x % 4;
    let block = (y / 4) * (hemi.width as usize).div_ceil(4) + x / 4;
    let sky = match hemi.format {
        Rgba8 => hemi.data[4 * (y * hemi.width as usize + x) + 3] as f32 / 255.0,
        Bc1 => 1.0,
        Bc2 => {
            let pair = hemi.data[block * 16 + texel / 2];
            ((pair >> (4 * (texel % 2))) & 15) as f32 / 15.0
        }
        Bc3 => {
            let bytes = &hemi.data[block * 16..][..8];
            let bits = u64::from_le_bytes(bytes.try_into().unwrap());
            let a = bytes[0] as f32;
            let b = bytes[1] as f32;
            let value = match ((bits >> (16 + texel * 3)) & 7) as u8 {
                0 => a,
                1 => b,
                6 if a <= b => 0.0,
                7 if a <= b => 255.0,
                k => a + (b - a) * (k - 1) as f32 / if a > b { 7.0 } else { 5.0 },
            };
            value / 255.0
        }
        _ => return 0,
    };
    let sun = (rgb(hemi, uv).y * 15.0).round() as u8;
    1 + sun + 16 * (sky * 6.0).round() as u8
}

// Primitive IDs follow the filtered opaque index stream, including unlit faces.
pub(super) fn append_energy(
    mesh: &WorldMesh,
    textures: &[WorldTexture],
    b: &MaterialBatch,
    indices: &[u32],
    out: &mut RayEnergy,
) {
    let lm = textures.get(b.lightmap as usize);
    let hemi = lm.and_then(|_| textures.get(b.hemi as usize));
    let base = &textures[b.texture as usize];
    for tri in indices.chunks_exact(3) {
        let vertices = [0, 1, 2].map(|i| &mesh.vertices[tri[i] as usize * WORLD_VERTEX_FLOATS..]);
        let [a, c, d] = vertices.map(Vec3::from_slice);
        let mut normal = (c - a).cross(d - a);
        // Keep the offset on the geometric surface's front side even if
        // the exported index winding differs from the shading normals.
        let [na, nc, nd] = vertices.map(|v| Vec3::from_slice(&v[5..]));
        if normal.dot(na + nc + nd) < 0.0 {
            normal = -normal;
        }

        // Three interior barycentric samples (2/3, 1/6, 1/6). Average
        // reflected energy so unlit texels cannot tint neighbouring light.
        let coords = vertices.map(|v| (Vec2::from_slice(&v[3..]), Vec2::from_slice(&v[8..])));
        let uv_bias = (coords[0].0 + coords[1].0 + coords[2].0) / 6.0;
        let atlas_bias = (coords[0].1 + coords[1].1 + coords[2].1) / 6.0;
        let mut reflected = Vec3::ZERO;
        let mut albedo = Vec3::ZERO;
        for (uv, atlas) in coords {
            let uv = uv_bias + uv * 0.5;
            let uv = uv - uv.floor();
            let colour = rgb(base, uv);
            albedo += colour;
            if let Some(lm) = lm {
                let atlas = if b.lightmap_base_uv {
                    uv
                } else {
                    atlas_bias + atlas * 0.5
                };
                reflected += colour * rgb(lm, atlas);
            }
        }
        // The visibility page is low-frequency. Use the triangle centroid
        // instead of three extra block decodes per triangle on level load.
        let sky = hemi.map_or(0, |page| {
            let uv = if b.lightmap_base_uv {
                let center = uv_bias * 2.0;
                center - center.floor()
            } else {
                atlas_bias * 2.0
            };
            sky_code(page, uv)
        });
        let [r, g, b] = (reflected * 85.0).round().to_array();
        out.baked
            .push(u32::from_le_bytes([r as u8, g as u8, b as u8, sky]));
        out.surfaces.push(pack_surface(normal, albedo / 3.0));
    }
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
    fn retained_bytes(&self) -> usize {
        self.positions.capacity() * size_of::<Vec3>()
            + self.faces.capacity() * size_of::<Face>()
            + self.lighting.capacity() * size_of::<Lighting>()
            + self.ids.capacity() * size_of::<u32>()
            + self.offsets.capacity() * size_of::<u32>()
    }

    pub(super) fn build(
        mesh: &WorldMesh,
        textures: &[WorldTexture],
        batches: &[MaterialBatch],
    ) -> Option<Self> {
        Self::build_filtered(mesh, textures, batches, |_| true)
    }

    pub(super) fn build_filtered(
        mesh: &WorldMesh,
        textures: &[WorldTexture],
        batches: &[MaterialBatch],
        include: impl Fn(&[u32]) -> bool,
    ) -> Option<Self> {
        let started = std::time::Instant::now();
        let mut bytes = 0;
        match Self::try_build(mesh, textures, batches, BUDGET, &mut bytes, include) {
            Ok(out) => {
                log::info!(
                    "floor probes: vertices={} faces={} links={} large={} bytes={} limit={} source_vertices={} lit_faces={} peak_bytes={} build_ms={:.2}",
                    out.positions.len(),
                    out.faces.len(),
                    out.ids.len(),
                    out.ids.len() - out.offsets[LARGE] as usize,
                    out.retained_bytes(),
                    BUDGET,
                    mesh.vertex_count(),
                    out.lighting.len(),
                    bytes,
                    started.elapsed().as_secs_f64() * 1000.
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
        include: impl Fn(&[u32]) -> bool,
    ) -> Result<Self, &'static str> {
        let mut out = Self::default();
        let mut blocks = Vec::new();
        let block_count = mesh.vertex_count().div_ceil(32);
        reserve(&mut blocks, block_count, bytes, limit)?;
        blocks.resize(block_count, VertexBlock::default());
        reserve(&mut out.offsets, LARGE + 2, bytes, limit)?;
        out.offsets.resize(LARGE + 2, 0);
        let mut count = 0usize;
        let mut lit_count = 0usize;
        for b in batches.iter().filter(|b| b.blend == WorldBlendMode::Opaque) {
            let start = b.index_start as usize;
            let lit = textures.get(b.lightmap as usize).is_some();
            for tri in mesh.indices[start..start + b.index_count as usize].chunks_exact(3) {
                if tri.iter().any(|&v| v as usize >= mesh.vertex_count()) {
                    return Err("invalid vertex index");
                }
                if !include(tri) {
                    continue;
                }
                let p = [0, 1, 2].map(|i| {
                    Vec3::from_slice(&mesh.vertices[tri[i] as usize * WORLD_VERTEX_FLOATS..])
                });
                let normal = (p[1] - p[0]).cross(p[2] - p[0]);
                if !normal.is_finite() {
                    return Err("invalid triangle");
                }
                if normal.y.abs() < 1e-8 {
                    continue;
                }
                count += 1;
                lit_count += lit as usize;
                // Under the budget even the densest single bucket fits u32.
                if count > limit / size_of::<Face>() {
                    return Err("budget exceeded");
                }
                for &v in tri {
                    blocks[v as usize / 32].used |= 1 << (v % 32);
                }
                visit_cells(p, |i| out.offsets[i] += 1);
            }
        }
        let mut vertex_count = 0u32;
        for block in &mut blocks {
            block.start = vertex_count;
            vertex_count += block.used.count_ones();
        }
        if vertex_count > 1 << 24 {
            return Err("budget exceeded");
        }
        reserve(&mut out.positions, vertex_count as usize, bytes, limit)?;
        reserve(&mut out.faces, count, bytes, limit)?;
        reserve(&mut out.lighting, lit_count, bytes, limit)?;
        // Inclusive ends become starts by filling backwards in the second pass.
        let mut links = 0u32;
        for end in &mut out.offsets {
            links = links.checked_add(*end).ok_or("too many links")?;
            *end = links;
        }
        reserve(&mut out.ids, links as usize, bytes, limit)?;
        out.ids.resize(links as usize, 0);
        for (i, block) in blocks.iter().enumerate() {
            let mut used = block.used;
            while used != 0 {
                let v = 32 * i + used.trailing_zeros() as usize;
                out.positions
                    .push(Vec3::from_slice(&mesh.vertices[v * WORLD_VERTEX_FLOATS..]));
                used &= used - 1;
            }
        }
        // Assign separate ranges without changing insertion order inside
        // each bucket. Coplanar ties still go to the first submitted face.
        out.faces.resize_with(count, || Face {
            vertices: Default::default(),
        });
        let mut unlit = lit_count;
        for b in batches.iter().filter(|b| b.blend == WorldBlendMode::Opaque) {
            let start = b.index_start as usize;
            let lightmap = textures.get(b.lightmap as usize);
            let hemi = textures.get(b.hemi as usize);
            // Low-frequency material colour avoids copying texture detail onto actors.
            let mut diffuse = Vec3::ZERO;
            if lightmap.is_some() {
                let base = &textures[b.texture as usize];
                for i in 0..16 {
                    diffuse +=
                        rgb(base, (Vec2::new((i % 4) as f32, (i / 4) as f32) + 0.5) / 4.) / 16.;
                }
            }
            // Reuse atlas decodes across adjacent triangles in this material.
            // Cache before slope weighting and quantization: a vertex can be
            // shared between a horizontal floor and a ramp.
            let mut cache = [(u32::MAX, Vec3::ZERO, 0u8); 64];
            for tri in mesh.indices[start..start + b.index_count as usize].chunks_exact(3) {
                if !include(tri) {
                    continue;
                }
                let verts =
                    [0, 1, 2].map(|i| &mesh.vertices[tri[i] as usize * WORLD_VERTEX_FLOATS..]);
                let p = verts.map(Vec3::from_slice);
                let normal = (p[1] - p[0]).cross(p[2] - p[0]);
                if !normal.is_finite() || normal.y.abs() < 1e-8 {
                    continue;
                }
                let source = [tri[0], tri[1], tri[2]];
                let id = if let Some(lm) = lightmap {
                    let slope = normal.normalize().y.abs();
                    let k = if b.lightmap_base_uv { 3 } else { 8 };
                    let samples = [0, 1, 2].map(|i| {
                        let v = source[i];
                        let slot = &mut cache[v as usize % 64];
                        if slot.0 != v {
                            let mut uv = Vec2::from_slice(&verts[i][k..]);
                            if b.lightmap_base_uv {
                                uv -= uv.floor();
                            }
                            // Never invent sunlight without a visibility page.
                            let mask = hemi.map_or(0, |t| (rgb(t, uv).y * 255.).round() as u8);
                            *slot = (v, diffuse * rgb(lm, uv), mask);
                        }
                        (slot.1, slot.2)
                    });
                    let id = out.lighting.len();
                    out.lighting.push(Lighting {
                        energy: samples.map(|(e, _)| {
                            (e * slope * 2.)
                                .to_array()
                                .map(|x| (x * 255.).round() as u8)
                        }),
                        diffuse: (diffuse * slope)
                            .to_array()
                            .map(|x| (x * 255.).round() as u8),
                        sun_mask: samples.map(|(_, mask)| mask),
                    });
                    id
                } else {
                    unlit += 1;
                    unlit - 1
                };
                out.faces[id].vertices = source.map(|v| blocks[v as usize / 32].index(v));
                visit_cells(p, |i| {
                    out.offsets[i] -= 1;
                    out.ids[out.offsets[i] as usize] = id as u32;
                });
            }
        }
        Ok(out)
    }

    pub(super) fn sample(&self, pos: Vec3, sunlight: Vec3) -> Vec3 {
        self.sample_column(pos, sunlight, 1.5)
    }

    /// Keep a dark or blocked centre authoritative. A small footprint only
    /// smooths variation around a valid receiver in the same vicinity.
    pub(super) fn sample_model(&self, pos: Vec3) -> Vec3 {
        let pos = pos + Vec3::Y * 0.1;
        let sample = |p| self.sample_column(p, Vec3::ZERO, 2.4);
        let center = sample(pos);
        if center == Vec3::ZERO {
            return center;
        }
        let mut light = center * 4.0;
        for offset in [Vec3::X, Vec3::NEG_X, Vec3::Z, Vec3::NEG_Z] {
            light += sample(pos + 0.25 * offset).min(center * 2.0);
        }
        light * 0.125
    }

    pub(super) fn model_tint(&self, pos: Vec3, tint: [f32; 4], cache: Option<&mut ProbeCache>) -> [f32; 4] {
        let packed = || {
            let [r, g, b] = self.sample_model(pos).to_array()
                .map(|x| (x.clamp(0., 1.) * 255.).round() as u32);
            -((r | (g << 8) | (b << 16)) as f32)
        };
        let mut tint = tint;
        tint[3] = match cache {
            Some(cache) => cache.sample(pos, Vec3::ZERO, packed),
            None => packed(),
        };
        tint
    }

    fn sample_column(&self, pos: Vec3, sunlight: Vec3, range: f32) -> Vec3 {
        let mut nearest = range;
        let mut hit = None;
        let bucket_ids =
            |i: usize| &self.ids[self.offsets[i] as usize..self.offsets[i + 1] as usize];
        for &id in bucket_ids(bucket(cell(pos)))
            .iter()
            .rev()
            .chain(bucket_ids(LARGE).iter().rev())
        {
            let p = self.faces[id as usize]
                .vertices
                .map(|i| self.positions[i.get()]);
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
            hit = self.lighting.get(id as usize).map(|light| (light, w, u, v));
        }
        let Some((light, w, u, v)) = hit else {
            return Vec3::ZERO;
        };
        let [r, s, t] = light
            .energy
            .map(|e| Vec3::from_array(e.map(f32::from)) / 255.);
        let visibility =
            Vec3::from_array(light.sun_mask.map(f32::from)).dot(Vec3::new(w, u, v)) * (2. / 255.);
        let reflected =
            sunlight * Vec3::from_array(light.diffuse.map(f32::from)) * (visibility / 255.);
        (r * w + s * u + t * v + reflected) * (1. - nearest.max(0.) / range)
    }

    // Skin shaders ignore alpha. Transport RGB8 as an exact negative integer
    // in the existing instance record, identical for both submission paths.
    pub(super) fn tint(
        &self,
        pos: Vec3,
        tint: [f32; 4],
        env: &crate::Environment,
        underground: bool,
    ) -> [f32; 4] {
        self.tint_with_cache(pos, tint, env, underground, None)
    }

    pub(super) fn tint_with_cache(
        &self,
        pos: Vec3,
        mut tint: [f32; 4],
        env: &crate::Environment,
        underground: bool,
        cache: Option<&mut ProbeCache>,
    ) -> [f32; 4] {
        // Match write_env_uniform without suppressing baked floor lighting.
        let sunlight = if underground {
            Vec3::ZERO
        } else {
            let incidence = Vec3::from_array(env.sun_dir).normalize_or_zero().y.max(0.);
            Vec3::from_array(env.sun_color) * (env.sun_intensity.max(0.) * incidence)
        };
        let sample = || {
            let [r, g, b] = self.sample(pos, sunlight).to_array()
                .map(|x| (x.clamp(0., 1.) * 255.).round() as u32);
            -((r | (g << 8) | (b << 16)) as f32)
        };
        tint[3] = match cache {
            Some(cache) => cache.sample(pos, sunlight, sample),
            None => sample(),
        };
        tint
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rt_energy_integrates_only_lit_material_colour() {
        let mut mesh = WorldMesh::default();
        for u in [0., 0., 1.] {
            mesh.vertices.extend_from_slice(&[0., 0., 0., u, 0., 0., 1., 0., u, 0.]);
        }
        let mut textures = [
            WorldTexture::rgba8(2, 1, vec![255, 0, 0, 255, 0, 255, 0, 255]),
            WorldTexture::rgba8(2, 1, vec![0, 0, 0, 255, 255, 255, 255, 255]),
        ];
        let batch = MaterialBatch { texture: 0, lightmap: 1, ..Default::default() };
        let mut energy = RayEnergy::default();
        append_energy(&mesh, &textures, &batch, &[0, 1, 2], &mut energy);
        textures[1] = WorldTexture::rgba8(1, 1, vec![0, 0, 0, 255]);
        append_energy(&mesh, &textures, &batch, &[0, 1, 2], &mut energy);
        assert_eq!(energy.baked, [85 << 8, 0]);
    }

    #[test]
    fn rt_materials_follow_primitive_ids_even_without_a_lightmap() {
        let mut mesh = WorldMesh::default();
        for [x, y, z] in [[0., 0., 0.], [1., 0., 0.], [0., 1., 0.]] {
            mesh.vertices
                .extend_from_slice(&[x, y, z, 0., 0., 0., 0., -1., 0., 0.]);
        }
        let textures = [
            WorldTexture::rgba8(1, 1, vec![255, 0, 0, 255]),
            WorldTexture::rgba8(1, 1, vec![0, 255, 0, 255]),
            WorldTexture::rgba8(1, 1, vec![255; 4]),
        ];
        let unlit = MaterialBatch {
            texture: 0,
            ..Default::default()
        };
        let lit = MaterialBatch {
            texture: 1,
            lightmap: 2,
            ..Default::default()
        };
        let mut energy = RayEnergy::default();
        append_energy(&mesh, &textures, &unlit, &[0, 1, 2, 0, 0, 0], &mut energy);
        append_energy(&mesh, &textures, &lit, &[2, 1, 0], &mut energy);
        // Both windings face -Z (octahedral corner). A degenerate face
        // retains its slot but cannot launch a secondary ray.
        assert_eq!(
            energy.into_words(),
            [0, 0, 0xff00, 0x801f_7f7f, 0, 0x83e0_7f7f]
        );
    }

    #[test]
    fn rt_sky_metadata_reserves_the_material_bit_and_zero_for_missing_pages() {
        for (g, a, expected) in [(0, 0, 1), (255, 255, 112), (0, 255, 97), (255, 0, 16)] {
            let page = WorldTexture::rgba8(1, 1, vec![0, g, 0, a]);
            assert_eq!(sky_code(&page, Vec2::ONE), expected);
            assert_eq!(sky_code(&page, Vec2::ZERO) & 128, 0);
        }
    }

    #[test]
    fn rt_sky_decodes_bc_visibility_without_unpacking_the_atlas() {
        let mut page = WorldTexture::rgba8(4, 4, vec![0; 64]);
        std::sync::Arc::make_mut(&mut page.data).truncate(16);
        page.format = WorldTextureFormat::Bc3;
        std::sync::Arc::make_mut(&mut page.data)[0] = 4;
        std::sync::Arc::make_mut(&mut page.data)[1] = 20;
        // Last two samples select the explicit zero/one endpoints.
        std::sync::Arc::make_mut(&mut page.data)[7] = (6 << 2) | (7 << 5);
        assert_eq!(sky_code(&page, Vec2::new(0.65, 0.99)), 1);
        assert_eq!(sky_code(&page, Vec2::ONE), 97);
        std::sync::Arc::make_mut(&mut page.data)[0] = 255;
        std::sync::Arc::make_mut(&mut page.data)[1] = 0;
        std::sync::Arc::make_mut(&mut page.data)[2] = 4;
        assert_eq!(sky_code(&page, Vec2::ZERO), 49);
        page.format = WorldTextureFormat::Bc2;
        std::sync::Arc::make_mut(&mut page.data)[0] = 0xf0;
        assert_eq!(sky_code(&page, Vec2::ZERO), 1);
        assert_eq!(sky_code(&page, Vec2::new(0.33, 0.0)), 97);
    }

    #[test]
    fn rt_surface_oct_normals_cover_both_hemispheres() {
        for x in -3..=3 {
            for y in -3..=3 {
                for z in -3..=3 {
                    let n = Vec3::new(x as f32, y as f32, z as f32);
                    let word = pack_surface(n, Vec3::ONE);
                    if n == Vec3::ZERO {
                        assert_eq!(word, 0);
                        continue;
                    }
                    assert_eq!(word >> 16, 0xffff);
                    let [u, v, _, _] = word.to_le_bytes().map(|b| b as i8 as f32 / 127.);
                    let mut decoded = Vec3::new(u, v, 1. - u.abs() - v.abs());
                    let fold = (-decoded.z).max(0.);
                    decoded.x -= fold * u.signum();
                    decoded.y -= fold * v.signum();
                    assert!(decoded.normalize().dot(n.normalize()) > 0.9998);
                }
            }
        }
        assert_eq!(pack_surface(Vec3::NAN, Vec3::ONE), 0);
    }

    #[test]
    fn floor_probes_compact_sparse_vertices_and_bound_peak_storage() {
        for id in [0, 0xff, 0x100, 0xffff, 0x10000, 0xffffff] {
            assert_eq!(Index::new(id).get(), id as usize);
        }
        let mut mesh = WorldMesh {
            vertices: vec![0.; 4097 * WORLD_VERTEX_FLOATS],
            // Shared vertices across block boundaries, unused holes,
            // a vertical face and a degenerate triangle.
            indices: vec![31, 32, 4096, 31, 4096, 0, 1, 2, 3, 5, 5, 5],
        };
        for (v, p) in [
            (31, [-1., 0., -1.]),
            (32, [1., 0., -1.]),
            (4096, [1., 0., 1.]),
            (0, [-1., 0., 1.]),
            (2, [1., 0., 0.]),
            (3, [0., 1., 0.]),
        ] {
            let i = v * WORLD_VERTEX_FLOATS;
            mesh.vertices[i..i + 3].copy_from_slice(&p);
        }
        let batches = [MaterialBatch {
            index_count: 12,
            ..Default::default()
        }];
        let textures = [WorldTexture::rgba8(1, 1, vec![255; 4])];
        let mut peak = 0;
        let probes = FloorProbes::try_build(&mesh, &textures, &batches, BUDGET, &mut peak, |_| true).unwrap();
        assert_eq!(probes.positions.len(), 4);
        assert_eq!(probes.faces.len(), 2);
        assert!(probes.lighting.is_empty());
        assert_eq!(probes.faces[0].vertices.map(Index::get), [1, 2, 3]);
        assert_eq!(probes.faces[1].vertices.map(Index::get), [1, 3, 0]);
        assert_eq!(
            probes.retained_bytes(),
            4 * (LARGE + 2) + 4 * 12 + 2 * 9 + 8 * 4
        );
        assert_eq!(peak, probes.retained_bytes() + 129 * 8);
        assert!(FloorProbes::try_build(&mesh, &textures, &batches, peak, &mut 0, |_| true).is_ok());
        assert!(matches!(
            FloorProbes::try_build(&mesh, &textures, &batches, peak - 1, &mut 0, |_| true),
            Err("budget exceeded")
        ));
        mesh.indices[11] = 4097;
        assert!(matches!(
            FloorProbes::try_build(&mesh, &textures, &batches, BUDGET, &mut 0, |_| true),
            Err("invalid vertex index")
        ));
    }

    #[test]
    fn floor_probes_reuse_samples_without_sharing_slope_or_material() {
        let mut mesh = WorldMesh::default();
        for [x, y, z] in [
            [0., 0., 0.],
            [1., 0., 0.],
            [0., 0., 1.],
            [0., 1., -1.],
            [-1., 0., 0.],
        ] {
            mesh.vertices
                .extend_from_slice(&[x, y, z, 0., 0., 0., 1., 0., 0., 0.]);
        }
        mesh.indices = vec![0, 1, 2, 0, 1, 3, 0, 2, 4];
        let textures = [
            WorldTexture::rgba8(1, 1, vec![255; 4]),
            WorldTexture::rgba8(1, 1, vec![100, 0, 0, 255]),
            WorldTexture::rgba8(1, 1, vec![0, 0, 100, 255]),
        ];
        let batches = [
            MaterialBatch {
                index_count: 6,
                lightmap: 1,
                ..Default::default()
            },
            MaterialBatch {
                index_start: 6,
                index_count: 3,
                lightmap: 2,
                ..Default::default()
            },
        ];
        let probes = FloorProbes::build(&mesh, &textures, &batches).unwrap();
        assert_eq!(probes.lighting[0].energy, [[200, 0, 0]; 3]);
        assert_eq!(probes.lighting[1].energy, [[141, 0, 0]; 3]);
        assert_eq!(probes.lighting[2].energy, [[0, 0, 200]; 3]);
        for (pos, expected) in [
            (Vec3::new(0.25, 0., 0.25), Vec3::X * 200.),
            (Vec3::new(0.25, 0.25, -0.25), Vec3::X * 141.),
            (Vec3::new(-0.25, 0., 0.25), Vec3::Z * 200.),
        ] {
            assert!((probes.sample(pos, Vec3::ZERO) * 255. - expected).length() < 1e-4);
        }
    }

    #[test]
    fn floor_probes_preserve_coplanar_order_and_large_blockers() {
        let mut mesh = WorldMesh::default();
        for (y, extent) in [(0., 1.), (0.25, 100.)] {
            for (x, z) in [(-extent, -extent), (extent, -extent), (0., extent)] {
                mesh.vertices
                    .extend_from_slice(&[x, y, z, 0., 0., 0., 1., 0., 0., 0.]);
            }
        }
        mesh.indices = vec![0, 1, 2, 0, 1, 2, 3, 4, 5];
        let textures = [WorldTexture::rgba8(1, 1, vec![255; 4])];
        let slab = MaterialBatch {
            index_count: 3,
            ..Default::default()
        };
        let floor = MaterialBatch {
            index_start: 3,
            lightmap: 0,
            ..slab
        };
        let roof = MaterialBatch {
            index_start: 6,
            ..slab
        };
        let first = FloorProbes::build(&mesh, &textures, &[slab, floor, roof]).unwrap();
        assert_eq!(first.sample(Vec3::ZERO, Vec3::ZERO), Vec3::ZERO);
        let second = FloorProbes::build(&mesh, &textures, &[floor, slab, roof]).unwrap();
        assert_eq!(second.sample(Vec3::ZERO, Vec3::ZERO), Vec3::ONE);
        assert_eq!(second.sample(Vec3::Y * 0.25, Vec3::ONE), Vec3::ZERO);
    }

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
    fn floor_probe_cache_is_exact_bounded_and_world_local() {
        let mut cache = ProbeCache::default();
        let sun = Vec3::Y;
        let pos = Vec3::new(0.5, 0., -8.);
        assert_eq!(cache.sample(pos, sun, || -9.), -9.);
        assert_eq!(cache.sample(pos, sun, || panic!("exact repeat")), -9.);
        assert_eq!(cache.sample(pos, Vec3::ZERO, || -5.), -5.);
        assert_eq!(cache.sample(pos + Vec3::Y * 0.00001, Vec3::ZERO, || -1.), -1.);
        for i in 0..4096 {
            let p = pos + Vec3::X * (i as f32 + 1.);
            assert_eq!(cache.sample(p, sun, || -(i as f32)), -(i as f32));
        }
        assert_eq!(cache.0.len(), ProbeCache::SLOTS);
        assert!(cache.0.len() * size_of::<ProbeEntry>() <= 32 * 1024);
        let mut next_world = ProbeCache::default();
        assert_eq!(next_world.sample(pos, sun, || -11.), -11.);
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
        let mut cache = ProbeCache::default();
        for (indoor, rgb) in [(false, 0.5), (false, 1.), (true, 0.2), (false, 0.8)] {
            let color = [rgb, 0., 0.4, 1.];
            assert_eq!(
                open.tint_with_cache(Vec3::ZERO, color, &sun, indoor, Some(&mut cache)),
                open.tint(Vec3::ZERO, color, &sun, indoor),
            );
        }
        let tint = |env| open.tint(Vec3::ZERO, [1.; 4], &env, false)[3];
        assert_eq!(tint(sun), -128.);
        assert_eq!(open.tint(Vec3::ZERO, [1.; 4], &sun, true)[3], 0.);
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
        let mut energy = RayEnergy::default();
        append_energy(&mesh, &textures, &batches[1], &mesh.indices[3..], &mut energy);
        append_energy(&mesh, &textures, &batches[0], &mesh.indices[..3], &mut energy);
        assert_eq!(energy.baked, [0, 255]);
        let complete =
            FloorProbes::try_build(&mesh, &textures, &batches, BUDGET, &mut bytes, |_| true).unwrap();
        assert_eq!(complete.faces.len(), 2);
        assert!(bytes <= BUDGET);
        let mut failed_bytes = 0;
        let partial =
            FloorProbes::try_build(&mesh, &textures, &batches, bytes - 1, &mut failed_bytes, |_| true);
        assert!(matches!(partial, Err("budget exceeded")));
        assert!(failed_bytes < bytes);
        let probes = FloorProbes::build(&mesh, &textures, &batches).unwrap();
        assert_eq!(probes.sample(Vec3::ZERO, Vec3::ONE), Vec3::ZERO);
        assert_eq!(probes.sample(Vec3::NEG_Y * 0.5, Vec3::ONE), Vec3::X);
        assert_eq!(probes.sample_model(Vec3::ZERO), Vec3::ZERO);
        let moving_slab = FloorProbes::build_filtered(&mesh, &textures, &batches, |tri| tri[0] < 3)
            .unwrap();
        let elevated = Vec3::Y * 1.3;
        assert_eq!(moving_slab.sample(elevated, Vec3::ZERO), Vec3::ZERO);
        assert!(moving_slab.sample_model(elevated).x > 0.15);
        assert_eq!(moving_slab.sample_model(elevated).yz(), Vec2::ZERO);
        let tint = [1., 0.75, 0.5, 1.];
        let packed = moving_slab.model_tint(elevated, tint, None);
        let mut cache = ProbeCache::default();
        assert_eq!(moving_slab.model_tint(elevated, tint, Some(&mut cache)), packed);
        assert_eq!(&packed[..3], &tint[..3]);
        assert!(packed[3] < 0.);
        let prop = super::super::prop_lighting(&mesh, &textures, &batches);
        let [fallback, tag] = prop([0.; 3]);
        assert_eq!(tag, -65536.);
        assert_eq!(fallback as u32, 0x0a0a0a);
        let [red, _] = prop([0., -0.5, 0.]);
        assert_eq!(red as u32, 0x0a0a80);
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
            probes.tint(Vec3::NEG_Y * 0.5, [1.; 4], &crate::Environment::default(), true),
            [1., 1., 1., -255.]
        );
    }
}
