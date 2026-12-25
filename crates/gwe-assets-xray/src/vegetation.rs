//! Vegetation classification of `level.cform` collision triangles.
//!
//! X-Ray's level compiler drops the whole static geometry of trees and bushes
//! into `level.cform`, including the huge alpha-tested leaf / bush cards. Each
//! cform face stores a game-material id (`CformFace::material`, the `id` of a
//! `gamemtl.xr` entry):
//!
//! * `materials\bush` (id 37) and `materials\bush_sux` (id 95) - the leaf and
//!   bush cards: tens of m² each, mostly vertical. They should not block the
//!   player (the capsule walks through the bush; gameplay may only slow the
//!   movement a little, see the app's foliage field);
//! * `materials\tree_trunk` (id 39) - trunks / branches: stay solid so trees
//!   still block;
//! * everything else (terrain, walls, props, `materials\fake` invisible walls)
//!   stays solid.
//!
//! With `gamemtl.xr` available the ids are resolved by material name. When the
//! file is missing (a partial working root), the ids known from the game's
//! `gamemtl.xr` ([`FALLBACK_FOLIAGE_IDS`]) are accepted only when their
//! triangles actually look like foliage cards ([`classify_cform`]), so a mod
//! that renumbers its materials does not lose building collision.

use crate::chunk::read_chunks_lenient;
use crate::error::{XrayError, XrayResult};
use crate::level::CformMesh;

/// `GAMEMTLS_CHUNK_MTLS`: chunk of material sub-chunks inside `gamemtl.xr`.
pub const GAMEMTLS_CHUNK_MTLS: u32 = 0x1002;
/// `GAMEMTL_CHUNK_MAIN`: `id: u32`, `name: zstring`, `desc: zstring`.
pub const GAMEMTL_CHUNK_MAIN: u32 = 0x1000;
/// `GAMEMTL_CHUNK_FLAGS`: `flags: u32`.
pub const GAMEMTL_CHUNK_FLAGS: u32 = 0x1001;

/// Material ids of foliage cards in the stock (CoP / GlobalWar) `gamemtl.xr`:
/// `materials\bush` and `materials\bush_sux`. Used only as a fallback when no
/// `gamemtl.xr` is present, and only after the geometric check passes.
pub const FALLBACK_FOLIAGE_IDS: [u16; 2] = [37, 95];

/// Substrings (lower-case) of game-material names that mark foliage / bushes
/// whose collision must not block movement. `tree_trunk` and `grass` are not
/// included: trunks stay solid and grass is a flat terrain surface.
const FOLIAGE_NAME_PARTS: [&str; 6] = ["bush", "kust", "leaf", "leaves", "foliage", "listva"];

/// Average triangle area (m²) a fallback material must reach to be accepted
/// as foliage cards (the real bush cards average ~14-18 m²; buildings are
/// well below 1 m²).
pub const FALLBACK_MIN_AVG_AREA: f64 = 4.0;
/// Minimum fraction of near-vertical triangles (`|ny| < 0.5`) a fallback
/// material must have to be accepted as foliage cards.
pub const FALLBACK_MIN_VERTICAL_FRAC: f64 = 0.55;
/// Minimum face count of a fallback material before it can be accepted.
pub const FALLBACK_MIN_FACES: usize = 8;

/// One material entry of `gamemtl.xr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameMaterial {
    pub id: u32,
    pub name: String,
    pub flags: u32,
}

/// Parsed `gamemtl.xr`: the game materials (id -> name/flags).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameMaterials {
    pub materials: Vec<GameMaterial>,
}

impl GameMaterials {
    /// Parses `gamemtl.xr` (chunk container: `0x1002` materials, each made of
    /// `0x1000` main (`id`, name, description) and `0x1001` flags chunks).
    pub fn parse(data: &[u8]) -> XrayResult<Self> {
        let (chunks, _tail) = read_chunks_lenient(data);
        let mtls = chunks
            .iter()
            .find(|c| c.id == GAMEMTLS_CHUNK_MTLS && !c.compressed);
        let Some(mtls) = mtls else {
            return Err(XrayError::invalid("gamemtl.xr", "no 0x1002 materials chunk"));
        };
        let payload = &data[mtls.offset..mtls.end()];
        let (entries, _tail) = read_chunks_lenient(payload);
        let mut out = Vec::new();
        for e in &entries {
            if e.compressed {
                continue;
            }
            let ep = &payload[e.offset..e.end()];
            let (subs, _tail) = read_chunks_lenient(ep);
            let mut id: Option<u32> = None;
            let mut name = String::new();
            let mut flags = 0u32;
            for s in &subs {
                if s.compressed {
                    continue;
                }
                let sp = &ep[s.offset..s.end()];
                match s.id {
                    GAMEMTL_CHUNK_MAIN => {
                        if sp.len() < 5 {
                            continue;
                        }
                        id = Some(u32::from_le_bytes([sp[0], sp[1], sp[2], sp[3]]));
                        let end = sp[4..]
                            .iter()
                            .position(|&b| b == 0)
                            .map(|p| 4 + p)
                            .unwrap_or(sp.len());
                        name = String::from_utf8_lossy(&sp[4..end]).into_owned();
                    }
                    GAMEMTL_CHUNK_FLAGS => {
                        if sp.len() >= 4 {
                            flags = u32::from_le_bytes([sp[0], sp[1], sp[2], sp[3]]);
                        }
                    }
                    _ => {}
                }
            }
            if let Some(id) = id {
                out.push(GameMaterial { id, name, flags });
            }
        }
        if out.is_empty() {
            return Err(XrayError::invalid("gamemtl.xr", "materials chunk has no entries"));
        }
        Ok(Self { materials: out })
    }

