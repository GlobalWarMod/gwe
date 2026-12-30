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
//! With `gamemtl.xr` available the ids are resolved by exact material names
//! (the last path segment of the name, see [`is_foliage_material_name`]); a
//! parsed table is authoritative even when it names no foliage material. When
//! the file is missing or unreadable (a partial working root), the ids known
//! from the game's `gamemtl.xr` ([`FALLBACK_FOLIAGE_IDS`]) are accepted only
//! when their triangles actually look like foliage cards
//! ([`classify_cform_detailed`]), so a mod that renumbers its materials does
//! not lose building collision. The state of the table (`Absent` / `Parsed` /
//! `Unreadable`) and per-material counts by class and area are reported in
//! [`CformVegetation::source`] and [`CformVegetation::stats`] (plan 55 G2).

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
/// usable `gamemtl.xr` is present, and only after the geometric check passes.
pub const FALLBACK_FOLIAGE_IDS: [u16; 2] = [37, 95];

/// Highest game-material id a `CformFace` can store (the 14-bit `material`
/// field of `CDB::TRI`). A `gamemtl.xr` id above this range can never be
/// referenced by a cform face and is not truncated into it (plan 55 G2).
pub const CFORM_MATERIAL_ID_MAX: u16 = 0x3fff;

/// Leaf names (last path segment of a `gamemtl.xr` material name, lower-case)
/// that mark foliage / bush cards whose collision must not block movement.
/// Matched exactly: `tree_trunk` and `grass` stay solid, and a compound name
/// such as `materials\bush_concrete` is not foliage (plan 55 G2).
const FOLIAGE_LEAF_NAMES: [&str; 9] = [
    "bush", "bush_sux", "bush_dry", "kust", "kust_sux", "leaf", "leaves", "foliage", "listva",
];

/// Relative area threshold below which a triangle counts as degenerate
/// (collinear or coincident vertices): `|u x w| <= REL * max(|u|^2, |w|^2)`.
/// The same threshold is used by `gwe_physics::triangle_is_degenerate`.
pub const DEGENERATE_TRIANGLE_REL: f32 = 1.0e-12;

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

    /// Ids of every foliage / bush material that a cform face can reference
    /// (`<= CFORM_MATERIAL_ID_MAX`). Ids above the 14-bit cform range are
    /// dropped instead of being truncated into it.
    pub fn foliage_ids(&self) -> Vec<u16> {
        let mut v: Vec<u16> = self
            .materials
            .iter()
            .filter(|m| m.id <= CFORM_MATERIAL_ID_MAX as u32 && is_foliage_material_name(&m.name))
            .map(|m| m.id as u16)
            .collect();
        v.sort_unstable();
        v.dedup();
        v
    }
}

/// Whether a `gamemtl.xr` material name is a foliage / bush material whose
/// collision cards must not block movement. The last path segment is compared
/// exactly against [`FOLIAGE_LEAF_NAMES`]: substrings do not match, so
/// `materials\bush_concrete` is not a bush.
pub fn is_foliage_material_name(name: &str) -> bool {
    let leaf = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let lower = leaf.to_ascii_lowercase();
    FOLIAGE_LEAF_NAMES.contains(&lower.as_str())
}

/// Availability of the `gamemtl.xr` material table for the classification.
///
/// The three states are kept apart on purpose (plan 55 G2): a parsed table is
/// authoritative even when it names no foliage material, while the geometric
/// fallback is a last resort for a missing or unreadable table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterialTable<'a> {
    /// No `gamemtl.xr` in the asset root.
    Absent,
    /// Parsed `gamemtl.xr`: foliage ids come from exact material names.
    Parsed(&'a GameMaterials),
    /// `gamemtl.xr` exists but could not be read or parsed.
    Unreadable,
}

impl<'a> MaterialTable<'a> {
    /// `Some(table)` -> [`MaterialTable::Parsed`], `None` -> [`MaterialTable::Absent`].
    pub fn from_option(table: Option<&'a GameMaterials>) -> Self {
        match table {
            Some(gm) => MaterialTable::Parsed(gm),
            None => MaterialTable::Absent,
        }
    }
}

/// Where the foliage ids of a [`CformVegetation`] came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClassificationSource {
    /// Exact ids of a parsed `gamemtl.xr` table.
    Table,
    /// A parsed table names no foliage material: every face stays solid.
    TableNoFoliage,
    /// No `gamemtl.xr` at all: geometric fallback on [`FALLBACK_FOLIAGE_IDS`].
    #[default]
    FallbackNoTable,
    /// `gamemtl.xr` could not be read or parsed: geometric fallback, the
    /// caller should report the error.
    FallbackTableError,
}

impl ClassificationSource {
    /// `true` for the two geometric-fallback states.
    pub fn used_fallback(self) -> bool {
        matches!(self, Self::FallbackNoTable | Self::FallbackTableError)
    }

    /// `true` when a `gamemtl.xr` table was parsed.
    pub fn table_present(self) -> bool {
        matches!(self, Self::Table | Self::TableNoFoliage)
    }

    /// `true` when `gamemtl.xr` exists but could not be parsed.
    pub fn table_error(self) -> bool {
        matches!(self, Self::FallbackTableError)
    }
}

