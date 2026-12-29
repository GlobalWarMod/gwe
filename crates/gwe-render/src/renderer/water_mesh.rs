//! Optional static refinement of sparse water triangles. Original world indices
//! remain authoritative for visibility, transparent sorting, RT and X-Ray.
use super::{
    Buffer, BufferDesc, BufferUsage, Device, MaterialBatch, RhiError, Vec3, WorldBlendMode,
    WorldMesh, WORLD_VERTEX_FLOATS,
};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

// At most 10 MiB of vertices + 4.5 MiB of indices per level. One coarser retry
// on large maps, then fall back as a whole (partial refinement would crack).
const MAX_SOURCE: usize = 32_768;
const MAX_VERTICES: usize = 262_144;
const MAX_TRIANGLES: usize = 393_216;
type Vertex = [f32; WORLD_VERTEX_FLOATS];
type Point = [u32; 3];
type Edge = [Point; 2];

pub(super) enum Surface {
    Off,
    Pending(Vec<Face>),
    Ready(Gpu),
}

pub(super) struct Face {
    start: u32,
    vertices: [Vertex; 3],
}

impl Face {
    fn horizontal(&self) -> bool {
        let [a, b, c] = self.vertices.map(|v| Vec3::from_slice(&v));
        let n = (b - a).cross(c - a);
        n.y.abs() > 0.9 * n.length() && self.vertices.iter().all(|v| v[6].abs() > 0.8)
    }

    fn points(&self) -> [Point; 3] {
        self.vertices
            .map(|v| std::array::from_fn(|axis| if v[axis] == 0. { 0 } else { v[axis].to_bits() }))
    }

    fn edges(&self) -> [Edge; 3] {
        let p = self.points();
        std::array::from_fn(|i| {
            let (a, b) = (p[i], p[(i + 1) % 3]);
            [a.min(b), a.max(b)]
        })
    }
}

impl Surface {
    pub(super) fn capture(mesh: &WorldMesh, batches: &[MaterialBatch]) -> Self {
        let mut faces = Vec::new();
        for b in batches
            .iter()
            .filter(|b| b.water && b.blend == WorldBlendMode::AlphaBlend)
        {
            if faces.len() + b.index_count as usize / 3 > MAX_SOURCE {
                return Self::Off;
            }
            for start in (b.index_start..b.index_start + b.index_count).step_by(3) {
                let mut vertices = [[0.; WORLD_VERTEX_FLOATS]; 3];
                for (i, v) in vertices.iter_mut().enumerate() {
                    let offset = mesh.indices[start as usize + i] as usize * WORLD_VERTEX_FLOATS;
                    let Some(data) = mesh.vertices.get(offset..offset + WORLD_VERTEX_FLOATS) else {
                        return Self::Off;
                    };
                    v.copy_from_slice(data);
                    // High water only uses lm_uv for packed static lighting.
                    // Instance 1 stores packed RGB (or -1) and the wave mask.
                    if v[9] != -65536. || !(0.0..=16777215.).contains(&v[8]) {
                        v[8] = -1.;
                    }
                    v[9] = 0.;
                }
                faces.push(Face { start, vertices });
            }
        }
        if !faces.iter().any(Face::horizontal) {
            return Self::Off;
        }
        faces.sort_unstable_by_key(|face| face.start);
        Self::Pending(faces)
    }

    pub(super) fn prepare(&mut self, device: &dyn Device) {
        if !matches!(self, Self::Pending(_)) {
            return;
        }
        let Self::Pending(faces) = std::mem::replace(self, Self::Off) else {
            return;
        };
        let Some(mesh) = Mesh::build(&faces, 0.70).or_else(|| Mesh::build(&faces, 1.15)) else {
            log::warn!("water refinement exceeds mesh budget, keeping static surface");
            return;
        };
        match mesh.upload(device) {
            Ok(gpu) => {
                log::info!(
                    "water refinement: {} source triangles, {} triangles, {} vertices",
                    faces.len(),
                    gpu.indices / 3,
                    gpu.vertices
                );
                *self = Self::Ready(gpu);
            }
            Err(error) => log::warn!("water refinement unavailable: {error}"),
        }
    }

    pub(super) fn gpu(&self) -> Option<&Gpu> {
        if let Self::Ready(gpu) = self {
            Some(gpu)
        } else {
            None
        }
    }
}

pub(super) struct Gpu {
    pub(super) vb: Buffer,
    pub(super) ib: Buffer,
    pub(super) vertices: u32,
    pub(super) indices: u32,
    ranges: Ranges,
}

impl Gpu {
    pub(super) fn range(&self, start: u32, count: u32) -> Option<Range<u32>> {
        self.ranges.lookup(start, count)
    }
}