    /// Name of the material with the given id.
    pub fn name_of(&self, id: u32) -> Option<&str> {
        self.materials.iter().find(|m| m.id == id).map(|m| m.name.as_str())
    }

    /// Whether the material `id` is a foliage / bush material.
    pub fn is_foliage(&self, id: u32) -> bool {
        self.name_of(id).is_some_and(is_foliage_material_name)
    }

    /// Ids of every foliage / bush material in the table.
    pub fn foliage_ids(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self
            .materials
            .iter()
            .filter(|m| is_foliage_material_name(&m.name))
            .map(|m| m.id as u16)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }
}

/// Whether a `gamemtl.xr` material name is a foliage / bush material whose
/// collision cards must not block movement.
pub fn is_foliage_material_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    FOLIAGE_NAME_PARTS.iter().any(|p| lower.contains(p))
}

/// Result of splitting a cform mesh into solid and foliage faces.
#[derive(Debug, Clone, Default)]
pub struct CformVegetation {
    /// Indices into `CformMesh::faces` that stay in the physics trimesh.
    pub solid_faces: Vec<u32>,
    /// Indices into `CformMesh::faces` of foliage cards (not solid; used for
    /// the "walking through a bush" slowdown field).
    pub foliage_faces: Vec<u32>,
    /// Material ids classified as foliage.
    pub foliage_ids: Vec<u16>,
    /// `true` when `foliage_ids` came from the geometric fallback check
    /// (no `gamemtl.xr`), not from material names.
    pub used_fallback: bool,
}

impl CformVegetation {
    /// Total faces classified (`solid + foliage`).
    pub fn total_faces(&self) -> usize {
        self.solid_faces.len() + self.foliage_faces.len()
    }
}

/// Per-material triangle statistics used to validate fallback ids.
fn material_stats(cf: &CformMesh) -> Vec<(u16, usize, f64, f64)> {
    // (material, faces, total area, vertical faces)
    let mut map: std::collections::BTreeMap<u16, (usize, f64, usize)> = Default::default();
    for f in &cf.faces {
        let Some(a) = cf.vertices.get(f.v[0] as usize) else { continue };
        let Some(b) = cf.vertices.get(f.v[1] as usize) else { continue };
        let Some(c) = cf.vertices.get(f.v[2] as usize) else { continue };
        let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let n = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if !len.is_finite() || len <= 1.0e-9 {
            continue;
        }
        let e = map.entry(f.material).or_insert((0, 0.0, 0));
        e.0 += 1;
        e.1 += 0.5 * len as f64;
        if (n[1] / len).abs() < 0.5 {
            e.2 += 1;
        }
    }
    map.into_iter()
        .map(|(m, (n, area, vert))| (m, n, area / n.max(1) as f64, vert as f64 / n.max(1) as f64))
        .collect()
}

/// Splits a cform mesh into solid faces and foliage cards.
///
/// `materials` is the parsed `gamemtl.xr` when available: foliage ids are the
/// materials whose name matches [`is_foliage_material_name`]. Without the table,
/// [`FALLBACK_FOLIAGE_IDS`] are accepted only if that material's triangles
/// actually look like foliage cards (enough faces, big average area, mostly
/// vertical): a mod with a different material numbering keeps its collision.
pub fn classify_cform(cf: &CformMesh, materials: Option<&GameMaterials>) -> CformVegetation {
    let named: Vec<u16> = materials.map(|gm| gm.foliage_ids()).unwrap_or_default();
    let (ids, fallback): (Vec<u16>, bool) = if !named.is_empty() {
        (named, false)
    } else {
        let st = material_stats(cf);
        let mut picked = Vec::new();
        for cand in FALLBACK_FOLIAGE_IDS {
            if let Some(&(_, n, avg_area, vert_frac)) = st.iter().find(|s| s.0 == cand) {
                if n >= FALLBACK_MIN_FACES
                    && avg_area >= FALLBACK_MIN_AVG_AREA
                    && vert_frac >= FALLBACK_MIN_VERTICAL_FRAC
                {
                    picked.push(cand);
                }
            }
        }
        (picked, true)
    };
    let mut out = CformVegetation {
        foliage_ids: ids.clone(),
        used_fallback: fallback,
        ..Default::default()
    };
    out.solid_faces.reserve(cf.faces.len());
    for (i, f) in cf.faces.iter().enumerate() {
        if ids.contains(&f.material) {
            out.foliage_faces.push(i as u32);
        } else {
            out.solid_faces.push(i as u32);
        }
    }
    out
}