/// Per-material diagnostics of one classification: face counts by class and
/// the total triangle area (plan 55 G2).
#[derive(Debug, Clone, PartialEq)]
pub struct MaterialClassStats {
    /// Game material id (14-bit `CformFace::material`).
    pub material: u16,
    /// Faces of this material (all faces).
    pub faces: usize,
    /// Faces kept in the physics trimesh.
    pub solid: usize,
    /// Faces classified as foliage cards.
    pub foliage: usize,
    /// Total area (m^2) of the valid triangles of this material.
    pub area: f64,
    /// Fraction of the valid triangles that are near-vertical (`|ny| < 0.5`).
    pub vertical_frac: f64,
    /// Material name from `gamemtl.xr`, when the table has this id.
    pub name: Option<String>,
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
    /// (no usable `gamemtl.xr`), not from material names.
    pub used_fallback: bool,
    /// Where `foliage_ids` came from (table / no foliage / fallback states).
    pub source: ClassificationSource,
    /// Per-material counts and area, sorted by material id.
    pub stats: Vec<MaterialClassStats>,
}

impl CformVegetation {
    /// Total faces classified (`solid + foliage`).
    pub fn total_faces(&self) -> usize {
        self.solid_faces.len() + self.foliage_faces.len()
    }

    /// Number of faces kept in the physics trimesh.
    pub fn solid_count(&self) -> usize {
        self.solid_faces.len()
    }

    /// Number of faces classified as foliage cards.
    pub fn foliage_count(&self) -> usize {
        self.foliage_faces.len()
    }
}

/// Per-material accumulator of [`material_stats`].
#[derive(Default)]
struct MatAcc {
    /// All faces of this material.
    total: usize,
    /// Faces with resolvable finite vertices and non-zero area.
    valid: usize,
    /// Total area (m^2) of the valid faces.
    area: f64,
    /// Valid faces that are near-vertical (`|ny| < 0.5`).
    vertical: usize,
}

/// Per-material triangle statistics (`material -> acc`, sorted by id).
fn material_stats(cf: &CformMesh) -> std::collections::BTreeMap<u16, MatAcc> {
    let mut map: std::collections::BTreeMap<u16, MatAcc> = Default::default();
    for f in &cf.faces {
        let e = map.entry(f.material).or_default();
        e.total += 1;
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
        e.valid += 1;
        e.area += 0.5 * len as f64;
        if (n[1] / len).abs() < 0.5 {
            e.vertical += 1;
        }
    }
    map
}

/// Splits a cform mesh into solid faces and foliage cards.
///
/// `materials` is the parsed `gamemtl.xr` when available: foliage ids are the
/// materials whose name matches [`is_foliage_material_name`]. Without the table,
/// [`FALLBACK_FOLIAGE_IDS`] are accepted only if that material's triangles
/// actually look like foliage cards (enough faces, big average area, mostly
/// vertical): a mod with a different material numbering keeps its collision.
///
/// Shorthand for [`classify_cform_detailed`]: `Some(table)` maps to
/// [`MaterialTable::Parsed`], `None` to [`MaterialTable::Absent`].
pub fn classify_cform(cf: &CformMesh, materials: Option<&GameMaterials>) -> CformVegetation {
    classify_cform_detailed(cf, MaterialTable::from_option(materials))
}

/// Splits a cform mesh into solid faces and foliage cards, keeping the
/// material-table state apart (plan 55 G2):
///
/// * [`MaterialTable::Parsed`] - exact ids from the table; the geometric
///   fallback never runs, even when the table names no foliage material;
/// * [`MaterialTable::Absent`] / [`MaterialTable::Unreadable`] - the
///   [`FALLBACK_FOLIAGE_IDS`] heuristic is applied and the state is reported
///   in [`CformVegetation::source`];
/// * [`CformVegetation::stats`] carries per-material face counts by class and
///   the total area for every case.
pub fn classify_cform_detailed(cf: &CformMesh, table: MaterialTable<'_>) -> CformVegetation {
    let st = material_stats(cf);
    let (ids, source): (Vec<u16>, ClassificationSource) = match table {
        MaterialTable::Parsed(gm) => {
            let named = gm.foliage_ids();
            let source = if named.is_empty() {
                ClassificationSource::TableNoFoliage
            } else {
                ClassificationSource::Table
            };
            (named, source)
        }
        MaterialTable::Absent | MaterialTable::Unreadable => {
            let mut picked = Vec::new();
            for cand in FALLBACK_FOLIAGE_IDS {
                let Some(acc) = st.get(&cand) else { continue };
                if acc.valid < FALLBACK_MIN_FACES {
                    continue;
                }
                let avg_area = acc.area / acc.valid as f64;
                let vert_frac = acc.vertical as f64 / acc.valid as f64;
                if avg_area >= FALLBACK_MIN_AVG_AREA && vert_frac >= FALLBACK_MIN_VERTICAL_FRAC {
                    picked.push(cand);
                }
            }
            let source = match table {
                MaterialTable::Unreadable => ClassificationSource::FallbackTableError,
                _ => ClassificationSource::FallbackNoTable,
            };
            (picked, source)
        }
    };
    let mut out = CformVegetation {
        foliage_ids: ids.clone(),
        used_fallback: source.used_fallback(),
        source,
        ..Default::default()
    };
    let table_name = |material: u16| match table {
        MaterialTable::Parsed(gm) => gm.name_of(material as u32).map(str::to_owned),
        _ => None,
    };
    let mut stats: Vec<MaterialClassStats> = st
        .iter()
        .map(|(&material, acc)| MaterialClassStats {
            material,
            faces: acc.total,
            solid: 0,
            foliage: 0,
            area: acc.area,
            vertical_frac: if acc.valid > 0 {
                acc.vertical as f64 / acc.valid as f64
            } else {
                0.0
            },
            name: table_name(material),
        })
        .collect();
    let index: std::collections::HashMap<u16, usize> = stats
        .iter()
        .enumerate()
        .map(|(k, s)| (s.material, k))
        .collect();
    out.solid_faces.reserve(cf.faces.len());
    for (i, f) in cf.faces.iter().enumerate() {
        let is_foliage = ids.contains(&f.material);
        if is_foliage {
            out.foliage_faces.push(i as u32);
        } else {
            out.solid_faces.push(i as u32);
        }
        if let Some(&k) = index.get(&f.material) {
            if is_foliage {
                stats[k].foliage += 1;
            } else {
                stats[k].solid += 1;
            }
        }
    }
    out.stats = stats;
    out
}