// One entry per source triangle sorted by original index offset. Culled
// subranges can start or end inside a material batch.
#[derive(Default)]
struct Ranges(Vec<(u32, Range<u32>)>);

impl Ranges {
    fn lookup(&self, start: u32, count: u32) -> Option<Range<u32>> {
        let i = self.0.binary_search_by_key(&start, |r| r.0).ok()?;
        let (end, last) = self.0.get(i + count.checked_sub(3)? as usize / 3)?;
        (*end + 3 == start + count).then_some(self.0[i].1.start..last.end)
    }
}

#[derive(Default)]
struct Mesh {
    vertices: Vec<Vertex>,
    indices: Vec<u32>,
    ranges: Ranges,
}

impl Mesh {
    fn build(faces: &[Face], spacing: f32) -> Option<Self> {
        // Match by position across UV and material seams. Open, non-manifold
        // and steep boundaries stay at authored height, including all splits.
        let mut counts = HashMap::<Edge, u32>::new();
        for face in faces.iter().filter(|f| f.horizontal()) {
            for edge in face.edges() {
                *counts.entry(edge).or_default() += 1;
            }
        }
        let pinned: HashSet<_> = counts
            .iter()
            .filter(|(_, n)| **n != 2)
            .flat_map(|(edge, _)| *edge)
            .collect();
        let mut mesh = Self::default();
        for face in faces {
            let start = mesh.indices.len() as u32;
            let base = mesh.vertices.len() as u32;
            let ids = [base, base + 1, base + 2];
            if mesh.vertices.len() + 3 > MAX_VERTICES || mesh.indices.len() >= 3 * MAX_TRIANGLES {
                return None;
            }
            mesh.vertices.extend(face.vertices);
            if face.horizontal() {
                for (id, p) in ids.into_iter().zip(face.points()) {
                    mesh.vertices[id as usize][9] = u8::from(!pinned.contains(&p)) as f32;
                }
                let shore = face.edges().map(|edge| counts[&edge] != 2);
                mesh.split(ids, shore, spacing * spacing, &mut HashMap::new(), 0)?;
            } else {
                mesh.indices.extend(ids);
            }
            mesh.ranges
                .0
                .push((face.start, start..mesh.indices.len() as u32));
        }
        Some(mesh)
    }

    // Longest-edge bisection. Every shared edge splits at the same world
    // midpoints until it meets the same length threshold in both faces.
    fn split(
        &mut self,
        mut ids: [u32; 3],
        mut shore: [bool; 3],
        limit: f32,
        mids: &mut HashMap<[u32; 2], u32>,
        depth: u8,
    ) -> Option<()> {
        if depth > 40 || self.indices.len() >= MAX_TRIANGLES * 3 {
            return None;
        }
        let p = ids.map(|id| Vec3::from_slice(&self.vertices[id as usize]));
        let mut longest = limit;
        let mut edge = None;
        for i in 0..3 {
            let d = p[i].distance_squared(p[(i + 1) % 3]);
            if d > longest {
                longest = d;
                edge = Some(i);
            }
        }
        let Some(i) = edge else {
            self.indices.extend(ids);
            return Some(());
        };
        ids.rotate_left(i);
        shore.rotate_left(i);
        let [a, b, c] = ids;
        let key = [a.min(b), a.max(b)];
        let m = if let Some(&m) = mids.get(&key) {
            m
        } else {
            if self.vertices.len() >= MAX_VERTICES {
                return None;
            }
            let m = self.vertices.len() as u32;
            let (x, y) = (self.vertices[a as usize], self.vertices[b as usize]);
            let mut v = std::array::from_fn(|j| 0.5 * (x[j] + y[j]));
            v[8] = mix_light(x[8], y[8]);
            v[9] = u8::from(!shore[0]) as f32;
            self.vertices.push(v);
            mids.insert(key, m);
            m
        };
        self.split(
            [a, m, c],
            [shore[0], false, shore[2]],
            limit,
            mids,
            depth + 1,
        )?;
        self.split(
            [m, b, c],
            [shore[0], shore[1], false],
            limit,
            mids,
            depth + 1,
        )
    }

