//! Sector / portal visibility graph and conservative portal culling (`R-1`).
//!
//! References (`xray-16/src`):
//!
//! * `Layers/xrRender/r__sector.h` — `level_sector_data_t` (`root_id`,
//!   `portals_id`) and `level_portal_data_t` (`sector_front`, `sector_back`,
//!   polygon of up to 6 vertices);
//! * `Layers/xrRender/r__sector.cpp` / `xrRender/xrRender_console.*` —
//!   `CPortalTraverser`: visibility starts in the camera sector and walks the
//!   portal graph, crossing a portal only when its polygon survives the
//!   current "window" frustum;
//! * `Layers/xrRender/FHierrarhyVisual.cpp` / `r2_loader.cpp` — sector roots
//!   and the `OGF_CHILDREN_L` visual assignment (resolved in [`crate::bounds`]).
//!
//! Design:
//!
//! * [`SectorGraph`] is built once from `&LevelFile` + `&LevelBounds`:
//!   sector adjacency (through portals), sector boxes, sector -> visuals and
//!   validation diagnostics (bad sector refs, degenerate portals, unlisted
//!   portals, connected components);
//! * [`SectorGraph::sector_at`] finds the sector containing a point (smallest
//!   valid sector box that contains it; `None` when outside every box);
//! * [`PortalCuller`] traverses the graph per camera with reusable scratch
//!   buffers (zero allocations after construction): the camera frustum is the
//!   initial convex beam; crossing a portal narrows the beam by the planes
//!   through the camera position and every portal polygon edge (the portal's
//!   convex cone); a candidate portal polygon is clipped against the beam
//!   (Sutherland–Hodgman) and its peer sector is visited only when a part of
//!   the polygon survives. Every ambiguous case (degenerate/non-planar/
//!   concave/near-plane-straddling portal, beam plane ambiguity, camera
//!   outside all sector boxes, polygon clip overflow) is resolved
//!   conservatively — the peer sector is kept visible and the beam is not
//!   narrowed;
//! * [`visible_visuals`] turns the visible sector set into a list of visual
//!   ids (optionally frustum-tested) that the app merges into draw ranges.
//!
//! Scope: sector/portal culling only (no LOD, no occlusion); visuals without
//! a sector are always kept (conservative).

use crate::bounds::{Frustum, LevelBounds};
use crate::level::LevelFile;

/// Maximum vertices of a clipped portal polygon (original <= 6, each plane
/// adds at most one; overflow resolves conservatively as "visible").
const MAX_POLY: usize = 48;
/// Geometric epsilon (metres / plane distances).
const EPS: f32 = 1e-5;

/// One portal edge of a sector: which portal leads to which peer sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectorPortal {
    /// Index into [`SectorGraph::portals`] / `LevelFile::portals`.
    pub portal: u32,
    /// Sector on the other side of the portal.
    pub peer: u32,
}

/// Validated, self-contained portal record with precomputed polygon data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PortalNode {
    /// Index into `LevelFile::portals`.
    pub portal: u32,
    /// `sector_front` (clamped index; see `sectors_ok`).
    pub sector_front: u32,
    /// `sector_back` (clamped index; see `sectors_ok`).
    pub sector_back: u32,
    /// Polygon vertices (only `vertex_count` valid).
    pub vertices: [[f32; 3]; 6],
    /// Valid vertex count (clamped to 6).
    pub vertex_count: u8,
    /// Polygon centre (mean of the valid vertices).
    pub center: [f32; 3],
    /// Bounding sphere radius around `center`.
    pub radius: f32,
    /// Unit polygon normal (Newell, direction arbitrary).
    pub normal: [f32; 3],
    /// Plane offset: `dot(normal, v) == plane_d` on the polygon plane.
    pub plane_d: f32,
    /// Polygon vertices lie on one plane (within tolerance).
    pub planar: bool,
    /// Polygon is convex (consistent edge turn).
    pub convex: bool,
    /// `>= 3` finite vertices, planar, convex, non-zero area/radius — usable
    /// for the portal cone clipping.
    pub geometry_ok: bool,
    /// `sector_front`/`sector_back` are in range and distinct.
    pub sectors_ok: bool,
}