/// Why one cform face was rejected while building the physics trimesh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaceReject {
    /// `CformMesh::faces` index out of range.
    BadFaceIndex,
    /// A vertex index of the face is outside `CformMesh::vertices`.
    BadVertexIndex,
    /// A vertex coordinate is NaN or infinite.
    NonFiniteVertex,
    /// Two or three vertex indices of the triangle are equal.
    RepeatedVertex,
    /// Zero / near-zero area triangle ([`triangle_is_degenerate`]).
    Degenerate,
}

impl FaceReject {
    /// Short human-readable reason.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BadFaceIndex => "face index out of range",
            Self::BadVertexIndex => "vertex index out of range",
            Self::NonFiniteVertex => "non-finite vertex",
            Self::RepeatedVertex => "repeated vertex index",
            Self::Degenerate => "degenerate (zero area)",
        }
    }
}

/// One rejected face: the face index and the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RejectedFace {
    pub face: u32,
    pub reason: FaceReject,
}

/// How many rejected faces / duplicate samples are kept in the diagnostics.
pub const REJECT_SAMPLE_LIMIT: usize = 8;

/// Counters of the faces rejected by [`build_cform_trimesh`] (never silent).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CformRejects {
    pub bad_face_index: usize,
    pub bad_vertex_index: usize,
    pub non_finite_vertex: usize,
    pub repeated_vertex: usize,
    pub degenerate: usize,
    /// First [`REJECT_SAMPLE_LIMIT`] rejected faces with their reason.
    pub samples: Vec<RejectedFace>,
}

impl CformRejects {
    /// Total number of rejected faces.
    pub fn total(&self) -> usize {
        self.bad_face_index
            + self.bad_vertex_index
            + self.non_finite_vertex
            + self.repeated_vertex
            + self.degenerate
    }

    /// `true` when every face was accepted.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    fn record(&mut self, face: u32, reason: FaceReject) {
        match reason {
            FaceReject::BadFaceIndex => self.bad_face_index += 1,
            FaceReject::BadVertexIndex => self.bad_vertex_index += 1,
            FaceReject::NonFiniteVertex => self.non_finite_vertex += 1,
            FaceReject::RepeatedVertex => self.repeated_vertex += 1,
            FaceReject::Degenerate => self.degenerate += 1,
        }
        if self.samples.len() < REJECT_SAMPLE_LIMIT {
            self.samples.push(RejectedFace { face, reason });
        }
    }
}

/// True when the triangle `(a, b, c)` is degenerate: coincident points or a
/// (near) zero area relative to the edge lengths (`|u x w| <=
/// DEGENERATE_TRIANGLE_REL * max(|u|^2, |w|^2)`). The same rule is used by
/// `gwe_physics::triangle_is_degenerate`; non-finite input returns `false`
/// (it is reported as [`FaceReject::NonFiniteVertex`]).
pub fn triangle_is_degenerate(a: [f32; 3], b: [f32; 3], c: [f32; 3]) -> bool {
    let u = sub3(b, a);
    let w = sub3(c, a);
    let n = [
        u[1] * w[2] - u[2] * w[1],
        u[2] * w[0] - u[0] * w[2],
        u[0] * w[1] - u[1] * w[0],
    ];
    let n2 = dot3(n, n);
    let scale = dot3(u, u).max(dot3(w, w));
    if !(n2.is_finite() && scale.is_finite()) {
        return false;
    }
    if scale <= 0.0 {
        return true;
    }
    let t = DEGENERATE_TRIANGLE_REL * scale;
    n2 <= t * t
}

/// Surface attributes of one cform face (material id + flags) kept alongside
/// the physics trimesh triangles, so a triangle index can be mapped back to
/// its source face, material and sector (plan 55 G2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CformSurface {
    /// Index into `CformMesh::faces`.
    pub face: u32,
    /// 14-bit game material id of the face.
    pub material: u16,
    /// Sector of the face.
    pub sector: u16,
    pub suppress_shadows: bool,
    pub suppress_wm: bool,
}

impl CformSurface {
    /// Surface of `cf.faces[face]`, or `None` when the index is out of range.
    pub fn of_face(cf: &CformMesh, face: u32) -> Option<Self> {
        let f = cf.faces.get(face as usize)?;
        Some(Self {
            face,
            material: f.material,
            sector: f.sector,
            suppress_shadows: f.suppress_shadows,
            suppress_wm: f.suppress_wm,
        })
    }
}