/// Builds the solid trimesh (vertices + triangle indices) from the faces in
/// `solid_faces` ([`CformVegetation::solid_faces`]), re-using the original
/// cform vertices (faces whose vertices are missing or non-finite are skipped).
pub fn build_solid_trimesh(
    cf: &CformMesh,
    solid_faces: &[u32],
) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
    let mut remap = vec![u32::MAX; cf.vertices.len()];
    let mut verts: Vec<[f32; 3]> = Vec::new();
    let mut indices: Vec<[u32; 3]> = Vec::with_capacity(solid_faces.len());
    for &fi in solid_faces {
        let Some(face) = cf.faces.get(fi as usize) else { continue };
        let mut tri = [0u32; 3];
        let mut ok = true;
        for (k, &vi) in face.v.iter().enumerate() {
            let Some(src) = cf.vertices.get(vi as usize) else {
                ok = false;
                break;
            };
            if !(src[0].is_finite() && src[1].is_finite() && src[2].is_finite()) {
                ok = false;
                break;
            }
            let slot = &mut remap[vi as usize];
            if *slot == u32::MAX {
                *slot = verts.len() as u32;
                verts.push(*src);
            }
            tri[k] = *slot;
        }
        if ok {
            indices.push(tri);
        }
    }
    (verts, indices)
}

/// World-space triangles (`[[x,y,z]; 3]`) of the foliage faces.
pub fn foliage_triangles(cf: &CformMesh, foliage_faces: &[u32]) -> Vec<[[f32; 3]; 3]> {
    let mut out = Vec::with_capacity(foliage_faces.len());
    for &fi in foliage_faces {
        let Some(face) = cf.faces.get(fi as usize) else { continue };
        let (Some(a), Some(b), Some(c)) = (
            cf.vertices.get(face.v[0] as usize),
            cf.vertices.get(face.v[1] as usize),
            cf.vertices.get(face.v[2] as usize),
        ) else {
            continue;
        };
        if a.iter().chain(b).chain(c).all(|v| v.is_finite()) {
            out.push([*a, *b, *c]);
        }
    }
    out
}

/// Reads a `gamemtl.xr` from raw bytes, returning `None` on any parse error
/// (the caller then falls back to [`classify_cform`] without a table).
pub fn parse_gamemtl_lenient(data: &[u8]) -> Option<GameMaterials> {
    GameMaterials::parse(data).ok()
}

/// Voxel size (m) of [`FoliageField`].
pub const FOLIAGE_CELL_SIZE: f32 = 1.0;
/// Margin (m) around a foliage card within which the capsule counts as inside
/// the bush (about the capsule radius).
pub const FOLIAGE_MARGIN: f32 = 0.45;
/// Hard cap of the field storage (bits; 8 MB) so a bogus bbox cannot exhaust
/// memory: the cell size doubles until the grid fits.
const FOLIAGE_MAX_VOXELS: usize = 64 * 1024 * 1024;

#[inline]
fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}
#[inline]
fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
#[inline]
fn dist2_3(a: [f32; 3], b: [f32; 3]) -> f32 {
    let d = sub3(a, b);
    dot3(d, d)
}