    fn upload(self, device: &dyn Device) -> Result<Gpu, RhiError> {
        let upload = |name: &str, usage: BufferUsage, values: &[u32]| -> Result<Buffer, RhiError> {
            let buffer = device.create_buffer(&BufferDesc::new(
                name,
                values.len() as u64 * 4,
                usage | BufferUsage::COPY_DST,
            ))?;
            #[cfg(target_endian = "big")]
            let values: Vec<_> = values.iter().map(|v| v.to_le()).collect();
            device.write_buffer(&buffer, 0, bytemuck::cast_slice::<u32, u8>(values.as_ref()));
            Ok(buffer)
        };
        Ok(Gpu {
            vb: upload(
                "water-refined-vb",
                BufferUsage::VERTEX,
                bytemuck::cast_slice(&self.vertices),
            )?,
            ib: upload("water-refined-ib", BufferUsage::INDEX, &self.indices)?,
            vertices: self.vertices.len() as u32,
            indices: self.indices.len() as u32,
            ranges: self.ranges,
        })
    }
}

fn mix_light(x: f32, y: f32) -> f32 {
    if x < 0. || y < 0. {
        return -1.;
    }
    let (a, b) = (x as u32, y as u32);
    // Average RGB channels independently, without carrying across bytes.
    ((a & b) + (((a ^ b) & 0xfefefe) >> 1)) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lake() -> [Face; 2] {
        let v = |x, z, u| [x, -3., z, u, 0., 0., 1., 0., -1., 0.];
        [
            Face {
                start: 6,
                vertices: [v(0., 0., 0.), v(0., 4., 0.), v(4., 4., 0.)],
            },
            Face {
                start: 9,
                vertices: [v(4., 4., 1.), v(4., 0., 1.), v(0., 0., 1.)],
            },
        ]
    }

    #[test]
    fn shared_diagonal_matches_across_uv_seam_and_only_boundary_is_pinned() {
        let mesh = Mesh::build(&lake(), 0.70).unwrap();
        let mut seam = [HashSet::new(), HashSet::new()];
        let mut area = 0.;
        for tri in mesh.indices.chunks_exact(3) {
            let [a, b, c] = [tri[0], tri[1], tri[2]].map(|id| {
                let v = mesh.vertices[id as usize];
                let boundary = v[0] == 0. || v[2] == 0. || v[0] == 4. || v[2] == 4.;
                assert_eq!(v[9], u8::from(!boundary) as f32);
                if v[0] == v[2] {
                    seam[v[3] as usize].insert(v[0].to_bits());
                }
                Vec3::from_slice(&v)
            });
            let signed = (b - a).cross(c - a).y * 0.5;
            assert!(signed > 0.);
            area += signed;
            assert!(a.distance(b).max(b.distance(c)).max(c.distance(a)) <= 0.70);
        }
        assert_eq!(area, 16.);
        assert!(seam[0].len() > 2);
        assert_eq!(seam[0], seam[1]);
        let left = mesh.ranges.lookup(6, 3).unwrap();
        let right = mesh.ranges.lookup(9, 3).unwrap();
        assert_eq!(left.end, right.start);
        assert_eq!(mesh.ranges.lookup(6, 6), Some(0..mesh.indices.len() as u32));
        assert!(mesh.ranges.lookup(9, 6).is_none());
    }

    #[test]
    fn steep_water_is_fixed_and_ranges_do_not_bridge_other_materials() {
        let mut faces = lake();
        faces[1].start = 18;
        faces[1].vertices[1][1] = 50.;
        let mesh = Mesh::build(&faces, 0.70).unwrap();
        let range = mesh.ranges.lookup(18, 3).unwrap();
        assert_eq!(range.len(), 3);
        assert!(range
            .into_iter()
            .all(|i| mesh.vertices[mesh.indices[i as usize] as usize][9] == 0.));
        assert!(mesh.ranges.lookup(6, 6).is_none());
        assert!(
            Mesh::build(&faces, 1e-10).is_none(),
            "depth cap on pathological spacing"
        );
    }

    #[test]
    fn captured_static_light_survives_subdivision_without_byte_carry() {
        let mut vertices = lake()[0].vertices;
        vertices[0][8] = 0xff0000u32 as f32;
        vertices[1][8] = 0x00ff00u32 as f32;
        vertices[0][9] = -65536.;
        vertices[1][9] = -65536.;
        let mesh = WorldMesh {
            vertices: vertices.concat(),
            indices: vec![0, 1, 2],
        };
        let batch = MaterialBatch {
            index_count: 3,
            blend: WorldBlendMode::AlphaBlend,
            water: true,
            ..Default::default()
        };
        let Surface::Pending(faces) = Surface::capture(&mesh, &[batch]) else {
            panic!()
        };
        let mesh = Mesh::build(&faces, 1.).unwrap();
        let mid = mesh
            .vertices
            .iter()
            .find(|v| v[0] == 0. && v[2] == 2.)
            .unwrap();
        assert_eq!(mid[8], 0x7f7f00u32 as f32);
        assert_eq!(mid[9], 0.);
    }
}