/// One sector node of the portal graph.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SectorNode {
    /// Index into `LevelFile::sectors`.
    pub sector: u32,
    /// Portals of the sector (from `portal.sector_front`/`sector_back`).
    pub portals: Vec<SectorPortal>,
    /// Indices into `LevelBounds::visuals` (== `LevelFile::visuals` ids)
    /// assigned to this sector.
    pub visuals: Vec<u32>,
    /// Sector union AABB minimum (`LevelBounds::sectors`).
    pub min: [f32; 3],
    /// Sector union AABB maximum.
    pub max: [f32; 3],
    /// AABB centre.
    pub center: [f32; 3],
    /// AABB volume (`0.0` when `box_valid == false`).
    pub volume: f32,
    /// `LevelBounds::sectors[i].valid`.
    pub box_valid: bool,
}

/// Build / validation diagnostics of [`SectorGraph::build`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SectorGraphStats {
    /// `LevelFile::sectors.len()`.
    pub sectors: u32,
    /// `LevelFile::portals.len()`.
    pub portals: u32,
    /// Portals with usable planar convex polygon geometry.
    pub valid_portals: u32,
    /// Portals whose geometry is degenerate (too few/non-finite/non-planar/
    /// concave/zero area) — crossed conservatively.
    pub degenerate_portals: u32,
    /// Portals whose `sector_front`/`sector_back` are out of range or equal.
    pub bad_sector_portals: u32,
    /// `sector.portal_ids` entries pointing past `LevelFile::portals`.
    pub sector_portal_ids_out_of_range: u32,
    /// `sector.portal_ids` entries whose portal does not have that sector as
    /// `sector_front`/`sector_back`.
    pub sector_portal_ids_mismatch: u32,
    /// Portals with valid sector refs but not listed in either side's
    /// `portal_ids` (still used for adjacency).
    pub unlisted_portals: u32,
    /// Duplicate portal ids inside one `sector.portal_ids`.
    pub duplicate_portal_refs: u32,
    /// Connected components of the sector graph (through valid portals).
    pub components: u32,
    /// Sectors without a single portal edge.
    pub isolated_sectors: u32,
    /// Visuals without a sector (kept visible always).
    pub sectorless_visuals: u32,
}