/// Squared distance (m²) from point `p` to triangle `(a, b, c)`
/// (closest point on the triangle, Ericson, *Real-Time Collision Detection*).
pub fn point_triangle_dist2(p: [f32; 3], a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> f32 {
    let ab = sub3(b, a);
    let ac = sub3(c, a);
    let ap = sub3(p, a);
    let d1 = dot3(ab, ap);
    let d2 = dot3(ac, ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return dist2_3(p, a);
    }
    let bp = sub3(p, b);
    let d3 = dot3(ab, bp);
    let d4 = dot3(ac, bp);
    if d3 >= 0.0 && d4 <= d3 {
        return dist2_3(p, b);
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3);
        return dist2_3(p, [a[0] + ab[0] * v, a[1] + ab[1] * v, a[2] + ab[2] * v]);
    }
    let cp = sub3(p, c);
    let d5 = dot3(ab, cp);
    let d6 = dot3(ac, cp);
    if d6 >= 0.0 && d5 <= d6 {
        return dist2_3(p, c);
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6);
        return dist2_3(p, [a[0] + ac[0] * w, a[1] + ac[1] * w, a[2] + ac[2] * w]);
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6));
        let bc = sub3(c, b);
        return dist2_3(p, [b[0] + bc[0] * w, b[1] + bc[1] * w, b[2] + bc[2] * w]);
    }
    let denom = 1.0 / (va + vb + vc);
    let v = vb * denom;
    let w = vc * denom;
    dist2_3(
        p,
        [a[0] + ab[0] * v + ac[0] * w, a[1] + ab[1] * v + ac[1] * w, a[2] + ab[2] * v + ac[2] * w],
    )
}

/// Voxel grid of foliage-card triangles: "is this point inside a bush / leaf
/// card volume". Built from the cform faces classified as foliage; the player
/// capsule queries it each tick to slow movement slightly while pushing
/// through bushes (the cards themselves are not solid any more).
#[derive(Debug, Clone)]
pub struct FoliageField {
    origin: [f32; 3],
    cell: f32,
    dims: [usize; 3],
    bits: Vec<u64>,
    triangles: usize,
}

impl Default for FoliageField {
    fn default() -> Self {
        Self::empty()
    }
}

impl FoliageField {
    /// Empty field: every query returns `false`.
    pub fn empty() -> Self {
        Self {
            origin: [0.0; 3],
            cell: FOLIAGE_CELL_SIZE,
            dims: [0; 3],
            bits: Vec::new(),
            triangles: 0,
        }
    }