/// Physics trimesh built from cform faces plus the mapping from every output
/// triangle back to its source face / material / sector and the rejection
/// counters (plan 55 G2/G3). `indices[i]` corresponds to `surfaces[i]`.
#[derive(Debug, Clone, Default)]
pub struct CformTrimesh {
    /// Remapped vertices (`[x, y, z]`).
    pub vertices: Vec<[f32; 3]>,
    /// Triangle vertex indices, one triple per accepted face.
    pub indices: Vec<[u32; 3]>,
    /// Source surface of every triangle (`indices` order).
    pub surfaces: Vec<CformSurface>,
    /// Faces that were skipped, with counters and sample indices.
    pub rejected: CformRejects,
}

impl CformTrimesh {
    /// Separates authored, passable liquid faces for an offline player
    /// query filter. Other liquid materials (for example, wet floor tiles)
    /// and extra collision from spawn objects remain part of the solid mesh.
    pub fn split_passable_water(&mut self, materials: &GameMaterials) -> Self {
        const PASSABLE_LIQUID: u32 = (1 << 7) | (1 << 9);
        let ids: Vec<_> = materials.materials.iter().filter_map(|m| {
            let leaf = m.name.rsplit(['\\', '/']).next().unwrap_or(&m.name);
            (m.id <= u32::from(CFORM_MATERIAL_ID_MAX)
                && m.flags & PASSABLE_LIQUID == PASSABLE_LIQUID
                && (leaf.eq_ignore_ascii_case("water") || leaf.eq_ignore_ascii_case("water_radiation")))
                .then_some(m.id as u16)
        }).collect();
        let mut water = Self::default();
        if ids.is_empty() {
            return water;
        }
        let mut remap = std::collections::HashMap::new();
        let mut solid = 0;
        for i in 0..self.indices.len() {
            let surface = self.surfaces[i];
            let triangle = self.indices[i];
            if surface.face != u32::MAX && ids.contains(&surface.material) {
                let compact = triangle.map(|source| {
                    *remap.entry(source).or_insert_with(|| {
                        let index = water.vertices.len() as u32;
                        water.vertices.push(self.vertices[source as usize]);
                        index
                    })
                });
                water.indices.push(compact);
                water.surfaces.push(surface);
            } else {
                self.indices[solid] = triangle;
                self.surfaces[solid] = surface;
                solid += 1;
            }
        }
        self.indices.truncate(solid);
        self.surfaces.truncate(solid);
        water
    }

    /// Number of triangles in the trimesh.
    pub fn triangle_count(&self) -> usize {
        self.indices.len()
    }

    /// Source surface (face index, material, sector, flags) of triangle `tri`.
    pub fn surface_of_triangle(&self, tri: usize) -> Option<CformSurface> {
        self.surfaces.get(tri).copied()
    }

    /// Material id of triangle `tri`.
    pub fn material_of_triangle(&self, tri: usize) -> Option<u16> {
        self.surface_of_triangle(tri).map(|s| s.material)
    }

    /// World-space vertex positions of triangle `tri`.
    pub fn triangle(&self, tri: usize) -> Option<[[f32; 3]; 3]> {
        let t = *self.indices.get(tri)?;
        let a = *self.vertices.get(t[0] as usize)?;
        let b = *self.vertices.get(t[1] as usize)?;
        let c = *self.vertices.get(t[2] as usize)?;
        Some([a, b, c])
    }

    /// Triangle indices grouped by material id: `(material, triangle indices)`,
    /// sorted by material id. Lets a ray consumer resolve the material of a hit
    /// triangle without one body per triangle.
    pub fn triangles_by_material(&self) -> Vec<(u16, Vec<u32>)> {
        let mut map: std::collections::BTreeMap<u16, Vec<u32>> = Default::default();
        for (i, s) in self.surfaces.iter().enumerate() {
            map.entry(s.material).or_default().push(i as u32);
        }
        map.into_iter().collect()
    }
}

/// Builds the physics trimesh from the faces in `faces` (for example
/// [`CformVegetation::solid_faces`]), re-using the original cform vertices.
///
/// Every skipped face is counted in [`CformTrimesh::rejected`] with its reason
/// and the first sample indices; degenerate (zero-area) triangles are dropped
/// and duplicates are kept (use [`duplicate_face_stats`] to count them). Every
/// accepted triangle keeps its source face, material and sector in
/// [`CformTrimesh::surfaces`].
pub fn build_cform_trimesh(cf: &CformMesh, faces: &[u32]) -> CformTrimesh {
    let mut remap = vec![u32::MAX; cf.vertices.len()];
    let mut out = CformTrimesh::default();
    out.indices.reserve(faces.len());
    out.surfaces.reserve(faces.len());
    for &fi in faces {
        let Some(face) = cf.faces.get(fi as usize) else {
            out.rejected.record(fi, FaceReject::BadFaceIndex);
            continue;
        };
        let mut pts = [[0f32; 3]; 3];
        let mut reject = None;
        for (k, &vi) in face.v.iter().enumerate() {
            let Some(src) = cf.vertices.get(vi as usize) else {
                reject = Some(FaceReject::BadVertexIndex);
                break;
            };
            if !(src[0].is_finite() && src[1].is_finite() && src[2].is_finite()) {
                reject = Some(FaceReject::NonFiniteVertex);
                break;
            }
            pts[k] = *src;
        }
        if let Some(reason) = reject {
            out.rejected.record(fi, reason);
            continue;
        }
        if face.v[0] == face.v[1] || face.v[1] == face.v[2] || face.v[0] == face.v[2] {
            out.rejected.record(fi, FaceReject::RepeatedVertex);
            continue;
        }
        if triangle_is_degenerate(pts[0], pts[1], pts[2]) {
            out.rejected.record(fi, FaceReject::Degenerate);
            continue;
        }
        let mut tri = [0u32; 3];
        for (k, &vi) in face.v.iter().enumerate() {
            let slot = &mut remap[vi as usize];
            if *slot == u32::MAX {
                *slot = out.vertices.len() as u32;
                out.vertices.push(cf.vertices[vi as usize]);
            }
            tri[k] = *slot;
        }
        out.indices.push(tri);
        out.surfaces.push(CformSurface {
            face: fi,
            material: face.material,
            sector: face.sector,
            suppress_shadows: face.suppress_shadows,
            suppress_wm: face.suppress_wm,
        });
    }
    out
}