/// Sector / portal graph of a level.
#[derive(Debug, Clone, Default)]
pub struct SectorGraph {
    /// One node per `LevelFile::sectors` entry (index == sector id).
    pub sectors: Vec<SectorNode>,
    /// One node per `LevelFile::portals` entry (index == portal id).
    pub portals: Vec<PortalNode>,
    /// Sector per visual id (`LevelBounds::visuals[i].sector`).
    pub visual_sector: Vec<Option<u32>>,
    /// Visual ids without a sector (kept visible conservatively).
    pub sectorless: Vec<u32>,
    /// Build diagnostics.
    pub stats: SectorGraphStats,
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn sub(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

/// Plane of a convex planar polygon (Newell normal around `center`),
/// planarity and convexity checks. Returns
/// `(normal, plane_d, planar, convex, geometry_ok)`.
fn analyze_polygon(
    verts: &[[f32; 3]],
    center: [f32; 3],
    radius: f32,
) -> ([f32; 3], f32, bool, bool, bool) {
    let n = verts.len();
    if n < 3 || !radius.is_finite() || radius <= EPS {
        return ([0.0; 3], 0.0, false, false, false);
    }
    let mut acc = [0.0f64; 3];
    for i in 0..n {
        let a = sub(verts[i], center);
        let b = sub(verts[(i + 1) % n], center);
        let x = (a[1] as f64) * (b[2] as f64) - (a[2] as f64) * (b[1] as f64);
        let y = (a[2] as f64) * (b[0] as f64) - (a[0] as f64) * (b[2] as f64);
        let z = (a[0] as f64) * (b[1] as f64) - (a[1] as f64) * (b[0] as f64);
        acc[0] += x;
        acc[1] += y;
        acc[2] += z;
    }
    let len = (acc[0] * acc[0] + acc[1] * acc[1] + acc[2] * acc[2]).sqrt();
    if !len.is_finite() || len < 1e-6 * (radius as f64) * (radius as f64) {
        return ([0.0; 3], 0.0, false, false, false);
    }
    let normal = [
        (acc[0] / len) as f32,
        (acc[1] / len) as f32,
        (acc[2] / len) as f32,
    ];
    let plane_d = dot(normal, center);
    let tol = (radius * 0.02).max(1e-3);
    for v in verts {
        if (dot(normal, *v) - plane_d).abs() > tol {
            return (normal, plane_d, false, false, false);
        }
    }
    let mut convex = true;
    let mut sign = 0.0f32;
    for i in 0..n {
        let a = verts[i];
        let b = verts[(i + 1) % n];
        let c = verts[(i + 2) % n];
        let t = dot(cross(sub(b, a), sub(c, b)), normal);
        if t.abs() > 1e-7 * radius.max(1.0) {
            if sign == 0.0 {
                sign = t.signum();
            } else if t.signum() != sign {
                convex = false;
                break;
            }
        }
    }
    (normal, plane_d, true, convex, convex)
}

impl SectorGraph {
    /// Builds the sector / portal graph from the parsed `level` file and its
    /// bounds bundle (`LevelBounds::compute` / `verify_with_vertices`).
    pub fn build(level: &LevelFile, bounds: &LevelBounds) -> Self {
        let _z = gwe_profiler::zone!("assets/sectors/build");
        let n = level.sectors.len();
        let mut stats = SectorGraphStats {
            sectors: n as u32,
            portals: level.portals.len() as u32,
            ..Default::default()
        };

        let mut sectors: Vec<SectorNode> = (0..n)
            .map(|i| {
                let mut node = SectorNode {
                    sector: i as u32,
                    ..Default::default()
                };
                if let Some(sb) = bounds.sectors.get(i) {
                    if sb.valid {
                        node.min = sb.min;
                        node.max = sb.max;
                        node.center = sb.center;
                        node.box_valid = true;
                        let dx = (sb.max[0] - sb.min[0]).max(0.0);
                        let dy = (sb.max[1] - sb.min[1]).max(0.0);
                        let dz = (sb.max[2] - sb.min[2]).max(0.0);
                        node.volume = dx * dy * dz;
                    }
                }
                node
            })
            .collect();

        let mut portals = Vec::with_capacity(level.portals.len());
        for (pi, p) in level.portals.iter().enumerate() {
            let front = p.sector_front as u32;
            let back = p.sector_back as u32;
            let sectors_ok = (front as usize) < n && (back as usize) < n && front != back;
            if !sectors_ok {
                stats.bad_sector_portals += 1;
            }
            let vc = (p.vertex_count as usize).min(6);
            let finite = p.vertices[..vc]
                .iter()
                .all(|v| v.iter().all(|c| c.is_finite()));
            let (normal, plane_d, planar, convex, geometry_ok) = if finite {
                analyze_polygon(&p.vertices[..vc], p.center, p.radius)
            } else {
                ([0.0; 3], 0.0, false, false, false)
            };
            if geometry_ok {
                stats.valid_portals += 1;
            } else {
                stats.degenerate_portals += 1;
            }
            if sectors_ok {
                sectors[front as usize].portals.push(SectorPortal {
                    portal: pi as u32,
                    peer: back,
                });
                sectors[back as usize].portals.push(SectorPortal {
                    portal: pi as u32,
                    peer: front,
                });
            }
            portals.push(PortalNode {
                portal: pi as u32,
                sector_front: front,
                sector_back: back,
                vertices: p.vertices,
                vertex_count: p.vertex_count.min(6),
                center: p.center,
                radius: p.radius,
                normal,
                plane_d,
                planar,
                convex,
                geometry_ok,
                sectors_ok,
            });
        }

        // Diagnostics against `sector.portal_ids`.
        let mut listed = vec![false; level.portals.len()];
        for (si, s) in level.sectors.iter().enumerate() {
            for (a, &pid) in s.portal_ids.iter().enumerate() {
                let pi = pid as usize;
                if pi >= level.portals.len() {
                    stats.sector_portal_ids_out_of_range += 1;
                    continue;
                }
                if s.portal_ids[..a].contains(&pid) {
                    stats.duplicate_portal_refs += 1;
                    continue;
                }
                listed[pi] = true;
                let p = &level.portals[pi];
                if p.sector_front as usize != si && p.sector_back as usize != si {
                    stats.sector_portal_ids_mismatch += 1;
                }
            }
        }
        for (pi, &l) in listed.iter().enumerate() {
            let p = &level.portals[pi];
            let ok = (p.sector_front as usize) < n
                && (p.sector_back as usize) < n
                && p.sector_front != p.sector_back;
            if !l && ok {
                stats.unlisted_portals += 1;
            }
        }

        // Visuals per sector.
        let mut visual_sector = vec![None; bounds.visuals.len()];
        let mut sectorless = Vec::new();
        for b in &bounds.visuals {
            let vi = b.visual as usize;
            let sector = b.sector.filter(|&s| (s as usize) < n);
            if vi < visual_sector.len() {
                visual_sector[vi] = sector;
            }
            match sector {
                Some(s) => sectors[s as usize].visuals.push(b.visual),
                None => sectorless.push(b.visual),
            }
        }
        stats.sectorless_visuals = sectorless.len() as u32;

        // Connected components and isolated sectors.
        let mut comp = vec![u32::MAX; n];
        let mut components = 0u32;
        let mut stack: Vec<u32> = Vec::new();
        for s in 0..n {
            if comp[s] != u32::MAX {
                continue;
            }
            let id = components;
            components += 1;
            comp[s] = id;
            stack.push(s as u32);
            while let Some(u) = stack.pop() {
                for sp in &sectors[u as usize].portals {
                    let v = sp.peer as usize;
                    if v < n && comp[v] == u32::MAX {
                        comp[v] = id;
                        stack.push(v as u32);
                    }
                }
            }
        }
        stats.components = components;
        stats.isolated_sectors = sectors.iter().filter(|s| s.portals.is_empty()).count() as u32;

        Self {
            sectors,
            portals,
            visual_sector,
            sectorless,
            stats,
        }
    }

    /// Sector containing `point`: the smallest valid sector AABB that
    /// contains the point (rooms win over the huge "outdoor" sector box;
    /// ties broken by the lower sector id). `None` when the point is outside
    /// every sector box — the caller must fall back to "all sectors visible".
    pub fn sector_at(&self, point: [f32; 3]) -> Option<u32> {
        if !point.iter().all(|c| c.is_finite()) {
            return None;
        }
        let mut best: Option<(f32, u32)> = None;
        for s in &self.sectors {
            if !s.box_valid {
                continue;
            }
            if point[0] < s.min[0]
                || point[0] > s.max[0]
                || point[1] < s.min[1]
                || point[1] > s.max[1]
                || point[2] < s.min[2]
                || point[2] > s.max[2]
            {
                continue;
            }
            let better = match best {
                None => true,
                Some((bv, bid)) => s.volume < bv || (s.volume == bv && s.sector < bid),
            };
            if better {
                best = Some((s.volume, s.sector));
            }
        }
        best.map(|(_, s)| s)
    }
}

/// Camera parameters for portal culling (matches `gwe-render::Camera` /
/// `Frustum::from_camera`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PortalCamera {
    /// Eye position (world space).
    pub position: [f32; 3],
    /// Look direction.
    pub forward: [f32; 3],
    /// Up vector.
    pub up: [f32; 3],
    /// Vertical field of view (degrees).
    pub fov_y_deg: f32,
    /// Viewport aspect (`width / height`).
    pub aspect: f32,
    /// Near plane (metres).
    pub near: f32,
    /// Far plane (metres).
    pub far: f32,
}

/// Counters of one [`PortalCuller::visible_sectors`] query.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PortalCullStats {
    /// `SectorGraph::sectors.len()`.
    pub sectors_total: u32,
    /// Sectors in the visible set.
    pub sectors_visible: u32,
    /// `SectorGraph::portals.len()`.
    pub portals_total: u32,
    /// Portal edges tested against the beam / frustum.
    pub portals_tested: u32,
    /// Portal edges that opened their peer sector.
    pub portals_visible: u32,
    /// Portal edges fully outside the beam / frustum.
    pub portals_culled: u32,
    /// Portal edges with degenerate geometry (crossed conservatively).
    pub portals_degenerate: u32,
    /// Portal edges skipped (peer already visible, bad sector refs).
    pub portals_skipped: u32,
    /// Portal polygon clips performed.
    pub portal_clips: u32,
    /// Plane-vs-polygon evaluations (`clip` input planes).
    pub plane_tests: u32,
    /// Deepest sector chain visited.
    pub max_depth: u32,
    /// Maximum beam plane count reached.
    pub max_planes: u32,
    /// Sector the traversal started in (camera sector).
    pub start_sector: Option<u32>,
    /// `true` when the camera is outside every sector box and all sectors
    /// were returned conservatively.
    pub fallback_all: bool,
}