    /// Builds the field from world-space foliage triangles: every voxel whose
    /// centre is within `margin` of a triangle is marked. Non-finite triangles
    /// are ignored.
    pub fn from_triangles(tris: &[[[f32; 3]; 3]], margin: f32) -> Self {
        let margin = if margin.is_finite() { margin.max(0.0) } else { 0.0 };
        let mut lo = [f32::INFINITY; 3];
        let mut hi = [f32::NEG_INFINITY; 3];
        let mut valid = 0usize;
        for t in tris {
            if t.iter().any(|p| !(p[0].is_finite() && p[1].is_finite() && p[2].is_finite())) {
                continue;
            }
            valid += 1;
            for p in t {
                for k in 0..3 {
                    lo[k] = lo[k].min(p[k]);
                    hi[k] = hi[k].max(p[k]);
                }
            }
        }
        if valid == 0 {
            return Self::empty();
        }
        for k in 0..3 {
            lo[k] -= margin;
            hi[k] += margin;
        }
        let mut cell = FOLIAGE_CELL_SIZE;
        let mut dims = [0usize; 3];
        loop {
            let mut ok = true;
            let mut vol = 1usize;
            for k in 0..3 {
                let n = ((hi[k] - lo[k]) / cell).ceil() as usize + 1;
                dims[k] = n;
                match vol.checked_mul(n) {
                    Some(v) if v <= FOLIAGE_MAX_VOXELS => vol = v,
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok || cell > 1024.0 {
                break;
            }
            cell *= 2.0;
        }
        let vol = dims[0].saturating_mul(dims[1]).saturating_mul(dims[2]);
        if vol == 0 || vol > FOLIAGE_MAX_VOXELS {
            return Self::empty();
        }
        let mut field = Self {
            origin: lo,
            cell,
            dims,
            bits: vec![0u64; (vol + 63) / 64],
            triangles: valid,
        };
        // Conservative shell: a voxel centre can be up to half a cell diagonal
        // from any point of its cell, so an unknown cell face never slips
        // between the lattice centres (thin vertical cards stay covered).
        let m_eff = margin + 0.5 * cell * 3.0f32.sqrt();
        let m2 = m_eff * m_eff;
        for t in tris {
            if t.iter().any(|p| !(p[0].is_finite() && p[1].is_finite() && p[2].is_finite())) {
                continue;
            }
            let mut tlo = [f32::INFINITY; 3];
            let mut thi = [f32::NEG_INFINITY; 3];
            for p in t {
                for k in 0..3 {
                    tlo[k] = tlo[k].min(p[k]);
                    thi[k] = thi[k].max(p[k]);
                }
            }
            let mut r = [[0usize; 2]; 3];
            for k in 0..3 {
                let a = ((tlo[k] - margin - field.origin[k]) / cell).floor();
                let b = ((thi[k] + margin - field.origin[k]) / cell).floor();
                if b < 0.0 || a >= field.dims[k] as f32 {
                    r = [[1, 0]; 3];
                    break;
                }
                let i0 = (a.max(0.0) as usize).min(field.dims[k] - 1);
                let i1 = (b.max(0.0) as usize).min(field.dims[k] - 1);
                r[k] = [i0, i1];
            }
            for iy in r[1][0]..=r[1][1] {
                for iz in r[2][0]..=r[2][1] {
                    for ix in r[0][0]..=r[0][1] {
                        let c = [
                            field.origin[0] + (ix as f32 + 0.5) * cell,
                            field.origin[1] + (iy as f32 + 0.5) * cell,
                            field.origin[2] + (iz as f32 + 0.5) * cell,
                        ];
                        if point_triangle_dist2(c, t[0], t[1], t[2]) <= m2 {
                            let i = field.bit_index(ix, iy, iz);
                            field.bits[i >> 6] |= 1u64 << (i & 63);
                        }
                    }
                }
            }
        }
        if field.bits.iter().all(|&w| w == 0) {
            return Self::empty();
        }
        field
    }

    /// Builds the field from the foliage faces of a cform mesh
    /// ([`CformVegetation::foliage_faces`]).
    pub fn from_cform(cf: &CformMesh, foliage_faces: &[u32], margin: f32) -> Self {
        let tris = foliage_triangles(cf, foliage_faces);
        Self::from_triangles(&tris, margin)
    }

    /// `true` when the field has no foliage (every query is `false`).
    pub fn is_empty(&self) -> bool {
        self.bits.is_empty()
    }

    /// Number of foliage triangles the field was built from.
    pub fn triangle_count(&self) -> usize {
        self.triangles
    }

    /// Grid dimensions `(x, y, z)` in cells.
    pub fn dims(&self) -> [usize; 3] {
        self.dims
    }

    /// Cell size (m); may exceed [`FOLIAGE_CELL_SIZE`] when the extent needed
    /// the memory cap.
    pub fn cell_size(&self) -> f32 {
        self.cell
    }

    /// Number of marked cells.
    pub fn set_voxels(&self) -> usize {
        self.bits.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// Storage size in bytes of the bit grid.
    pub fn bytes(&self) -> usize {
        self.bits.len() * 8
    }

    #[inline]
    fn bit_index(&self, ix: usize, iy: usize, iz: usize) -> usize {
        ix + self.dims[0] * (iz + self.dims[2] * iy)
    }

    /// Whether world-space point `p` lies inside the foliage volume.
    pub fn contains(&self, p: [f32; 3]) -> bool {
        if self.bits.is_empty() {
            return false;
        }
        if !(p[0].is_finite() && p[1].is_finite() && p[2].is_finite()) {
            return false;
        }
        let ix = ((p[0] - self.origin[0]) / self.cell).floor();
        let iy = ((p[1] - self.origin[1]) / self.cell).floor();
        let iz = ((p[2] - self.origin[2]) / self.cell).floor();
        if ix < 0.0 || iy < 0.0 || iz < 0.0 {
            return false;
        }
        let (ix, iy, iz) = (ix as usize, iy as usize, iz as usize);
        if ix >= self.dims[0] || iy >= self.dims[1] || iz >= self.dims[2] {
            return false;
        }
        let i = self.bit_index(ix, iy, iz);
        (self.bits[i >> 6] >> (i & 63)) & 1 != 0
    }

    /// Whether a player capsule standing at `feet` (height `height`, m) is
    /// pushing through foliage: samples the capsule axis at knee, waist and
    /// chest heights (the cards are within [`FOLIAGE_MARGIN`] of the mark).
    pub fn capsule_hits(&self, feet: [f32; 3], height: f32) -> bool {
        if self.is_empty() || !height.is_finite() {
            return false;
        }
        for frac in [0.2f32, 0.5, 0.8] {
            if self.contains([feet[0], feet[1] + height * frac, feet[2]]) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::level::CformFace;

    fn chunk(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&id.to_le_bytes());
        v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        v.extend_from_slice(payload);
        v
    }

    fn material(id: u32, name: &str, flags: u32) -> Vec<u8> {
        let mut main = Vec::new();
        main.extend_from_slice(&id.to_le_bytes());
        main.extend_from_slice(name.as_bytes());
        main.push(0);
        main.push(0); // empty description
        let mut m = chunk(GAMEMTL_CHUNK_MAIN, &main);
        m.extend_from_slice(&chunk(GAMEMTL_CHUNK_FLAGS, &flags.to_le_bytes()));
        chunk(0x1000, &m)
    }

    fn gamemtl(entries: &[(u32, &str, u32)]) -> Vec<u8> {
        let mut mtls = Vec::new();
        for &(id, name, flags) in entries {
            mtls.extend_from_slice(&material(id, name, flags));
        }
        chunk(GAMEMTLS_CHUNK_MTLS, &mtls)
    }

    fn face(v: [u32; 3], material: u16) -> CformFace {
        CformFace {
            v,
            material,
            suppress_shadows: false,
            suppress_wm: false,
            sector: 0,
        }
    }

    fn test_cform() -> CformMesh {
        let mut vertices = Vec::new();
        let mut faces = Vec::new();
        // Foliage cards: 16 big vertical quads (2 tris each) at id 37.
        for i in 0..16 {
            let x = i as f32 * 8.0;
            let base = vertices.len() as u32;
            vertices.push([x, 2.0, 0.0]);
            vertices.push([x + 6.0, 2.0, 0.0]);
            vertices.push([x, 9.0, 0.0]);
            vertices.push([x + 6.0, 9.0, 0.0]);
            faces.push(face([base, base + 1, base + 2], 37));
            faces.push(face([base + 1, base + 3, base + 2], 37));
        }
        // Dry bush cards at id 95: 2 big vertical quads.
        for i in 0..4 {
            let x = 200.0 + i as f32 * 8.0;
            let base = vertices.len() as u32;
            vertices.push([x, 0.5, 0.0]);
            vertices.push([x + 5.0, 0.5, 0.0]);
            vertices.push([x, 5.0, 0.0]);
            vertices.push([x + 5.0, 5.0, 0.0]);
            faces.push(face([base, base + 1, base + 2], 95));
            faces.push(face([base + 1, base + 3, base + 2], 95));
        }
        // Trunks (id 39): small vertical quads.
        for i in 0..8 {
            let x = 400.0 + i as f32;
            let base = vertices.len() as u32;
            vertices.push([x, 0.0, 0.0]);
            vertices.push([x + 0.4, 0.0, 0.0]);
            vertices.push([x, 3.0, 0.0]);
            vertices.push([x + 0.4, 3.0, 0.0]);
            faces.push(face([base, base + 1, base + 2], 39));
            faces.push(face([base + 1, base + 3, base + 2], 39));
        }
        // Wood floor triangles (id 2): small, horizontal.
        for i in 0..10 {
            let x = 500.0 + i as f32;
            let base = vertices.len() as u32;
            vertices.push([x, 0.0, 0.0]);
            vertices.push([x + 1.0, 0.0, 0.0]);
            vertices.push([x, 0.0, 1.0]);
            faces.push(face([base, base + 1, base + 2], 2));
        }
        CformMesh {
            version: 4,
            declared_verts: vertices.len() as u32,
            declared_faces: faces.len() as u32,
            aabb: [0.0; 6],
            vertices,
            faces,
            trailing_bytes: 0,
        }
    }

    #[test]
    fn gamemtl_parses_ids_names_and_flags() {
        let data = gamemtl(&[
            (2, "materials\\wood", 0x4000_201e),
            (37, "materials\\bush", 0x2000_2c82),
            (39, "materials\\tree_trunk", 0x4000_2014),
            (95, "materials\\bush_sux", 0x2000_2c82),
        ]);
        let gm = GameMaterials::parse(&data).unwrap();
        assert_eq!(gm.materials.len(), 4);
        assert_eq!(gm.name_of(37), Some("materials\\bush"));
        assert_eq!(gm.name_of(39), Some("materials\\tree_trunk"));
        assert_eq!(gm.materials[1].flags, 0x2000_2c82);
        assert!(gm.is_foliage(37));
        assert!(gm.is_foliage(95));
        assert!(!gm.is_foliage(39));
        assert!(!gm.is_foliage(2));
        assert_eq!(gm.foliage_ids(), vec![37, 95]);
    }

    #[test]
    fn foliage_name_matching_covers_bushes_but_not_trunks_or_grass() {
        assert!(is_foliage_material_name("materials\\bush"));
        assert!(is_foliage_material_name("materials\\bush_sux"));
        assert!(is_foliage_material_name("materials\\leaves"));
        assert!(is_foliage_material_name("materials\\Kust"));
        assert!(!is_foliage_material_name("materials\\tree_trunk"));
        assert!(!is_foliage_material_name("materials\\grass"));
        assert!(!is_foliage_material_name("materials\\fake"));
        assert!(!is_foliage_material_name("default"));
    }

    #[test]
    fn classify_with_table_splits_bush_cards_only() {
        let cf = test_cform();
        let gm = GameMaterials::parse(&gamemtl(&[
            (2, "materials\\wood", 0),
            (37, "materials\\bush", 0),
            (39, "materials\\tree_trunk", 0),
            (95, "materials\\bush_sux", 0),
        ]))
        .unwrap();
        let v = classify_cform(&cf, Some(&gm));
        assert!(!v.used_fallback);
        assert_eq!(v.foliage_ids, vec![37, 95]);
        // 32 bush + 8 bush_sux faces are foliage; the rest is solid.
        assert_eq!(v.foliage_faces.len(), 40);
        assert_eq!(v.solid_faces.len(), cf.faces.len() - 40);
        assert_eq!(v.total_faces(), cf.faces.len());
        assert!(v.foliage_faces.iter().all(|&i| cf.faces[i as usize].material == 37 || cf.faces[i as usize].material == 95));
        assert!(v.solid_faces.iter().all(|&i| {
            let m = cf.faces[i as usize].material;
            m == 39 || m == 2
        }));
    }

    #[test]
    fn classify_without_table_accepts_fallback_ids_when_geometry_looks_like_cards() {
        let cf = test_cform();
        let v = classify_cform(&cf, None);
        assert!(v.used_fallback);
        assert_eq!(v.foliage_ids, vec![37, 95], "both fallback ids pass the card stats");
        assert_eq!(v.foliage_faces.len(), 40);
        assert_eq!(v.solid_faces.len(), cf.faces.len() - 40);
    }

    #[test]
    fn fallback_ids_are_rejected_when_geometry_is_not_foliage() {
        let mut cf = test_cform();
        // Re-tag every face as mat 37 but replace cards with small upright
        // quads (e.g. a mod where id 37 is a wooden fence): stats must reject.
        let mut verts = Vec::new();
        let mut faces = Vec::new();
        for i in 0..20 {
            let x = i as f32 * 2.0;
            let base = verts.len() as u32;
            verts.push([x, 0.0, 0.0]);
            verts.push([x + 0.2, 0.0, 0.0]);
            verts.push([x, 0.6, 0.0]);
            verts.push([x + 0.2, 0.6, 0.0]);
            faces.push(face([base, base + 1, base + 2], 37));
            faces.push(face([base + 1, base + 3, base + 2], 37));
        }
        cf.vertices = verts;
        cf.faces = faces;
        let v = classify_cform(&cf, None);
        assert!(v.used_fallback);
        assert!(v.foliage_ids.is_empty(), "small fence triangles must not be treated as bushes");
        assert!(v.foliage_faces.is_empty());
        assert_eq!(v.solid_faces.len(), cf.faces.len());
        let v2 = classify_cform(&cf, Some(&GameMaterials::default()));
        assert!(v2.foliage_faces.is_empty());
        assert_eq!(v2.solid_faces.len(), cf.faces.len());
    }

    #[test]
    fn solid_trimesh_remaps_vertices_and_keeps_every_solid_face() {
        let cf = test_cform();
        let gm = GameMaterials::parse(&gamemtl(&[
            (2, "materials\\wood", 0),
            (37, "materials\\bush", 0),
            (39, "materials\\tree_trunk", 0),
            (95, "materials\\bush_sux", 0),
        ]))
        .unwrap();
        let v = classify_cform(&cf, Some(&gm));
        let (verts, tris) = build_solid_trimesh(&cf, &v.solid_faces);
        assert_eq!(tris.len(), v.solid_faces.len());
        assert_eq!(verts.len(), 4 * 8 + 3 * 10, "trunk + wood vertices only");
        for t in &tris {
            for &i in t {
                assert!((i as usize) < verts.len());
            }
        }
        // Foliage triangles are returned as world-space triples.
        let fol = foliage_triangles(&cf, &v.foliage_faces);
        assert_eq!(fol.len(), 40);
        assert!(fol.iter().all(|t| t[0][1] >= 0.5 && t[1][1] >= 0.5 && t[2][1] >= 0.5));
    }

    #[test]
    fn gamemtl_parse_rejects_garbage_and_lenient_returns_none() {
        assert!(GameMaterials::parse(&[]).is_err());
        assert!(GameMaterials::parse(&[1, 2, 3, 4]).is_err());
        assert!(parse_gamemtl_lenient(b"not a chunk file").is_none());
        let ok = gamemtl(&[(37, "materials\\bush", 0)]);
        assert_eq!(parse_gamemtl_lenient(&ok).unwrap().foliage_ids(), vec![37]);
    }

    #[test]
    fn point_triangle_distance_handles_vertices_edges_and_face() {
        let a = [0.0f32, 0.0, 0.0];
        let b = [4.0, 0.0, 0.0];
        let c = [0.0, 0.0, 4.0];
        // Inside the face: distance to the plane.
        let d2 = point_triangle_dist2([1.0, 3.0, 1.0], a, b, c);
        assert!((d2 - 9.0).abs() < 1e-4, "face d2 = {d2}");
        // Outside past a vertex (closest = a).
        let d2 = point_triangle_dist2([-1.0, 0.0, -1.0], a, b, c);
        assert!((d2 - 2.0).abs() < 1e-4, "vertex d2 = {d2}");
        // Outside past edge b-c (closest point on the edge).
        let d2 = point_triangle_dist2([3.0, 0.0, 3.0], a, b, c);
        assert!((d2 - 2.0).abs() < 1e-4, "edge d2 = {d2}");
        // Degenerate (zero-area) triangle must not produce NaN.
        let d2 = point_triangle_dist2([1.0, 2.0, 0.0], [0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]);
        assert!((d2 - 4.0).abs() < 1e-4, "degenerate d2 = {d2}");
    }

    #[test]
    fn foliage_field_marks_cells_within_margin_of_cards() {
        // A vertical 6x6 m bush card at z = 10, x in 0..6, y in 1..7.
        let tris: Vec<[[f32; 3]; 3]> = vec![
            [[0.0, 1.0, 10.0], [6.0, 1.0, 10.0], [0.0, 7.0, 10.0]],
            [[6.0, 1.0, 10.0], [6.0, 7.0, 10.0], [0.0, 7.0, 10.0]],
        ];
        let field = FoliageField::from_triangles(&tris, FOLIAGE_MARGIN);
        assert!(!field.is_empty());
        assert_eq!(field.triangle_count(), 2);
        assert!(field.set_voxels() > 0);
        // On the card and at 0.3 m in front/behind: inside the bush volume.
        assert!(field.contains([3.0, 4.0, 10.0]));
        assert!(field.contains([3.0, 4.0, 10.3]));
        assert!(field.contains([3.0, 4.0, 9.7]));
        // Far in front / above / beside the card: clear.
        assert!(!field.contains([3.0, 4.0, 14.0]));
        assert!(!field.contains([3.0, 12.0, 10.0]));
        assert!(!field.contains([-6.0, 4.0, 10.0]));
        // Non-finite queries are safe.
        assert!(!field.contains([f32::NAN, 0.0, 0.0]));
        // Empty field keeps every query false.
        let empty = FoliageField::empty();
        assert!(empty.is_empty());
        assert!(!empty.contains([3.0, 4.0, 10.0]));
        assert!(!empty.capsule_hits([3.0, 0.0, 10.0], 1.82));
    }

    #[test]
    fn foliage_field_capsule_hits_checks_body_heights_only() {
        // A canopy card 6 m above the ground: walking under it does not slow.
        let high = [[[0.0, 8.0, 0.0], [6.0, 8.0, 0.0], [0.0, 12.0, 0.0]]];
        let field = FoliageField::from_triangles(&high, FOLIAGE_MARGIN);
        assert!(!field.capsule_hits([3.0, 0.0, 0.0], 1.82));
        // A low bush card at knee/chest height: walking through it slows.
        let low = [[[0.0, 0.5, 0.0], [6.0, 0.5, 0.0], [0.0, 3.0, 0.0]]];
        let field = FoliageField::from_triangles(&low, FOLIAGE_MARGIN);
        assert!(field.capsule_hits([3.0, 0.0, 0.0], 1.82));
        assert!(!field.capsule_hits([12.0, 0.0, 0.0], 1.82));
    }

    #[test]
    fn foliage_field_builds_from_classified_cform_and_stays_bounded() {
        let cf = test_cform();
        let gm = GameMaterials::parse(&gamemtl(&[
            (2, "materials\\wood", 0),
            (37, "materials\\bush", 0),
            (39, "materials\\tree_trunk", 0),
            (95, "materials\\bush_sux", 0),
        ]))
        .unwrap();
        let v = classify_cform(&cf, Some(&gm));
        let field = FoliageField::from_cform(&cf, &v.foliage_faces, FOLIAGE_MARGIN);
        assert!(!field.is_empty());
        assert_eq!(field.triangle_count(), 40);
        assert!(field.bytes() > 0 && field.bytes() <= 8 * 1024 * 1024);
        // First bush card (x 0..6, y 2..9 at z = 0) marks its centre.
        assert!(field.contains([3.0, 5.0, 0.0]));
        // Trunk / wood area far away from any card stays clear.
        assert!(!field.contains([400.5, 1.5, 0.0]));
        // Absurd extents fall back to a coarser cell or an empty field, never
        // an unbounded allocation.
        let far = [[[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]], [[1.0e7, 0.0, 0.0], [1.0e7 + 1.0, 0.0, 0.0], [1.0e7, 1.0, 0.0]]];
        let big = FoliageField::from_triangles(&far, 0.45);
        assert!(big.bytes() <= 8 * 1024 * 1024, "bytes = {}", big.bytes());
    }
}