/// Builds the solid trimesh (vertices + triangle indices) from the faces in
/// `solid_faces` ([`CformVegetation::solid_faces`]). Thin wrapper around
/// [`build_cform_trimesh`] kept for the existing callers; the diagnostics and
/// the surface mapping come from the full result.
pub fn build_solid_trimesh(
    cf: &CformMesh,
    solid_faces: &[u32],
) -> (Vec<[f32; 3]>, Vec<[u32; 3]>) {
    let m = build_cform_trimesh(cf, solid_faces);
    (m.vertices, m.indices)
}

/// Duplicate-face diagnostics of a cform mesh: faces that repeat an earlier
/// face's vertex triple (same winding or reversed). Counted only, never
/// removed: dropping a double face needs two-sided ray / contact / material
/// checks first (plan 55 G3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DuplicateFaceStats {
    /// Faces whose unordered vertex triple repeats an earlier face.
    pub duplicate_unordered: usize,
    /// Duplicates with the opposite winding (reversed copy).
    pub reversed: usize,
    /// Duplicates with the same winding.
    pub same_winding: usize,
    /// First [`REJECT_SAMPLE_LIMIT`] duplicate face indices.
    pub samples: Vec<u32>,
}

/// Counts duplicate cform faces (same unordered vertex triple) without
/// removing them; see [`DuplicateFaceStats`].
pub fn duplicate_face_stats(cf: &CformMesh) -> DuplicateFaceStats {
    let mut seen: std::collections::HashMap<[u32; 3], bool> = Default::default();
    let mut out = DuplicateFaceStats::default();
    for (i, f) in cf.faces.iter().enumerate() {
        let [a, b, c] = f.v;
        // Rotate so the smallest index comes first; the order of the two
        // remaining indices carries the winding.
        let (lo, x, y) = if a <= b && a <= c {
            (a, b, c)
        } else if b <= a && b <= c {
            (b, c, a)
        } else {
            (c, a, b)
        };
        let key = [lo, x.min(y), x.max(y)];
        let same_winding = x < y;
        match seen.get(&key) {
            None => {
                seen.insert(key, same_winding);
            }
            Some(&first) => {
                out.duplicate_unordered += 1;
                if first == same_winding {
                    out.same_winding += 1;
                } else {
                    out.reversed += 1;
                }
                if out.samples.len() < REJECT_SAMPLE_LIMIT {
                    out.samples.push(i as u32);
                }
            }
        }
    }
    out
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
            let l = lo[k] - margin;
            let h = hi[k] + margin;
            if !(l.is_finite() && h.is_finite()) {
                // Extreme finite bounds with a huge margin: no bounded grid.
                return Self::empty();
            }
            lo[k] = l;
            hi[k] = h;
        }
        let mut cell = FOLIAGE_CELL_SIZE;
        let mut dims = [0usize; 3];
        loop {
            let mut ok = true;
            let mut vol = 1usize;
            for k in 0..3 {
                // f64 span: `hi - lo` overflows f32 for extreme finite bounds,
                // and `cells` must stay below the cap before `as usize + 1`.
                let cells = ((hi[k] as f64 - lo[k] as f64) / cell as f64).ceil();
                if !cells.is_finite() || cells < 0.0 || cells >= FOLIAGE_MAX_VOXELS as f64 {
                    ok = false;
                    dims[k] = 0;
                    break;
                }
                let n = cells as usize + 1;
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
    #[test]
    fn splits_only_passable_water_faces_and_preserves_material_mapping() {
        let materials = GameMaterials {
            materials: vec![
                GameMaterial { id: 11, name: r"materials\water".into(), flags: (1 << 7) | (1 << 9) },
                GameMaterial { id: 12, name: r"materials\flooring_tile".into(), flags: 1 << 9 },
                GameMaterial { id: 13, name: r"materials\water_radiation".into(), flags: 1 << 9 },
            ],
        };
        let surface = |face, material| CformSurface {
            face, material, sector: 0, suppress_shadows: false, suppress_wm: false,
        };
        let mut mesh = CformTrimesh {
            vertices: vec![[0., -1., 0.], [1., 0., 0.], [0., 0., 1.], [0., 0., 0.]],
            indices: vec![[0, 1, 2], [3, 1, 2], [2, 1, 0], [1, 3, 0]],
            surfaces: vec![surface(0, 12), surface(1, 11), surface(2, 13), surface(u32::MAX, 11)],
            ..Default::default()
        };
        let water_triangle = mesh.triangle(1);
        let water = mesh.split_passable_water(&materials);
        assert_eq!(water.triangle(0), water_triangle);
        assert_eq!(water.indices, [[0, 1, 2]]);
        assert_eq!(water.surfaces, [surface(1, 11)]);
        assert_eq!(mesh.indices, [[0, 1, 2], [2, 1, 0], [1, 3, 0]]);
        assert_eq!(mesh.surfaces, [surface(0, 12), surface(2, 13), surface(u32::MAX, 11)]);
    }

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

    // ---- plan 55 G2: table state, exact ids, diagnostics ----

    /// A parsed table with concrete-only names must never fall back to the
    /// geometric heuristic, even though its foliage list is empty.
    #[test]
    fn classify_empty_foliage_table_keeps_everything_solid() {
        let cf = test_cform();
        let gm = GameMaterials::parse(&gamemtl(&[
            (2, "materials\\wood", 0),
            (37, "materials\\concrete", 0),
            (39, "materials\\tree_trunk", 0),
            (95, "materials\\metal", 0),
        ]))
        .unwrap();
        let v = classify_cform(&cf, Some(&gm));
        assert!(!v.used_fallback);
        assert_eq!(v.source, ClassificationSource::TableNoFoliage);
        assert!(v.source.table_present() && !v.source.table_error());
        assert!(v.foliage_ids.is_empty());
        assert!(v.foliage_faces.is_empty());
        assert_eq!(v.solid_faces.len(), cf.faces.len());
        // Diagnostics: the 32 big vertical id-37 quads would pass the fallback
        // thresholds, yet they stay solid because the table says "concrete".
        let s37 = v.stats.iter().find(|s| s.material == 37).unwrap();
        assert_eq!((s37.faces, s37.solid, s37.foliage), (32, 32, 0));
        assert!(s37.area > 100.0, "area {}", s37.area);
        assert_eq!(s37.name.as_deref(), Some("materials\\concrete"));
        assert!(v.stats.iter().all(|s| s.solid + s.foliage == s.faces));
    }

    /// Foliage at another id: only the table's exact id is foliage.
    #[test]
    fn classify_table_foliage_at_other_id_only() {
        let cf = test_cform();
        let gm = GameMaterials::parse(&gamemtl(&[
            (2, "materials\\wood", 0),
            (39, "materials\\tree_trunk", 0),
            (50, "materials\\bush", 0),
        ]))
        .unwrap();
        let v = classify_cform(&cf, Some(&gm));
        assert_eq!(v.source, ClassificationSource::Table);
        assert_eq!(v.foliage_ids, vec![50]);
        assert!(v.foliage_faces.is_empty(), "no face uses id 50");
        assert_eq!(v.solid_faces.len(), cf.faces.len());
    }

    /// Table ids above the 14-bit cform range are never truncated into it.
    #[test]
    fn classify_out_of_range_table_id_is_not_truncated() {
        // Truncated to u16, 0x1_0025 would collide with bush id 37.
        let gm = GameMaterials::parse(&gamemtl(&[
            (0x1_0025, "materials\\bush", 0),
            (0x1_0000 + 95, "materials\\bush_sux", 0),
            (39, "materials\\tree_trunk", 0),
        ]))
        .unwrap();
        assert!(gm.foliage_ids().is_empty(), "ids above 0x3fff are not cform materials");
        assert!(gm.is_foliage(0x1_0025));
        let cf = test_cform();
        let v = classify_cform(&cf, Some(&gm));
        assert!(v.foliage_faces.is_empty());
        assert_eq!(v.solid_faces.len(), cf.faces.len());
    }

    /// A compound name containing a foliage word is not foliage.
    #[test]
    fn classify_substring_trap_name_is_not_foliage() {
        assert!(!is_foliage_material_name("materials\\bush_concrete"));
        assert!(!is_foliage_material_name("materials\\concrete_bush"));
        assert!(!is_foliage_material_name("materials\\leaf_metal"));
        assert!(is_foliage_material_name("materials\\bush"));
        assert!(is_foliage_material_name("materials/bush_sux"));
        let gm = GameMaterials::parse(&gamemtl(&[
            (37, "materials\\bush_concrete", 0),
            (95, "materials\\leaves_iron", 0),
        ]))
        .unwrap();
        assert!(gm.foliage_ids().is_empty());
        let cf = test_cform();
        let v = classify_cform(&cf, Some(&gm));
        assert_eq!(v.source, ClassificationSource::TableNoFoliage);
        assert!(v.foliage_faces.is_empty());
        assert_eq!(v.solid_faces.len(), cf.faces.len());
    }

    /// Material flags (damage / injure bits included) do not change the
    /// solid/foliage decision; only the exact id + name do.
    #[test]
    fn classify_damage_flags_do_not_change_the_class() {
        let gm = GameMaterials::parse(&gamemtl(&[
            (37, "materials\\bush", 0x2000_2c82),
            (2, "materials\\wood", 0x4000_201e),
            (39, "materials\\tree_trunk", 0x4000_2014),
            (95, "materials\\bush_sux", 0x2000_2c82),
        ]))
        .unwrap();
        let cf = test_cform();
        let v = classify_cform(&cf, Some(&gm));
        assert_eq!(v.foliage_ids, vec![37, 95]);
        assert_eq!(v.foliage_faces.len(), 40);
        assert_eq!(v.solid_faces.len(), cf.faces.len() - 40);
        // The trimesh surfaces keep the solid material ids.
        let mesh = build_cform_trimesh(&cf, &v.solid_faces);
        assert!(mesh.surfaces.iter().all(|s| s.material == 39 || s.material == 2));
    }

    /// `gamemtl.xr` present but unreadable: the fallback runs and the state is
    /// reported so the caller can warn.
    #[test]
    fn classify_table_error_uses_fallback_and_reports_it() {
        let cf = test_cform();
        let v = classify_cform_detailed(&cf, MaterialTable::Unreadable);
        assert!(v.used_fallback);
        assert_eq!(v.source, ClassificationSource::FallbackTableError);
        assert!(v.source.table_error() && !v.source.table_present());
        assert_eq!(v.foliage_ids, vec![37, 95]);
        assert_eq!(v.foliage_faces.len(), 40);
        // No table at all: the same ids, a different reported state.
        let v = classify_cform_detailed(&cf, MaterialTable::Absent);
        assert_eq!(v.source, ClassificationSource::FallbackNoTable);
        assert!(v.source.used_fallback() && !v.source.table_error());
        assert_eq!(v.foliage_ids, vec![37, 95]);
    }

    /// No table + small flat concrete geometry at the bush id: the heuristic
    /// must reject it.
    #[test]
    fn classify_fallback_rejects_concrete_geometry_at_bush_id() {
        let mut cf = test_cform();
        cf.faces.retain(|f| f.material != 37 && f.material != 95);
        let mut verts = cf.vertices.clone();
        for i in 0..20 {
            let x = 600.0 + i as f32;
            let base = verts.len() as u32;
            verts.push([x, 0.0, 0.0]);
            verts.push([x + 1.0, 0.0, 0.0]);
            verts.push([x, 0.0, 1.0]);
            cf.faces.push(face([base, base + 1, base + 2], 37));
        }
        cf.vertices = verts;
        let v = classify_cform_detailed(&cf, MaterialTable::Absent);
        assert_eq!(v.source, ClassificationSource::FallbackNoTable);
        assert!(v.foliage_ids.is_empty(), "flat 0.5 m^2 concrete quads are not bushes");
        assert!(v.foliage_faces.is_empty());
        assert_eq!(v.solid_faces.len(), cf.faces.len());
        let s = v.stats.iter().find(|s| s.material == 37).unwrap();
        assert_eq!((s.faces, s.solid, s.foliage), (20, 20, 0));
        assert!(s.vertical_frac < 0.1);
    }

    // ---- plan 55 G3: import diagnostics, surface mapping, duplicates ----

    /// Corrupt and degenerate faces are counted with sample indices, and every
    /// triangle keeps its source face / material / sector.
    #[test]
    fn trimesh_counts_rejects_and_keeps_surface_mapping() {
        let mut cf = test_cform();
        let n_before = cf.faces.len();
        let base = cf.vertices.len() as u32;
        cf.vertices.push([900.0, 0.0, 0.0]);
        cf.vertices.push([901.0, 0.0, 0.0]);
        cf.vertices.push([902.0, 0.0, 0.0]); // collinear
        cf.vertices.push([f32::NAN, 0.0, 0.0]);
        cf.faces.push(face([base, base + 1, base + 2], 2)); // collinear
        cf.faces.push(face([base, base, base + 1], 2)); // repeated vertex
        cf.faces.push(face([base, base + 1, base + 3], 2)); // NaN vertex
        cf.faces.push(face([base, base + 1, 99_999], 2)); // bad vertex index
        let all: Vec<u32> = (0..cf.faces.len() as u32).collect();
        let mut faces = all.clone();
        faces.push(999_999); // bad face index
        let mesh = build_cform_trimesh(&cf, &faces);
        assert_eq!(mesh.triangle_count(), n_before, "only the 4 corrupt faces are dropped");
        assert_eq!(mesh.rejected.degenerate, 1);
        assert_eq!(mesh.rejected.repeated_vertex, 1);
        assert_eq!(mesh.rejected.non_finite_vertex, 1);
        assert_eq!(mesh.rejected.bad_vertex_index, 1);
        assert_eq!(mesh.rejected.bad_face_index, 1);
        assert_eq!(mesh.rejected.total(), 5);
        assert!(!mesh.rejected.is_empty());
        let sample_faces: Vec<u32> = mesh.rejected.samples.iter().map(|s| s.face).collect();
        assert_eq!(
            sample_faces,
            vec![
                n_before as u32,
                n_before as u32 + 1,
                n_before as u32 + 2,
                n_before as u32 + 3,
                999_999
            ]
        );
        assert_eq!(mesh.rejected.samples[0].reason, FaceReject::Degenerate);
        assert_eq!(mesh.rejected.samples[1].reason, FaceReject::RepeatedVertex);
        assert_eq!(mesh.rejected.samples[2].reason, FaceReject::NonFiniteVertex);
        assert_eq!(mesh.rejected.samples[3].reason, FaceReject::BadVertexIndex);
        assert_eq!(mesh.rejected.samples[4].reason, FaceReject::BadFaceIndex);
        assert_eq!(FaceReject::Degenerate.as_str(), "degenerate (zero area)");
        // The plain wrapper keeps the (vertices, indices) shape.
        let (verts, tris) = build_solid_trimesh(&cf, &all);
        assert_eq!(tris.len(), n_before);
        assert_eq!(verts.len(), mesh.vertices.len());
        // Every output triangle maps back to its source face / material.
        assert_eq!(mesh.surfaces.len(), mesh.triangle_count());
        for (i, s) in mesh.surfaces.iter().enumerate() {
            let src = &cf.faces[s.face as usize];
            assert_eq!(s.material, src.material);
            assert_eq!(s.sector, src.sector);
            assert_eq!(s.suppress_shadows, src.suppress_shadows);
            assert_eq!(s.suppress_wm, src.suppress_wm);
            assert_eq!(mesh.material_of_triangle(i), Some(src.material));
            let tri = mesh.triangle(i).expect("triangle vertices");
            assert!(tri.iter().all(|p| p.iter().all(|v| v.is_finite())));
        }
        assert_eq!(mesh.surface_of_triangle(mesh.triangle_count()), None);
        let groups = mesh.triangles_by_material();
        assert_eq!(groups.iter().map(|(_, v)| v.len()).sum::<usize>(), n_before);
        assert!(groups.iter().any(|(m, _)| *m == 37));
        assert_eq!(CformSurface::of_face(&cf, 0).unwrap().material, cf.faces[0].material);
        assert!(CformSurface::of_face(&cf, 999_999).is_none());
    }

    /// Duplicate / reversed faces are counted, never deleted.
    #[test]
    fn duplicate_faces_are_counted_not_removed() {
        let mut cf = test_cform();
        let n = cf.faces.len();
        let f0 = cf.faces[0];
        cf.faces.push(face([f0.v[0], f0.v[1], f0.v[2]], f0.material)); // same winding
        cf.faces.push(face([f0.v[0], f0.v[2], f0.v[1]], f0.material)); // reversed
        cf.faces.push(face([f0.v[1], f0.v[2], f0.v[0]], f0.material)); // rotated copy
        let stats = duplicate_face_stats(&cf);
        assert_eq!(stats.duplicate_unordered, 3);
        assert_eq!(stats.same_winding, 2, "same + rotated copy");
        assert_eq!(stats.reversed, 1);
        assert_eq!(stats.samples, vec![n as u32, n as u32 + 1, n as u32 + 2]);
        // The mesh is untouched and every face is still built.
        assert_eq!(cf.faces.len(), n + 3);
        let all: Vec<u32> = (0..cf.faces.len() as u32).collect();
        let mesh = build_cform_trimesh(&cf, &all);
        assert_eq!(mesh.triangle_count(), cf.faces.len());
        assert!(mesh.rejected.is_empty());
    }

    #[test]
    fn degenerate_triangle_predicate_is_scale_aware() {
        // Collinear points -> degenerate.
        assert!(triangle_is_degenerate([0.0; 3], [1.0, 0.0, 0.0], [2.0, 0.0, 0.0]));
        // Coincident points -> degenerate.
        assert!(triangle_is_degenerate([1.0; 3], [1.0; 3], [2.0, 1.0, 1.0]));
        // Valid unit triangle -> not degenerate.
        assert!(!triangle_is_degenerate([0.0; 3], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]));
        // Thin but valid sliver (relative area ~1e-11, like labx8's thinnest
        // real triangle) stays valid.
        assert!(!triangle_is_degenerate(
            [0.0, 0.0, 0.0],
            [100.0, 0.0, 0.0],
            [0.0, 1.0e-9, 0.0]
        ));
        // Tiny valid triangle keeps the same relative rule.
        assert!(!triangle_is_degenerate(
            [0.0; 3],
            [1.0e-6, 0.0, 0.0],
            [0.0, 0.0, 1.0e-6]
        ));
        // Non-finite input is not reported as degenerate.
        assert!(!triangle_is_degenerate(
            [0.0; 3],
            [f32::NAN, 0.0, 0.0],
            [0.0, 0.0, 1.0]
        ));
    }

    /// Extreme finite foliage bounds must not overflow `as usize + 1`.
    #[test]
    fn foliage_field_extreme_finite_bounds_stay_bounded() {
        let huge = [[
            [-f32::MAX, 0.0, 0.0],
            [f32::MAX, 0.0, 0.0],
            [0.0, f32::MAX, 0.0],
        ]];
        let field = FoliageField::from_triangles(&huge, FOLIAGE_MARGIN);
        assert!(field.bytes() <= 8 * 1024 * 1024, "bytes = {}", field.bytes());
        assert!(!field.contains([0.0, 0.0, 0.0]));
        // Extreme finite coordinates far apart but within f32 range.
        let far = [
            [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
            [[1.0e30, 0.0, 0.0], [1.0e30, 0.0, 1.0], [1.0e30, 1.0, 0.0]],
        ];
        let field = FoliageField::from_triangles(&far, 0.45);
        assert!(field.bytes() <= 8 * 1024 * 1024);
        // A huge margin with extreme finite bounds: no grid, empty field.
        let empty = FoliageField::from_triangles(&huge, f32::MAX);
        assert!(empty.is_empty());
    }

}