/// One visited sector state of the traversal: the sector and the frame with
/// the portal cone planes that narrow the beam for it.
#[derive(Debug, Clone, Copy)]
struct StackState {
    sector: u32,
    frame: u32,
    depth: u32,
}

/// Cone planes of one crossed portal (up to 6), linked to the parent frame.
/// Fixed size: no allocation per traversal step.
#[derive(Debug, Clone, Copy)]
struct Frame {
    parent: u32,
    count: u8,
    planes: [[f32; 4]; 6],
}

const NO_FRAME: u32 = u32::MAX;

/// Portal graph traversal with reusable scratch buffers.
///
/// `new` reserves every buffer for the whole graph, so `visible_sectors`
/// never allocates: `frames` / `stack` / `visible` hold at most one entry per
/// sector and `planes` holds the frustum + at most 6 cone planes per sector
/// along a chain.
pub struct PortalCuller<'g> {
    graph: &'g SectorGraph,
    visited: Vec<u32>,
    generation: u32,
    stack: Vec<StackState>,
    frames: Vec<Frame>,
    planes: Vec<[f32; 4]>,
    visible: Vec<u32>,
    stats: PortalCullStats,
}

fn plane_dist(p: &[f32; 4], v: [f32; 3]) -> f32 {
    p[0] * v[0] + p[1] * v[1] + p[2] * v[2] + p[3]
}

enum ClipOutcome {
    Empty,
    Poly,
    Overflow,
}

/// Sutherland–Hodgman clip of a 3D convex polygon against half-spaces
/// (`dot(n, x) + d >= 0` inside). Fixed-size buffers, no allocation.
fn clip_by_planes(
    mut verts: [[f32; 3]; MAX_POLY],
    mut count: usize,
    planes: &[[f32; 4]],
) -> ClipOutcome {
    let mut buf = [[0.0f32; 3]; MAX_POLY];
    for p in planes {
        if count == 0 {
            return ClipOutcome::Empty;
        }
        let mut out = 0usize;
        let mut prev = verts[count - 1];
        let mut prev_d = plane_dist(p, prev);
        for &cur in verts.iter().take(count) {
            let cur_d = plane_dist(p, cur);
            let prev_in = prev_d >= 0.0;
            let cur_in = cur_d >= 0.0;
            if cur_in != prev_in {
                let den = prev_d - cur_d;
                if den != 0.0 {
                    let t = prev_d / den;
                    if out >= MAX_POLY {
                        return ClipOutcome::Overflow;
                    }
                    buf[out] = [
                        prev[0] + (cur[0] - prev[0]) * t,
                        prev[1] + (cur[1] - prev[1]) * t,
                        prev[2] + (cur[2] - prev[2]) * t,
                    ];
                    out += 1;
                }
            }
            if cur_in {
                if out >= MAX_POLY {
                    return ClipOutcome::Overflow;
                }
                buf[out] = cur;
                out += 1;
            }
            prev = cur;
            prev_d = cur_d;
        }
        count = out;
        verts[..count].copy_from_slice(&buf[..count]);
    }
    if count == 0 {
        ClipOutcome::Empty
    } else {
        ClipOutcome::Poly
    }
}

/// True when the portal polygon is completely outside the beam planes.
/// Degenerate portals and clip overflow are never culled (conservative).
fn portal_outside(portal: &PortalNode, planes: &[[f32; 4]], st: &mut PortalCullStats) -> bool {
    if !portal.geometry_ok {
        // Degenerate geometry (too few vertices, non-finite, non-planar or
        // concave): cannot bound the opening, keep the peer visible.
        st.portals_degenerate += 1;
        return false;
    }
    let mut verts = [[0.0f32; 3]; MAX_POLY];
    let n = (portal.vertex_count as usize).min(6);
    verts[..n].copy_from_slice(&portal.vertices[..n]);
    st.portal_clips += 1;
    st.plane_tests += planes.len() as u32;
    match clip_by_planes(verts, n, planes) {
        ClipOutcome::Empty => true,
        ClipOutcome::Poly => false,
        // Too many vertices after clipping: stay conservative.
        ClipOutcome::Overflow => false,
    }
}

/// Cone planes of `portal` as seen from `eye`: one plane through `eye` and
/// every polygon edge, interior side toward the portal centre. Returns
/// `None` on any ambiguity (non-convex, degenerate, eye near the portal
/// plane or an edge plane) — the caller keeps the beam unchanged.
fn portal_cone(portal: &PortalNode, eye: [f32; 3]) -> Option<Frame> {
    let vc = (portal.vertex_count as usize).min(6);
    if !portal.geometry_ok || !portal.convex || vc < 3 {
        return None;
    }
    // Eye too close to the portal plane: the angular cone is degenerate.
    if (dot(portal.normal, eye) - portal.plane_d).abs() < 1e-3 * portal.radius.max(0.05) {
        return None;
    }
    let mut frame = Frame {
        parent: NO_FRAME,
        count: 0,
        planes: [[0.0; 4]; 6],
    };
    for i in 0..vc {
        let a = portal.vertices[i];
        let b = portal.vertices[(i + 1) % vc];
        let n = cross(sub(a, eye), sub(b, eye));
        let len = dot(n, n).sqrt();
        if !(len > 1e-9) {
            // Edge collinear with the eye: no constraint from it.
            continue;
        }
        let mut nn = [n[0] / len, n[1] / len, n[2] / len];
        let s = dot(nn, sub(portal.center, eye));
        if s.abs() < 1e-4 * portal.radius.max(0.05) {
            return None;
        }
        if s < 0.0 {
            nn = [-nn[0], -nn[1], -nn[2]];
        }
        let d = -dot(nn, eye);
        let k = frame.count as usize;
        if k >= 6 {
            return None;
        }
        frame.planes[k] = [nn[0], nn[1], nn[2], d];
        frame.count += 1;
    }
    if frame.count == 0 {
        None
    } else {
        Some(frame)
    }
}

impl<'g> PortalCuller<'g> {
    /// Allocates the scratch buffers for `graph` (sized for the worst case,
    /// so the per-camera query never reallocates).
    pub fn new(graph: &'g SectorGraph) -> Self {
        let n = graph.sectors.len();
        Self {
            graph,
            visited: vec![0; n],
            generation: 0,
            stack: Vec::with_capacity(n.max(1)),
            frames: Vec::with_capacity(n.max(1)),
            planes: Vec::with_capacity(6 + 6 * n),
            visible: Vec::with_capacity(n),
            stats: PortalCullStats::default(),
        }
    }

    /// Stats of the last [`Self::visible_sectors`] call.
    pub fn stats(&self) -> PortalCullStats {
        self.stats
    }

    /// Visible sector ids for `camera` (sorted ascending). The returned slice
    /// lives in the culler's scratch buffer until the next query.
    pub fn visible_sectors(&mut self, camera: &PortalCamera) -> &[u32] {
        let _z = gwe_profiler::zone!("assets/cull/portals");
        let graph = self.graph;
        let n = graph.sectors.len();
        self.visible.clear();
        self.stack.clear();
        self.frames.clear();
        let mut st = PortalCullStats {
            sectors_total: n as u32,
            portals_total: graph.portals.len() as u32,
            ..Default::default()
        };
        if n == 0 {
            self.stats = st;
            return &self.visible;
        }
        self.generation = self.generation.wrapping_add(1);
        if self.generation == 0 {
            self.visited.fill(0);
            self.generation = 1;
        }
        let gen = self.generation;

        let frustum = Frustum::from_camera(
            camera.position,
            camera.forward,
            camera.up,
            camera.fov_y_deg,
            camera.aspect,
            camera.near,
            camera.far,
        );

        let Some(start) = graph.sector_at(camera.position) else {
            // Outside every sector box: conservative fallback, no culling.
            st.fallback_all = true;
            self.visible.extend(0..n as u32);
            st.sectors_visible = n as u32;
            self.stats = st;
            return &self.visible;
        };
        st.start_sector = Some(start);

        // Root frame: the camera frustum planes only (no portal cones yet).
        self.frames.push(Frame {
            parent: NO_FRAME,
            count: 6,
            planes: frustum.planes,
        });
        let root_frame = 0u32;

        self.visited[start as usize] = gen;
        self.visible.push(start);
        self.stack.push(StackState {
            sector: start,
            frame: root_frame,
            depth: 0,
        });

        while let Some(state) = self.stack.pop() {
            if state.depth > st.max_depth {
                st.max_depth = state.depth;
            }
            // Rebuild the beam planes of this state: frustum + cone planes of
            // every frame along the chain (order does not matter for clipping).
            self.planes.clear();
            let mut fi = state.frame;
            while fi != NO_FRAME {
                let Some(fr) = self.frames.get(fi as usize).copied() else {
                    break;
                };
                self.planes.extend_from_slice(&fr.planes[..fr.count as usize]);
                fi = fr.parent;
            }
            let plane_len = self.planes.len();
            if plane_len as u32 > st.max_planes {
                st.max_planes = plane_len as u32;
            }
            let Some(sector) = graph.sectors.get(state.sector as usize) else {
                continue;
            };
            for sp in &sector.portals {
                let peer = sp.peer;
                if peer as usize >= n {
                    st.portals_skipped += 1;
                    continue;
                }
                if self.visited[peer as usize] == gen {
                    st.portals_skipped += 1;
                    continue;
                }
                let Some(portal) = graph.portals.get(sp.portal as usize) else {
                    st.portals_skipped += 1;
                    continue;
                };
                st.portals_tested += 1;
                if portal_outside(portal, &self.planes[..plane_len], &mut st) {
                    st.portals_culled += 1;
                    continue;
                }
                // Peer is visible through this portal.
                self.visited[peer as usize] = gen;
                self.visible.push(peer);
                st.portals_visible += 1;
                if state.depth + 1 >= n as u32 {
                    continue;
                }
                // Narrow the beam only when the portal is well formed and
                // completely in front of the near plane.
                let in_front = (0..(portal.vertex_count as usize).min(6))
                    .all(|i| plane_dist(&frustum.planes[4], portal.vertices[i]) >= 0.0);
                let child_frame = if in_front && self.frames.len() < self.frames.capacity() {
                    match portal_cone(portal, camera.position) {
                        Some(mut fr) => {
                            fr.parent = state.frame;
                            let idx = self.frames.len() as u32;
                            if (plane_len + fr.count as usize) as u32 > st.max_planes {
                                st.max_planes = (plane_len + fr.count as usize) as u32;
                            }
                            self.frames.push(fr);
                            idx
                        }
                        // Ambiguous cone: keep the parent beam (conservative).
                        None => state.frame,
                    }
                } else {
                    state.frame
                };
                self.stack.push(StackState {
                    sector: peer,
                    frame: child_frame,
                    depth: state.depth + 1,
                });
            }
        }

        self.visible.sort_unstable();
        st.sectors_visible = self.visible.len() as u32;
        self.stats = st;
        &self.visible
    }
}

/// Result of [`visible_visuals`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VisibleVisualStats {
    /// Sector nodes visited by the filter.
    pub sectors: u32,
    /// Visuals written to `out`.
    pub visible: u32,
    /// Triangles of the written visuals.
    pub triangles: u64,
    /// Visuals of the selected sectors rejected by the frustum.
    pub frustum_culled: u32,
    /// Sectorless visuals kept (conservative).
    pub sectorless: u32,
    /// Visuals skipped because `index_count < 3` (draw nothing).
    pub empty: u32,
    /// Visuals without usable bounds (kept when geometry exists).
    pub unbounded: u32,
}

/// Collects the visual ids of the given `sectors` (plus every sectorless
/// visual, conservative) into `out`, optionally frustum-culled.
///
/// `out` is cleared first; pass a reused `Vec` for zero allocations. The
/// result is sorted ascending by visual id. Semantics match
/// [`crate::bounds::cull_visuals`]: `index_count < 3` is skipped as empty,
/// visuals without usable bounds are kept visible. `sectors` must not repeat
/// a sector id non-consecutively (the output of [`PortalCuller`] is sorted
/// and unique).
pub fn visible_visuals(
    graph: &SectorGraph,
    bounds: &LevelBounds,
    sectors: &[u32],
    frustum: Option<&Frustum>,
    out: &mut Vec<u32>,
) -> VisibleVisualStats {
    out.clear();
    let mut st = VisibleVisualStats::default();
    let mut prev_sector = u32::MAX;
    let push = |v: u32, out: &mut Vec<u32>, st: &mut VisibleVisualStats| {
        let Some(b) = bounds.visuals.get(v as usize) else {
            return;
        };
        if b.index_count < 3 {
            st.empty += 1;
            return;
        }
        if let Some(f) = frustum {
            if b.is_valid() {
                if !f.intersects_aabb(b.min, b.max) {
                    st.frustum_culled += 1;
                    return;
                }
            } else {
                st.unbounded += 1;
            }
        }
        st.visible += 1;
        st.triangles += b.triangles() as u64;
        out.push(v);
    };
    for &s in sectors {
        if prev_sector != u32::MAX && s == prev_sector {
            continue;
        }
        prev_sector = s;
        let Some(node) = graph.sectors.get(s as usize) else {
            continue;
        };
        st.sectors += 1;
        for &v in &node.visuals {
            push(v, out, &mut st);
        }
    }
    for &v in &graph.sectorless {
        st.sectorless += 1;
        push(v, out, &mut st);
    }
    out.sort_unstable();
    out.dedup();
    st
}
