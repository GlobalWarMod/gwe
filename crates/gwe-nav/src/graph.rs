//! `level.ai` graph reader (full vertex array, not just the header) plus the
//! spatial grid used by nearest-node queries.
//!
//! The layout follows X-Ray: `xray-16/src/Common/LevelStructure.hpp`
//! (`hdrNODES8`, `NodePosition4`/`NodePosition12`, `NodeCover5`,
//! `NodeCompressed7/10/11/12/13`), `xray-16/src/xrAICore/Navigation/level_graph_manager.h`
//! (which node struct belongs to which `xrAI_Versions` value) and
//! `level_graph.cpp` (`CLevelGraph::Initialize`, `unpack_xz`, `vertex_position`).
//!
//! A `level.ai` file is a plain `hdrNODES8` header followed by the vertex
//! array; there are no chunks and no per-node access masks in the file (X-Ray
//! keeps its `CLevelGraph::m_access_mask` at runtime, see
//! [`crate::PathLimits`] / `blocked` parameters of the search entry points).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use crate::components::{
    strong_components, strong_components_no_steep, weak_components, ComponentIndex,
    MaskFailureCache, MaskFailureEntry, ProfileCache, ProfileKey,
};
use crate::error::NavError;
use crate::filter::{LinkInfo, NodeFilter, PreparedSteep, SteepStats, SteepThreshold};
use crate::search::PathOptions;

/// Node id inside a [`NavGraph`] — the index of the vertex in `level.ai`, the
/// same numbering X-Ray uses for `CLevelGraph` and `level.game`/patrol data.
pub type NodeId = u32;

/// Sentinel for "no node" (missing link, invalid id).
pub const INVALID_NODE: NodeId = u32::MAX;

/// Maximum number of outgoing links of one vertex (`NodeCompressed::link(0..4)`).
pub const MAX_LINKS: usize = 4;

/// Size of `hdrNODES8`: `u32 version, u32 count, f32 size, f32 size_y,
/// Fbox aabb (6 * f32), xrGUID guid (16 bytes)`.
pub const HEADER_SIZE: usize = 56;

/// `EPS_L` (`xrCore/math_constants.h`), used by the X-Ray AABB-to-grid rounding.
const EPS_L: f32 = 1e-3;

/// Sanity cap for the vertex count of a single graph (corrupt headers).
const MAX_NODES: u32 = 16_777_216;

/// Sanity cap for the number of spatial grid cells.
const MAX_GRID_CELLS: usize = 4_000_000;

/// Target average number of nodes per spatial grid cell.
const GRID_NODES_PER_CELL: f32 = 4.0;

/// The `hdrNODES8` header of a `level.ai` file.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NavHeader {
    /// `xrAI_Versions` value (8 = SoC, 9 = priquel, 10 = CS/CoP, 11/12/13 = extended).
    pub version: u32,
    /// Number of vertices that follow the header.
    pub vertex_count: u32,
    /// Grid cell size of the AI graph, metres (`hdrNODES::size`).
    pub cell_size: f32,
    /// Vertical span encoded by the 16-bit y coordinate (`hdrNODES::size_y`).
    pub cell_size_y: f32,
    /// Level AABB minimum (the origin the packed cell coordinates are relative to).
    pub aabb_min: [f32; 3],
    /// Level AABB maximum.
    pub aabb_max: [f32; 3],
    /// `xrGUID` of the level (16 raw bytes).
    pub guid: [u8; 16],
}

impl NavHeader {
    /// Reads `hdrNODES8` from the start of `bytes`.
    pub fn parse(bytes: &[u8]) -> Result<NavHeader, NavError> {
        if bytes.len() < HEADER_SIZE {
            return Err(NavError::TooShort {
                needed: HEADER_SIZE,
                got: bytes.len(),
            });
        }
        let f = |off: usize| -> f32 { f32::from_le_bytes(bytes[off..off + 4].try_into().unwrap()) };
        let mut guid = [0u8; 16];
        guid.copy_from_slice(&bytes[40..56]);
        Ok(NavHeader {
            version: rd_u32(bytes, 0),
            vertex_count: rd_u32(bytes, 4),
            cell_size: f(8),
            cell_size_y: f(12),
            aabb_min: [f(16), f(20), f(24)],
            aabb_max: [f(28), f(32), f(36)],
            guid,
        })
    }

    /// Byte size of one vertex record for this header version (`None` = layout
    /// is not supported by [`NavGraph::parse_level_ai`]).
    pub fn node_size(&self) -> Option<usize> {
        Layout::from_version(self.version).map(|l| l.node_size())
    }
}

/// `Cover` nibbles of one vertex (`NodeCover5`: four 4-bit cover heights).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NodeCover {
    /// `high` cover heights, 0..15 each.
    pub high: [u8; 4],
    /// `low` cover heights, 0..15 each.
    pub low: [u8; 4],
}

/// Aggregate numbers of a parsed graph (diagnostics; see [`NavGraph::stats`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NavGraphStats {
    /// Number of vertices.
    pub nodes: usize,
    /// Links that point to a real vertex.
    pub links_valid: usize,
    /// Link slots that were dropped: the empty-slot sentinel of the format,
    /// lost references past the vertex array (`links_broken`), self-links and
    /// duplicate slots. `links_valid + links_empty == 4 * nodes`.
    pub links_empty: usize,
    /// Slots that held a link id other than the empty-slot sentinel which
    /// pointed past the vertex array: a lost reference in a corrupt or
    /// mismatched file (a subset of `links_empty`). The sentinel itself is a
    /// normal empty slot and is not counted here.
    pub links_broken: usize,
    /// Vertices without a single outgoing link.
    pub isolated_nodes: usize,
    /// Largest out-degree of any vertex (0..=4).
    pub max_degree: u8,
}

/// Geometry of the spatial grid that backs [`NavGraph::nearest_node`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridInfo {
    /// Grid cell edge in metres (xz plane only).
    pub cell_size: f32,
    /// World xz of the grid origin (minimum node x/z).
    pub origin: [f32; 2],
    /// Number of cells along x.
    pub cells_x: u32,
    /// Number of cells along z.
    pub cells_z: u32,
}

impl GridInfo {
    /// Total number of grid cells.
    pub fn cell_count(&self) -> usize {
        self.cells_x as usize * self.cells_z as usize
    }

    /// World xz box covered by the grid cells: `[[x0, z0], [x1, z1]]`.
    ///
    /// Every node of the graph lies inside this box (the origin is the
    /// minimum node x/z and the cell count rounds the span up).
    pub fn xz_bounds(&self) -> [[f32; 2]; 2] {
        let x1 = self.origin[0] + self.cells_x as f32 * self.cell_size;
        let z1 = self.origin[1] + self.cells_z as f32 * self.cell_size;
        [[self.origin[0], self.origin[1]], [x1, z1]]
    }
}

/// Work counters of one nearest-node query, see
/// [`NavGraph::nearest_node_with_stats`] and
/// [`NavGraph::nearest_node_filtered_with_stats`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NearestStats {
    /// Existing grid cells visited by the ring walk.
    pub cells_scanned: usize,
    /// Node positions whose distance to the query point was evaluated.
    pub nodes_checked: usize,
    /// Grid rings (Chebyshev cell layers around the query cell) visited.
    pub rings: u32,
}

/// A single node description for [`NavGraph::from_nodes`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeDef {
    /// World position in metres.
    pub position: [f32; 3],
    /// Outgoing links (node ids); `INVALID_NODE` / out-of-range entries are ignored.
    pub links: [NodeId; MAX_LINKS],
}

/// One vertex of the AI graph.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Node {
    pub(crate) pos: [f32; 3],
    /// Valid links packed to the front; `links[degree..]` are `INVALID_NODE`.
    pub(crate) links: [NodeId; MAX_LINKS],
    pub(crate) cover_high: u16,
    pub(crate) cover_low: u16,
    pub(crate) plane: u16,
    pub(crate) degree: u8,
    /// Bit `i` is set when the link in slot `i` is steep under
    /// [`SteepThreshold::DEFAULT`]; computed once at graph construction.
    pub(crate) steep_mask: u8,
}

/// Link packing of the node records we understand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// `NodeCompressed7` (versions 8/9): 21 bytes, 23-bit links, one cover.
    V7,
    /// `NodeCompressed10` (version 10, GW ships this): 23 bytes, 23-bit links.
    V10,
    /// `NodeCompressed11` (version 11): 24 bytes, 25-bit links.
    V11,
    /// `NodeCompressed12` (version 12): 25 bytes, 25-bit links, 4-byte xz.
    V12,
    /// `NodeCompressed13` (version 13): 25 bytes, 26-bit links, 4-byte xz.
    V13,
}

impl Layout {
    fn from_version(version: u32) -> Option<Layout> {
        match version {
            8 | 9 => Some(Layout::V7),
            10 => Some(Layout::V10),
            11 => Some(Layout::V11),
            12 => Some(Layout::V12),
            13 => Some(Layout::V13),
            _ => None,
        }
    }

    fn node_size(self) -> usize {
        match self {
            Layout::V7 => 21,
            Layout::V10 => 23,
            Layout::V11 => 24,
            Layout::V12 | Layout::V13 => 25,
        }
    }

    fn link_bits(self) -> u32 {
        match self {
            Layout::V7 | Layout::V10 => 23,
            Layout::V11 | Layout::V12 => 25,
            Layout::V13 => 26,
        }
    }

    /// Mask of an unset link (`LINK_MASK`, all bits set).
    fn link_mask(self) -> u32 {
        (1u32 << self.link_bits()) - 1
    }

    /// Largest vertex count this layout can address.
    ///
    /// Link ids are [`Layout::link_bits`] wide and the all-ones value is the
    /// empty-slot sentinel, so the largest usable node id is
    /// `(1 << link_bits) - 2` and a graph may hold at most
    /// `(1 << link_bits) - 1` vertices: 8 388 607 for the 23-bit layouts
    /// (versions 8..=10) and 33 554 431 / 67 108 863 for the 25/26-bit ones.
    /// A larger count would make the highest node ids indistinguishable from
    /// the sentinel.
    fn max_nodes(self) -> u32 {
        (1u32 << self.link_bits()) - 1
    }

    /// Decodes the four link ids exactly like `NodeCompressed::link(i)`.
    fn decode_links(self, raw: &[u8]) -> [u32; 4] {
        let m = self.link_mask();
        match self {
            Layout::V7 | Layout::V10 => [
                rd_u32(raw, 0) & m,
                (rd_u32(raw, 2) >> 7) & m,
                (rd_u32(raw, 5) >> 6) & m,
                (rd_u32(raw, 8) >> 5) & m,
            ],
            Layout::V11 | Layout::V12 => [
                rd_u32(raw, 0) & m,
                (rd_u32(raw, 3) >> 1) & m,
                (rd_u32(raw, 6) >> 2) & m,
                (rd_u32(raw, 9) >> 3) & m,
            ],
            Layout::V13 => [
                rd_u32(raw, 0) & m,
                (rd_u32(raw, 3) >> 2) & m,
                (rd_u32(raw, 6) >> 4) & m,
                (rd_u32(raw, 9) >> 6) & m,
            ],
        }
    }

    /// Decodes `(cover_high, cover_low, plane, packed xz, packed y)`.
    fn decode_tail(self, raw: &[u8]) -> (u16, u16, u16, u32, u16) {
        let (high, low, plane, pos) = match self {
            Layout::V7 => {
                let cover = rd_u16(raw, 12);
                (cover, cover, rd_u16(raw, 14), 16usize)
            }
            Layout::V10 => (rd_u16(raw, 12), rd_u16(raw, 14), rd_u16(raw, 16), 18),
            Layout::V11 => (rd_u16(raw, 13), rd_u16(raw, 15), rd_u16(raw, 17), 19),
            Layout::V12 | Layout::V13 => (rd_u16(raw, 13), rd_u16(raw, 15), rd_u16(raw, 17), 19),
        };
        let (xz, y) = match self {
            // `NodePosition4`: xz in 3 bytes, y in the two bytes that follow.
            Layout::V7 | Layout::V10 | Layout::V11 => (rd_u24(raw, pos), rd_u16(raw, pos + 3)),
            // `NodePosition12`: xz in 4 bytes, y in the two bytes that follow.
            Layout::V12 | Layout::V13 => (rd_u32(raw, pos), rd_u16(raw, pos + 4)),
        };
        (high, low, plane, xz, y)
    }
}

/// Sparse spatial index over the node positions (xz plane).
#[derive(Debug, Default)]
struct GridIndex {
    /// CSR offsets, `cell_count + 1` entries.
    cell_start: Vec<u32>,
    /// Node ids grouped by cell, ascending id inside a cell.
    entries: Vec<u32>,
}

/// Navigation graph read from a `level.ai` file.
///
/// Node ids are file indices (X-Ray compatible). Positions are absolute world
/// coordinates in metres, decoded on parse (`unpack_xz` / `vertex_position`).
/// The spatial grid for [`NavGraph::nearest_node`] is built at parse time by
/// [`NavGraph::parse_level_ai`] or lazily by [`NavGraph::parse_level_ai_lazy`]
/// / [`NavGraph::ensure_grid`].
#[derive(Debug)]
pub struct NavGraph {
    header: NavHeader,
    /// `m_row_length` of X-Ray (cells per packed row).
    row_length: u32,
    /// `m_column_length` of X-Ray (cells along x).
    column_length: u32,
    pub(crate) nodes: Vec<Node>,
    stats: NavGraphStats,
    grid_info: GridInfo,
    grid: OnceLock<GridIndex>,
    /// Vertical bounds of all node positions (`[min_y, max_y]`), used by the
    /// nearest-node lower bound.
    y_bounds: [f32; 2],
    /// Weak (undirected) connected component per node.
    weak: OnceLock<ComponentIndex>,
    /// Strong (directed) connected component per node (every link allowed).
    strong: OnceLock<Arc<ComponentIndex>>,
    /// Restricted-profile component indices (forbid-steep link policies),
    /// keyed by the effective edge set; at most a couple of slots.
    profiles: RwLock<ProfileCache>,
    /// Number of restricted profile indices built so far (diagnostics/tests).
    profile_builds: AtomicU64,
    /// Short ring cache of proven-negative masked reachability answers.
    mask_failures: RwLock<MaskFailureCache>,
}

// --- little-endian readers -------------------------------------------------

#[inline]
fn rd_u16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn rd_u24(b: &[u8], off: usize) -> u32 {
    u32::from(b[off]) | (u32::from(b[off + 1]) << 8) | (u32::from(b[off + 2]) << 16)
}

#[inline]
fn rd_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

/// Squared 3D distance.
#[inline]
pub(crate) fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

/// 3D distance.
#[inline]
pub(crate) fn dist(a: [f32; 3], b: [f32; 3]) -> f32 {
    dist_sq(a, b).sqrt()
}

/// Unpacks the four 4-bit cover nibbles of a `NodeCover5`.
fn cover_nibbles(v: u16) -> [u8; 4] {
    [
        (v & 0xF) as u8,
        ((v >> 4) & 0xF) as u8,
        ((v >> 8) & 0xF) as u8,
        ((v >> 12) & 0xF) as u8,
    ]
}

impl NavGraph {
    /// Parses a `level.ai` file and builds the nearest-node grid eagerly.
    ///
    /// `bytes` is the whole file (`hdrNODES8` + vertex array). Trailing bytes
    /// after the vertex array are ignored.
    pub fn parse_level_ai(bytes: &[u8]) -> Result<NavGraph, NavError> {
        let graph = NavGraph::parse_level_ai_lazy(bytes)?;
        graph.ensure_grid();
        graph.ensure_components();
        Ok(graph)
    }

    /// Parses a `level.ai` file without building the spatial grid; the grid is
    /// then built by the first [`NavGraph::nearest_node`] call (or explicitly
    /// by [`NavGraph::ensure_grid`]). A*/path queries do not need the grid.
    pub fn parse_level_ai_lazy(bytes: &[u8]) -> Result<NavGraph, NavError> {
        let header = NavHeader::parse(bytes)?;
        let layout = Layout::from_version(header.version)
            .ok_or(NavError::UnsupportedVersion(header.version))?;
        if header.vertex_count == 0 {
            return Err(NavError::EmptyGraph);
        }
        // The vertex count is limited by the link width of the concrete layout
        // (23-bit ids of the old layouts run out first) and by the global cap.
        let max_nodes = layout.max_nodes().min(MAX_NODES);
        if header.vertex_count > max_nodes {
            return Err(NavError::TooManyNodes(header.vertex_count));
        }
        let count = header.vertex_count as usize;
        let node_size = layout.node_size();
        let expected = count * node_size;
        let body = &bytes[HEADER_SIZE..];
        if body.len() < expected {
            return Err(NavError::TruncatedNodes {
                expected,
                available: body.len(),
            });
        }

        let cell = header.cell_size;
        if !cell.is_finite() || cell <= 0.0 {
            return Err(NavError::InvalidHeader(
                "cell size must be finite and positive",
            ));
        }
        if !header.cell_size_y.is_finite() || header.cell_size_y <= 0.0 {
            return Err(NavError::InvalidHeader(
                "vertical cell size must be finite and positive",
            ));
        }
        if header.aabb_min.iter().any(|v| !v.is_finite())
            || header.aabb_max.iter().any(|v| !v.is_finite())
        {
            return Err(NavError::InvalidHeader("AABB is not finite"));
        }
        // The packed cell grid is derived from `max - min`: an inverted box
        // would silently mirror the level.
        for axis in 0..3 {
            if header.aabb_min[axis] > header.aabb_max[axis] {
                return Err(NavError::InvalidHeader("AABB minimum exceeds maximum"));
            }
        }
        // X-Ray: m_row_length / m_column_length (level_graph.cpp, Initialize).
        let row_length = ((header.aabb_max[2] - header.aabb_min[2]) / cell + EPS_L + 1.5).floor();
        let column_length =
            ((header.aabb_max[0] - header.aabb_min[0]) / cell + EPS_L + 1.5).floor();
        if !(row_length >= 1.0) || !(column_length >= 1.0) {
            return Err(NavError::InvalidHeader("degenerate AABB for the cell size"));
        }
        let row_length = row_length as u32;
        let column_length = column_length as u32;

        let min = header.aabb_min;
        let cell_y = header.cell_size_y;
        let mask = layout.link_mask();

        let mut nodes = Vec::with_capacity(count);
        let mut stats = NavGraphStats {
            nodes: count,
            ..Default::default()
        };
        for (id, raw) in body[..expected].chunks_exact(node_size).enumerate() {
            let (cover_high, cover_low, plane, xz, y_packed) = layout.decode_tail(raw);
            let x_cell = xz / row_length;
            let z_cell = xz % row_length;
            // A packed xz outside the cell grid of the header is corrupt: the
            // position would be decoded far outside the declared AABB.
            if x_cell >= column_length {
                return Err(NavError::InvalidHeader(
                    "packed xz lies outside the header AABB grid",
                ));
            }
            let pos = [
                x_cell as f32 * cell + min[0],
                (y_packed as f32 / 65535.0) * cell_y + min[1],
                z_cell as f32 * cell + min[2],
            ];
            // Finite header fields do not guarantee a finite sum (huge cell
            // size times a large cell index overflows to infinity).
            if !pos.iter().all(|v| v.is_finite()) {
                return Err(NavError::InvalidHeader(
                    "decoded node position is not finite",
                ));
            }
            let mut links = [INVALID_NODE; MAX_LINKS];
            let mut degree = 0u8;
            for raw_link in layout.decode_links(raw) {
                // The all-ones mask is the format's empty-slot sentinel; any
                // other id past the vertex array is a lost reference.
                if raw_link == mask {
                    continue;
                }
                if raw_link as usize >= count {
                    stats.links_broken += 1;
                    continue;
                }
                if raw_link == id as u32 {
                    continue;
                }
                if links[..degree as usize].contains(&raw_link) {
                    continue;
                }
                links[degree as usize] = raw_link;
                degree += 1;
            }
            stats.links_valid += degree as usize;
            stats.links_empty += MAX_LINKS - degree as usize;
            if degree == 0 {
                stats.isolated_nodes += 1;
            }
            stats.max_degree = stats.max_degree.max(degree);
            nodes.push(Node {
                pos,
                links,
                cover_high,
                cover_low,
                plane,
                degree,
                steep_mask: 0,
            });
        }

        fill_steep_masks(&mut nodes);
        let (grid_info, y_bounds) = plan_grid(&nodes, cell);
        Ok(NavGraph {
            header,
            row_length,
            column_length,
            nodes,
            stats,
            grid_info,
            grid: OnceLock::new(),
            y_bounds,
            weak: OnceLock::new(),
            strong: OnceLock::new(),
            profiles: RwLock::new(ProfileCache::default()),
            profile_builds: AtomicU64::new(0),
            mask_failures: RwLock::new(MaskFailureCache::default()),
        })
    }

    /// Builds a graph from raw node descriptions (tests, procedural levels).
    ///
    /// Positions are taken as-is; `cell_size`/`cell_size_y`/AABB only describe
    /// the grid that the synthetic graph pretends to be (used by the grid plan
    /// and reported by [`NavGraph::header`]).
    pub fn from_nodes(
        cell_size: f32,
        cell_size_y: f32,
        aabb_min: [f32; 3],
        aabb_max: [f32; 3],
        defs: &[NodeDef],
    ) -> Result<NavGraph, NavError> {
        if defs.is_empty() {
            return Err(NavError::EmptyGraph);
        }
        if defs.len() > MAX_NODES as usize {
            return Err(NavError::TooManyNodes(defs.len() as u32));
        }
        if !cell_size.is_finite() || cell_size <= 0.0 {
            return Err(NavError::InvalidHeader(
                "cell size must be finite and positive",
            ));
        }
        if !cell_size_y.is_finite() || cell_size_y <= 0.0 {
            return Err(NavError::InvalidHeader(
                "vertical cell size must be finite and positive",
            ));
        }
        for axis in 0..3 {
            if aabb_min[axis] > aabb_max[axis] {
                return Err(NavError::InvalidHeader("AABB minimum exceeds maximum"));
            }
        }
        let count = defs.len();
        let mut nodes = Vec::with_capacity(count);
        let mut stats = NavGraphStats {
            nodes: count,
            ..Default::default()
        };
        for (id, def) in defs.iter().enumerate() {
            if def.position.iter().any(|v| !v.is_finite()) {
                return Err(NavError::InvalidHeader("node position is not finite"));
            }
            let mut links = [INVALID_NODE; MAX_LINKS];
            let mut degree = 0u8;
            for &raw_link in &def.links {
                if raw_link as usize >= count {
                    stats.links_broken += 1;
                    continue;
                }
                if raw_link == id as u32 {
                    continue;
                }
                if links[..degree as usize].contains(&raw_link) {
                    continue;
                }
                links[degree as usize] = raw_link;
                degree += 1;
            }
            stats.links_valid += degree as usize;
            stats.links_empty += MAX_LINKS - degree as usize;
            if degree == 0 {
                stats.isolated_nodes += 1;
            }
            stats.max_degree = stats.max_degree.max(degree);
            nodes.push(Node {
                pos: def.position,
                links,
                cover_high: 0,
                cover_low: 0,
                plane: 0,
                degree,
                steep_mask: 0,
            });
        }
        let header = NavHeader {
            version: 0,
            vertex_count: count as u32,
            cell_size,
            cell_size_y,
            aabb_min,
            aabb_max,
            guid: [0u8; 16],
        };
        let row_length = ((aabb_max[2] - aabb_min[2]) / cell_size + EPS_L + 1.5).floor();
        let column_length = ((aabb_max[0] - aabb_min[0]) / cell_size + EPS_L + 1.5).floor();
        if !(row_length >= 1.0) || !(column_length >= 1.0) {
            return Err(NavError::InvalidHeader("degenerate AABB for the cell size"));
        }
        fill_steep_masks(&mut nodes);
        let (grid_info, y_bounds) = plan_grid(&nodes, cell_size);
        let graph = NavGraph {
            header,
            row_length: row_length as u32,
            column_length: column_length as u32,
            nodes,
            stats,
            grid_info,
            grid: OnceLock::new(),
            y_bounds,
            weak: OnceLock::new(),
            strong: OnceLock::new(),
            profiles: RwLock::new(ProfileCache::default()),
            profile_builds: AtomicU64::new(0),
            mask_failures: RwLock::new(MaskFailureCache::default()),
        };
        graph.ensure_grid();
        graph.ensure_components();
        Ok(graph)
    }

    // --- metadata ---------------------------------------------------------

    /// The `hdrNODES8` header as read from the file (`version == 0` for
    /// [`NavGraph::from_nodes`] graphs).
    pub fn header(&self) -> &NavHeader {
        &self.header
    }

    /// Number of vertices (== `header().vertex_count` for parsed files).
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Level AABB as `[min, max]` in metres.
    pub fn aabb(&self) -> [[f32; 3]; 2] {
        [self.header.aabb_min, self.header.aabb_max]
    }

    /// X-Ray `m_row_length` (cells per packed xz row).
    pub fn row_length(&self) -> u32 {
        self.row_length
    }

    /// X-Ray `m_column_length` (cells along x).
    pub fn column_length(&self) -> u32 {
        self.column_length
    }

    /// Aggregate link statistics of the parsed graph.
    pub fn stats(&self) -> NavGraphStats {
        self.stats
    }

    /// Geometry of the nearest-node grid.
    pub fn grid_info(&self) -> GridInfo {
        self.grid_info
    }

    /// Whether the spatial grid has been built already.
    pub fn grid_ready(&self) -> bool {
        self.grid.get().is_some()
    }

    // --- nodes ------------------------------------------------------------

    /// World position of a node in metres.
    ///
    /// Out-of-range ids return `[f32::NAN; 3]` instead of panicking; use
    /// [`NavGraph::try_node_position`] when the id comes from outside.
    #[inline]
    pub fn node_position(&self, id: NodeId) -> [f32; 3] {
        match self.nodes.get(id as usize) {
            Some(n) => n.pos,
            None => [f32::NAN; 3],
        }
    }

    /// World position of a node, `None` for an out-of-range id.
    #[inline]
    pub fn try_node_position(&self, id: NodeId) -> Option<[f32; 3]> {
        self.nodes.get(id as usize).map(|n| n.pos)
    }

    /// Outgoing links of a node, `INVALID_NODE` for the unused slots.
    #[inline]
    pub fn node_links(&self, id: NodeId) -> [NodeId; MAX_LINKS] {
        match self.nodes.get(id as usize) {
            Some(n) => n.links,
            None => [INVALID_NODE; MAX_LINKS],
        }
    }

    /// Outgoing links of a node as a slice of the valid ones (out-degree 0..=4).
    #[inline]
    pub(crate) fn links_slice(&self, id: NodeId) -> &[NodeId] {
        let node = &self.nodes[id as usize];
        &node.links[..node.degree as usize]
    }

    /// Iterator over the valid outgoing links of a node.
    pub fn iter_links(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let node = self.nodes.get(id as usize);
        node.into_iter()
            .flat_map(|n| n.links[..n.degree as usize].iter().copied())
    }

    /// Cover nibbles of a node (`NodeCover5`, `None` for an out-of-range id).
    pub fn node_cover(&self, id: NodeId) -> Option<NodeCover> {
        self.nodes.get(id as usize).map(|n| NodeCover {
            high: cover_nibbles(n.cover_high),
            low: cover_nibbles(n.cover_low),
        })
    }

    /// `plane` value of a node (`NodeCompressed::plane`, `None` for a bad id).
    ///
    /// The value is a compressed surface normal ([`decode_plane_normal`]) of
    /// the ground triangle under the node, not a floor or sector identifier:
    /// two parallel platforms or two storeys share a code. Use
    /// [`NodeFilter::plane`] only for an exact normal-code match.
    pub fn node_plane(&self, id: NodeId) -> Option<u16> {
        self.nodes.get(id as usize).map(|n| n.plane)
    }

    /// Decoded surface normal of a node's `plane` code, see
    /// [`decode_plane_normal`] (`None` for a bad id).
    pub fn node_plane_normal(&self, id: NodeId) -> Option<[f32; 3]> {
        self.nodes
            .get(id as usize)
            .map(|n| crate::filter::decode_plane_normal(n.plane))
    }

    /// Whether `id` names an existing vertex.
    #[inline]
    pub fn is_valid_node(&self, id: NodeId) -> bool {
        (id as usize) < self.nodes.len()
    }

    // --- connected components ---------------------------------------------

    /// Builds the weak and strong component indices if they have not been
    /// built yet (`u32` per node each, `O(V + E)`).
    pub fn ensure_components(&self) {
        let _ = self.weak.get_or_init(|| weak_components(&self.nodes));
        let _ = self.strong_index();
    }

    /// Strong-component index of the unrestricted graph (all links allowed).
    fn strong_index(&self) -> Arc<ComponentIndex> {
        Arc::clone(
            self.strong
                .get_or_init(|| Arc::new(strong_components(&self.nodes))),
        )
    }

    /// Component index of the allowed-edge profile `key`.
    ///
    /// The index is built once per profile and cached (a couple of slots,
    /// keyed by the effective edge set); a change of profile builds a new
    /// index, repeated queries reuse it without allocating. The default
    /// all-links profile uses the lock-free [`NavGraph::strong_index`].
    fn profile_index(&self, key: ProfileKey) -> Arc<ComponentIndex> {
        if key == ProfileKey::All {
            return self.strong_index();
        }
        if let Ok(cache) = self.profiles.read() {
            if let Some(index) = cache.get(key) {
                return index;
            }
        }
        let index = Arc::new(match key.steep_filter() {
            Some(filter) => strong_components_no_steep(&self.nodes, filter),
            None => strong_components(&self.nodes),
        });
        self.profile_builds.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut cache) = self.profiles.write() {
            // A concurrent builder may have stored the same key meanwhile;
            // both indices are identical, keep the cached one.
            if let Some(cached) = cache.get(key) {
                return cached;
            }
            cache.insert(key, Arc::clone(&index));
        }
        index
    }

    /// Weak (undirected) connected component id of a node.
    ///
    /// Nodes of one physical island/floor plate that are connected ignoring
    /// link direction share the id (`0..weak_component_count()`); `None` for
    /// an invalid node id.
    pub fn weak_component(&self, id: NodeId) -> Option<u32> {
        let index = self.weak.get_or_init(|| weak_components(&self.nodes));
        index.ids.get(id as usize).copied()
    }

    /// Strong (directed) connected component id of a node: two nodes share it
    /// only when each is reachable from the other, so different ids prove
    /// that no directed path exists at all.
    pub fn strong_component(&self, id: NodeId) -> Option<u32> {
        let index = self.strong_index();
        index.ids.get(id as usize).copied()
    }

    /// Strong component id of a node under the link policy of `opts`: with
    /// `allow_steep = false` the steep links are not part of the component
    /// graph, so two nodes split by a forbidden link get different ids.
    pub fn strong_component_with_options(&self, id: NodeId, opts: &PathOptions) -> Option<u32> {
        let index = self.profile_index(ProfileKey::from_options(opts));
        index.ids.get(id as usize).copied()
    }

    /// Number of weak components of the graph (builds the index on demand).
    pub fn weak_component_count(&self) -> u32 {
        self.weak.get_or_init(|| weak_components(&self.nodes)).count
    }

    /// Number of strong components of the graph (builds the index on demand).
    pub fn strong_component_count(&self) -> u32 {
        self.strong_index().count
    }

    /// Number of strong components under the link policy of `opts` (builds the
    /// restricted index on demand and caches it).
    pub fn strong_component_count_with_options(&self, opts: &PathOptions) -> u32 {
        self.profile_index(ProfileKey::from_options(opts)).count
    }

    /// Number of restricted profile indices built so far (diagnostics: a
    /// repeated query with the same policy does not build a new one).
    pub fn profile_index_builds(&self) -> u64 {
        self.profile_builds.load(Ordering::Relaxed)
    }

    /// Reachability between two nodes on the condensation DAG of the strong
    /// components: `Some(true)` when a directed path exists, `Some(false)`
    /// when no directed path can exist at all, `None` for an invalid id or
    /// when the graph has too many components for the precomputed
    /// reachability bitsets (the A* then searches normally).
    pub fn can_reach(&self, from: NodeId, to: NodeId) -> Option<bool> {
        let index = self.strong_index();
        reach_in(&index, from, to)
    }

    /// Directed reachability under the link policy of `opts`.
    ///
    /// `allow_steep = true` is identical to [`NavGraph::can_reach`]; with
    /// `allow_steep = false` the answer is computed on the graph without the
    /// steep links (the strong components and their reachability closure are
    /// cached per policy), so a pair separated by a forbidden steep link is
    /// rejected in `O(1)` before any A* expansion. `None` for an invalid id or
    /// when the policy graph has more than 4096 strong components (the A*
    /// then searches normally).
    pub fn can_reach_with_options(&self, from: NodeId, to: NodeId, opts: &PathOptions) -> Option<bool> {
        let index = self.profile_index(ProfileKey::from_options(opts));
        reach_in(&index, from, to)
    }

    pub(crate) fn can_reach_profile(&self, key: ProfileKey, from: NodeId, to: NodeId) -> Option<bool> {
        let index = self.profile_index(key);
        reach_in(&index, from, to)
    }

    // --- masked reachability failure cache --------------------------------

    pub(crate) fn mask_failure_cached(&self, from: NodeId, to: NodeId, mask_hash: u64, key: ProfileKey) -> bool {
        match self.mask_failures.read() {
            Ok(cache) => cache.contains(from, to, mask_hash, key),
            Err(_) => false,
        }
    }

    pub(crate) fn mask_failure_store(&self, from: NodeId, to: NodeId, mask_hash: u64, key: ProfileKey) {
        if let Ok(mut cache) = self.mask_failures.write() {
            cache.insert(MaskFailureEntry {
                from,
                to,
                mask_hash,
                key,
            });
        }
    }

    // --- steep links ------------------------------------------------------

    /// Precomputed steep-link bitmask of a node under
    /// [`SteepThreshold::DEFAULT`]: bit `i` is set when the outgoing link in
    /// slot `i` of [`NavGraph::node_links`] is steep (`0` for a bad id).
    pub fn node_steep_mask(&self, id: NodeId) -> u8 {
        self.nodes.get(id as usize).map_or(0, |n| n.steep_mask)
    }

    /// Whether the directed link `from -> to` is steep under
    /// [`SteepThreshold::DEFAULT`].
    ///
    /// `false` when either id is not a node or `to` is not an outgoing link
    /// of `from`. The default threshold was evaluated once at parse time, so
    /// this is an O(1) bit test.
    pub fn is_link_steep(&self, from: NodeId, to: NodeId) -> bool {
        let Some(node) = self.nodes.get(from as usize) else {
            return false;
        };
        let links = &node.links[..node.degree as usize];
        match links.iter().position(|&l| l == to) {
            Some(slot) => (node.steep_mask >> slot) & 1 != 0,
            None => false,
        }
    }

    /// Whether the directed link `from -> to` is steep under a custom
    /// threshold; `false` when the link does not exist.
    pub fn is_link_steep_with(&self, from: NodeId, to: NodeId, threshold: &SteepThreshold) -> bool {
        match self.link_info(from, to, threshold) {
            Some(info) => info.steep,
            None => false,
        }
    }

    /// Geometry of the directed link `from -> to` (`None` when `to` is not an
    /// outgoing link of `from`).
    pub fn link_info(
        &self,
        from: NodeId,
        to: NodeId,
        threshold: &SteepThreshold,
    ) -> Option<LinkInfo> {
        let a = self.nodes.get(from as usize)?;
        if !a.links[..a.degree as usize].contains(&to) {
            return None;
        }
        let b = self.nodes.get(to as usize)?;
        let dx = b.pos[0] - a.pos[0];
        let dy = (b.pos[1] - a.pos[1]).abs();
        let dz = b.pos[2] - a.pos[2];
        let horizontal = (dx * dx + dz * dz).sqrt();
        let length = (horizontal * horizontal + dy * dy).sqrt();
        let angle_deg = dy.atan2(horizontal).to_degrees();
        let steep = threshold.is_steep_parts(dy, horizontal);
        Some(LinkInfo {
            from,
            to,
            length,
            dy,
            horizontal,
            angle_deg,
            steep,
        })
    }

    /// Steep-link statistics of the whole graph under `threshold` (no
    /// allocation, one pass over the links; diagnostics and benchmarks).
    pub fn steep_link_stats(&self, threshold: &SteepThreshold) -> SteepStats {
        let prepared = PreparedSteep::new(threshold);
        let max_dy = if threshold.max_dy.is_finite() && threshold.max_dy > 0.0 {
            threshold.max_dy
        } else {
            f32::INFINITY
        };
        let max_angle = if threshold.max_angle_deg.is_finite() && threshold.max_angle_deg > 0.0 {
            threshold.max_angle_deg
        } else {
            f32::INFINITY
        };
        let mut stats = SteepStats::default();
        for node in &self.nodes {
            let a = node.pos;
            for &to in &node.links[..node.degree as usize] {
                let b = self.nodes[to as usize].pos;
                let dy = (b[1] - a[1]).abs();
                let horizontal = ((b[0] - a[0]).powi(2) + (b[2] - a[2]).powi(2)).sqrt();
                let angle = dy.atan2(horizontal).to_degrees();
                stats.links += 1;
                if dy > max_dy {
                    stats.steep_by_dy += 1;
                }
                if angle > max_angle {
                    stats.steep_by_angle += 1;
                }
                if prepared.is_steep(dy, horizontal) {
                    stats.steep += 1;
                }
                stats.max_dy = stats.max_dy.max(dy);
                stats.max_angle_deg = stats.max_angle_deg.max(angle);
            }
        }
        stats
    }

    /// Whether a node has links and every one of them is steep: a dead end
    /// for non-steep routing.
    pub(crate) fn node_steep_dead_end(
        &self,
        node: &Node,
        prepared: &PreparedSteep,
        default_mask: bool,
    ) -> bool {
        let degree = node.degree as usize;
        if degree == 0 {
            return false;
        }
        if default_mask {
            let full = (1u8 << degree) - 1;
            node.steep_mask & full == full
        } else {
            for &to in &node.links[..degree] {
                if !prepared.is_steep_pos(node.pos, self.nodes[to as usize].pos) {
                    return false;
                }
            }
            true
        }
    }

    /// Whether node `id` passes every criterion of `filter`.
    #[inline]
    pub fn node_matches(&self, id: NodeId, filter: &NodeFilter) -> bool {
        let Some(node) = self.nodes.get(id as usize) else {
            return false;
        };
        let prepared = PreparedSteep::new(&filter.steep);
        let default_mask = filter.steep == SteepThreshold::DEFAULT;
        self.node_matches_prepared(id, node, filter, &prepared, default_mask)
    }

    #[inline]
    fn node_matches_prepared(
        &self,
        id: NodeId,
        node: &Node,
        filter: &NodeFilter,
        prepared: &PreparedSteep,
        default_mask: bool,
    ) -> bool {
        if !filter.matches_height(node.pos[1]) {
            return false;
        }
        if let Some(plane) = filter.plane {
            if node.plane != plane {
                return false;
            }
        }
        if let Some(component) = filter.component {
            if self.weak_component(id) != Some(component) {
                return false;
            }
        }
        if !filter.allow_steep && self.node_steep_dead_end(node, prepared, default_mask) {
            return false;
        }
        true
    }

    // --- spatial grid ------------------------------------------------------

    /// Builds the nearest-node grid if it has not been built yet.
    pub fn ensure_grid(&self) {
        let _ = self.grid.get_or_init(|| self.build_grid_index());
    }

    fn build_grid_index(&self) -> GridIndex {
        let total = self.grid_info.cell_count();
        let mut cell_start = vec![0u32; total + 1];
        for node in &self.nodes {
            cell_start[self.cell_hash(node.pos[0], node.pos[2]) + 1] += 1;
        }
        for i in 0..total {
            cell_start[i + 1] += cell_start[i];
        }
        let mut cursor = cell_start[..total].to_vec();
        let mut entries = vec![0u32; self.nodes.len()];
        // Ascending node id inside every cell keeps nearest-node results stable.
        for (id, node) in self.nodes.iter().enumerate() {
            let h = self.cell_hash(node.pos[0], node.pos[2]);
            entries[cursor[h] as usize] = id as u32;
            cursor[h] += 1;
        }
        GridIndex {
            cell_start,
            entries,
        }
    }

    #[inline]
    fn cell_hash(&self, x: f32, z: f32) -> usize {
        let gi = &self.grid_info;
        let (ix, iz) = self.cell_index(x, z);
        iz * gi.cells_x as usize + ix
    }

    /// Clamped grid cell index of a world xz point.
    #[inline]
    fn cell_index(&self, x: f32, z: f32) -> (usize, usize) {
        let gi = &self.grid_info;
        let inv = 1.0 / gi.cell_size;
        let fx = ((x - gi.origin[0]) * inv).floor();
        let fz = ((z - gi.origin[1]) * inv).floor();
        let max_x = (gi.cells_x - 1) as f32;
        let max_z = (gi.cells_z - 1) as f32;
        let ix = if fx >= 0.0 { fx.min(max_x) } else { 0.0 } as usize;
        let iz = if fz >= 0.0 { fz.min(max_z) } else { 0.0 } as usize;
        (ix, iz)
    }

    /// Nearest node to `point` within `max_dist` metres (3D euclidean).
    ///
    /// `max_dist <= 0` or a non-finite value means "no distance limit". The
    /// search walks the spatial grid in growing rings and stops as soon as the
    /// remaining cells cannot contain a closer node, so the typical cost is a
    /// handful of cell scans (O(1) on average, not O(N)).
    ///
    /// Before the walk the distance from `point` to the box that holds every
    /// node (grid xz box, node height range) is checked: a finite radius that
    /// cannot reach the box returns `None` without scanning a single cell, so
    /// a query far outside the level costs `O(1)` instead of walking the whole
    /// map. Every ring lower bound is computed on the *existing* cells of that
    /// ring clipped to the grid, and the walk stops on a strict excess of the
    /// lower bound over `max_dist` or the best distance found (plan 58, G6).
    ///
    /// Ties are resolved deterministically (lowest node id, rings in ascending
    /// order, ids ascending inside a cell).
    pub fn nearest_node(&self, point: [f32; 3], max_dist: f32) -> Option<NodeId> {
        self.nearest_node_with_stats(point, max_dist).0
    }

    /// [`NavGraph::nearest_node`] plus the work counters of the query
    /// ([`NearestStats`]: cells visited, node distances evaluated, rings).
    pub fn nearest_node_with_stats(
        &self,
        point: [f32; 3],
        max_dist: f32,
    ) -> (Option<NodeId>, NearestStats) {
        self.nearest_inner(point, max_dist, |_, _| true)
    }

    /// [`NavGraph::nearest_node`] restricted to the nodes that pass `filter`
    /// (floor/height band, plane, component, steep policy).
    ///
    /// With [`NodeFilter::default`] the result is identical to
    /// [`NavGraph::nearest_node`]. The same growing-ring grid walk is used and
    /// it stops as soon as the remaining cells cannot hold a closer *accepted*
    /// node; a filter that rejects everything inside `max_dist` scans every
    /// cell in that radius. No allocation. `max_dist <= 0` or non-finite means
    /// "no distance limit".
    pub fn nearest_node_filtered(
        &self,
        point: [f32; 3],
        max_dist: f32,
        filter: &NodeFilter,
    ) -> Option<NodeId> {
        self.nearest_node_filtered_with_stats(point, max_dist, filter).0
    }

    /// [`NavGraph::nearest_node_filtered`] plus the work counters of the query
    /// ([`NearestStats`]).
    pub fn nearest_node_filtered_with_stats(
        &self,
        point: [f32; 3],
        max_dist: f32,
        filter: &NodeFilter,
    ) -> (Option<NodeId>, NearestStats) {
        if filter.is_unfiltered() {
            return self.nearest_node_with_stats(point, max_dist);
        }
        let prepared = PreparedSteep::new(&filter.steep);
        let default_mask = filter.steep == SteepThreshold::DEFAULT;
        self.nearest_inner(point, max_dist, |id, node| {
            self.node_matches_prepared(id, node, filter, &prepared, default_mask)
        })
    }

    /// Shared ring walk of the nearest-node queries: `accept` is evaluated
    /// only for nodes that already beat the current best distance.
    fn nearest_inner<F: Fn(NodeId, &Node) -> bool>(
        &self,
        point: [f32; 3],
        max_dist: f32,
        accept: F,
    ) -> (Option<NodeId>, NearestStats) {
        let mut stats = NearestStats::default();
        if self.nodes.is_empty() || point.iter().any(|v| !v.is_finite()) {
            return (None, stats);
        }
        let grid = self.grid.get_or_init(|| self.build_grid_index());
        let gi = &self.grid_info;
        let limit = if max_dist.is_finite() && max_dist > 0.0 {
            max_dist
        } else {
            f32::INFINITY
        };
        let limit_sq = limit * limit;
        // Stop only on a strict excess of the lower bound: a node in a farther
        // ring may tie the best distance with a lower id (plan 58, G5). The
        // small slack absorbs f32 cell-bound rounding.
        let slack = 1.0 + 8.0 * f32::EPSILON;
        let cell = gi.cell_size;
        let ox = gi.origin[0];
        let oz = gi.origin[1];
        let nx = gi.cells_x as i64;
        let nz = gi.cells_z as i64;
        let box_bounds = gi.xz_bounds();
        let gx1 = box_bounds[1][0];
        let gz1 = box_bounds[1][1];
        let y_bounds = self.y_bounds;

        // Nothing in the graph is closer than the box that holds every node:
        // a finite radius that cannot reach it is answered without a scan.
        let dx_box = axis_distance(point[0], ox, gx1);
        let dz_box = axis_distance(point[2], oz, gz1);
        let dy_box = axis_distance(point[1], y_bounds[0], y_bounds[1]);
        let box_sq = dx_box * dx_box + dy_box * dy_box + dz_box * dz_box;
        if box_sq > limit_sq * slack {
            return (None, stats);
        }

        let (cx, cz) = self.cell_index(point[0], point[2]);
        let cx = cx as i64;
        let cz = cz as i64;
        let max_ring = (cx.max(nx - 1 - cx)).max(cz.max(nz - 1 - cz));

        let mut best_sq = f32::INFINITY;
        let mut best_id = INVALID_NODE;
        let mut r = 0i64;
        while r <= max_ring {
            if r > 0 {
                // Lower bound of the ring: the cells of ring `r` are the frame
                // `B_r \ R_{r-1}` clipped to the grid, so every existing cell
                // of the ring lies inside one of the four frame bands and the
                // distance to the nearest band bounds every node of the ring.
                let Some(lb_sq) =
                    ring_lower_bound_sq(point, cx, cz, r, ox, oz, cell, nx, nz, dy_box)
                else {
                    break;
                };
                if lb_sq > limit_sq * slack || lb_sq > best_sq * slack {
                    break;
                }
            }
            stats.rings += 1;
            if r == 0 {
                self.scan_grid_cell(
                    grid,
                    point,
                    limit_sq,
                    &accept,
                    cx as usize,
                    cz as usize,
                    &mut best_sq,
                    &mut best_id,
                    &mut stats,
                );
            } else {
                // Only the existing cells of the ring are visited: the rows
                // and columns are clipped to the grid instead of probing
                // out-of-bounds cells one by one.
                let ix0 = (cx - r).max(0);
                let ix1 = (cx + r).min(nx - 1);
                if ix0 <= ix1 {
                    if cz - r >= 0 {
                        for ix in ix0..=ix1 {
                            self.scan_grid_cell(
                                grid, point, limit_sq, &accept, ix as usize, (cz - r) as usize,
                                &mut best_sq, &mut best_id, &mut stats,
                            );
                        }
                    }
                    if cz + r < nz {
                        for ix in ix0..=ix1 {
                            self.scan_grid_cell(
                                grid, point, limit_sq, &accept, ix as usize, (cz + r) as usize,
                                &mut best_sq, &mut best_id, &mut stats,
                            );
                        }
                    }
                }
                let iz0 = (cz - r + 1).max(0);
                let iz1 = (cz + r - 1).min(nz - 1);
                if iz0 <= iz1 {
                    if cx - r >= 0 {
                        for iz in iz0..=iz1 {
                            self.scan_grid_cell(
                                grid, point, limit_sq, &accept, (cx - r) as usize, iz as usize,
                                &mut best_sq, &mut best_id, &mut stats,
                            );
                        }
                    }
                    if cx + r < nx {
                        for iz in iz0..=iz1 {
                            self.scan_grid_cell(
                                grid, point, limit_sq, &accept, (cx + r) as usize, iz as usize,
                                &mut best_sq, &mut best_id, &mut stats,
                            );
                        }
                    }
                }
            }
            r += 1;
        }
        let id = if best_id == INVALID_NODE {
            None
        } else {
            Some(best_id)
        };
        (id, stats)
    }

    /// Scans every node of one existing grid cell, keeping the closest
    /// accepted upgrade (ties by lowest id).
    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn scan_grid_cell<F: Fn(NodeId, &Node) -> bool>(
        &self,
        grid: &GridIndex,
        point: [f32; 3],
        limit_sq: f32,
        accept: &F,
        ix: usize,
        iz: usize,
        best_sq: &mut f32,
        best_id: &mut NodeId,
        stats: &mut NearestStats,
    ) {
        let gi = &self.grid_info;
        let h = iz * gi.cells_x as usize + ix;
        let start = grid.cell_start[h] as usize;
        let end = grid.cell_start[h + 1] as usize;
        stats.cells_scanned += 1;
        for &id in &grid.entries[start..end] {
            let node = &self.nodes[id as usize];
            stats.nodes_checked += 1;
            let dx = node.pos[0] - point[0];
            let dy = node.pos[1] - point[1];
            let dz = node.pos[2] - point[2];
            let d = dx * dx + dy * dy + dz * dz;
            if d <= limit_sq
                && (d < *best_sq || (d == *best_sq && id < *best_id))
                && accept(id, node)
            {
                *best_sq = d;
                *best_id = id;
            }
        }
    }

    /// Visits every node of the 3D annulus `min_r <= dist(point, node) <= max_r`
    /// that passes `filter`, in a deterministic order (grid row-major, node id
    /// ascending inside a cell). No allocation; the second argument of `visit`
    /// is the squared 3D distance to `point`.
    fn scan_ring<F: FnMut(NodeId, f32)>(
        &self,
        point: [f32; 3],
        min_r: f32,
        max_r: f32,
        filter: &NodeFilter,
        mut visit: F,
    ) {
        let grid = self.grid.get_or_init(|| self.build_grid_index());
        let gi = &self.grid_info;
        let inv = 1.0 / gi.cell_size;
        let max_ix = (gi.cells_x - 1) as f32;
        let max_iz = (gi.cells_z - 1) as f32;
        let fx0 = ((point[0] - max_r - gi.origin[0]) * inv).floor();
        let fx1 = ((point[0] + max_r - gi.origin[0]) * inv).floor();
        let fz0 = ((point[2] - max_r - gi.origin[1]) * inv).floor();
        let fz1 = ((point[2] + max_r - gi.origin[1]) * inv).floor();
        if !(fx0.is_finite() && fx1.is_finite() && fz0.is_finite() && fz1.is_finite()) {
            return;
        }
        // `cell_index` clamps coordinates outside the grid into the first/last
        // cell, so the query box must be clamped the same way: a box starting
        // past the last cell still contains the nodes bucketed there (plan 58,
        // G5).
        let ix0 = fx0.clamp(0.0, max_ix) as i64;
        let ix1 = fx1.clamp(0.0, max_ix) as i64;
        let iz0 = fz0.clamp(0.0, max_iz) as i64;
        let iz1 = fz1.clamp(0.0, max_iz) as i64;
        let min_sq = min_r * min_r;
        let max_sq = max_r * max_r;
        let bbox_slack = 1.0 + 8.0 * f32::EPSILON;
        let prepared = PreparedSteep::new(&filter.steep);
        let default_mask = filter.steep == SteepThreshold::DEFAULT;
        let unfiltered = filter.is_unfiltered();
        let cell = gi.cell_size;
        let ox = gi.origin[0];
        let oz = gi.origin[1];
        let px = point[0];
        let py = point[1];
        let pz = point[2];
        let last_ix = gi.cells_x as i64 - 1;
        let last_iz = gi.cells_z as i64 - 1;
        for iz in iz0..=iz1 {
            // First/last cells are clamped buckets: they extend past the
            // nominal grid bounds on the outside.
            let z0 = if iz == 0 {
                f32::NEG_INFINITY
            } else {
                oz + iz as f32 * cell
            };
            let z1 = if iz == last_iz {
                f32::INFINITY
            } else {
                oz + (iz + 1) as f32 * cell
            };
            let dz_cell = if pz < z0 {
                z0 - pz
            } else if pz > z1 {
                pz - z1
            } else {
                0.0
            };
            for ix in ix0..=ix1 {
                let x0 = if ix == 0 {
                    f32::NEG_INFINITY
                } else {
                    ox + ix as f32 * cell
                };
                let x1 = if ix == last_ix {
                    f32::INFINITY
                } else {
                    ox + (ix + 1) as f32 * cell
                };
                let dx_cell = if px < x0 {
                    x0 - px
                } else if px > x1 {
                    px - x1
                } else {
                    0.0
                };
                // 3D distance is never smaller than the xz distance, so a cell
                // farther than max_r in xz holds no node of the ring.
                if dx_cell * dx_cell + dz_cell * dz_cell > max_sq * bbox_slack {
                    continue;
                }
                let h = iz as usize * gi.cells_x as usize + ix as usize;
                let start = grid.cell_start[h] as usize;
                let end = grid.cell_start[h + 1] as usize;
                for &id in &grid.entries[start..end] {
                    let node = &self.nodes[id as usize];
                    let dx = node.pos[0] - px;
                    let dy = node.pos[1] - py;
                    let dz = node.pos[2] - pz;
                    let d = dx * dx + dy * dy + dz * dz;
                    if d < min_sq || d > max_sq {
                        continue;
                    }
                    if !unfiltered
                        && !self.node_matches_prepared(id, node, filter, &prepared, default_mask)
                    {
                        continue;
                    }
                    visit(id, d);
                }
            }
        }
    }

    /// Nearest node to `point` at a 3D distance inside `[min_r, max_r]` that
    /// passes `filter` (`None` when the ring is empty or the arguments are
    /// invalid).
    ///
    /// Among the annulus nodes the one closest to `point` wins (ties by lowest
    /// id), i.e. the node closest to the inner edge of the ring. The grid
    /// limits the scan to the cells of the ring bounding box: no allocation
    /// and no full-graph walk.
    pub fn nearest_node_in_ring(
        &self,
        point: [f32; 3],
        min_r: f32,
        max_r: f32,
        filter: &NodeFilter,
    ) -> Option<NodeId> {
        let (min_r, max_r) = ring_limits(min_r, max_r)?;
        if self.nodes.is_empty() || point.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let mut best_sq = f32::INFINITY;
        let mut best_id = INVALID_NODE;
        self.scan_ring(point, min_r, max_r, filter, |id, d2| {
            if d2 < best_sq || (d2 == best_sq && id < best_id) {
                best_sq = d2;
                best_id = id;
            }
        });
        (best_id != INVALID_NODE).then_some(best_id)
    }

    /// Deterministic pseudo-random pick inside the ring `[min_r, max_r]`.
    ///
    /// Every node of the annulus that passes `filter` is equally likely; the
    /// result depends only on `seed`, the graph and the arguments (uniform
    /// reservoir sampling over the deterministic grid scan), so the same call
    /// always returns the same node. No allocation.
    pub fn choose_ring_node(
        &self,
        point: [f32; 3],
        min_r: f32,
        max_r: f32,
        filter: &NodeFilter,
        seed: u64,
    ) -> Option<NodeId> {
        let (min_r, max_r) = ring_limits(min_r, max_r)?;
        if self.nodes.is_empty() || point.iter().any(|v| !v.is_finite()) {
            return None;
        }
        let mut state = seed;
        let mut count: u64 = 0;
        let mut chosen = INVALID_NODE;
        self.scan_ring(point, min_r, max_r, filter, |id, _| {
            count += 1;
            if splitmix64(&mut state) % count == 0 {
                chosen = id;
            }
        });
        (chosen != INVALID_NODE).then_some(chosen)
    }

    /// Collects the nodes of the ring `[min_r, max_r]` that pass `filter` into
    /// `out` (cleared first), ascending by 3D distance then node id, truncated
    /// to `limit` (`0` = all). Returns the number of nodes left in `out`.
    ///
    /// Reusing `out` between calls keeps its buffer allocated (no allocation
    /// once its capacity is enough).
    pub fn ring_nodes_into(
        &self,
        point: [f32; 3],
        min_r: f32,
        max_r: f32,
        filter: &NodeFilter,
        out: &mut Vec<NodeId>,
        limit: usize,
    ) -> usize {
        out.clear();
        if self.nodes.is_empty() || point.iter().any(|v| !v.is_finite()) {
            return 0;
        }
        let Some((min_r, max_r)) = ring_limits(min_r, max_r) else {
            return 0;
        };
        self.scan_ring(point, min_r, max_r, filter, |id, _| out.push(id));
        let nodes = &self.nodes;
        out.sort_unstable_by(|&a, &b| {
            let da = dist_sq(nodes[a as usize].pos, point);
            let db = dist_sq(nodes[b as usize].pos, point);
            da.total_cmp(&db).then_with(|| a.cmp(&b))
        });
        if limit > 0 && out.len() > limit {
            out.truncate(limit);
        }
        out.len()
    }

    /// Allocating convenience wrapper around [`NavGraph::ring_nodes_into`].
    pub fn ring_nodes(
        &self,
        point: [f32; 3],
        min_r: f32,
        max_r: f32,
        filter: &NodeFilter,
        limit: usize,
    ) -> Vec<NodeId> {
        let mut out = Vec::new();
        self.ring_nodes_into(point, min_r, max_r, filter, &mut out, limit);
        out
    }
}

/// Validates ring radii: `max_r` must be finite and positive, `min_r` is
/// clamped to `0`, `min_r > max_r` is an empty ring.
fn ring_limits(min_r: f32, max_r: f32) -> Option<(f32, f32)> {
    if !max_r.is_finite() || max_r <= 0.0 {
        return None;
    }
    let min_r = if min_r.is_finite() && min_r > 0.0 {
        min_r
    } else {
        0.0
    };
    if min_r > max_r {
        return None;
    }
    Some((min_r, max_r))
}

/// Directed reachability of two node ids on a component index.
fn reach_in(index: &ComponentIndex, from: NodeId, to: NodeId) -> Option<bool> {
    let a = *index.ids.get(from as usize)?;
    let b = *index.ids.get(to as usize)?;
    if a == b {
        return Some(true);
    }
    let reach = index.reach.as_ref()?;
    let words = index.words;
    let base = a as usize * words;
    Some((reach[base + (b as usize >> 6)] >> (b & 63)) & 1 != 0)
}

/// Distance from `v` to the closed interval `[lo, hi]` (`0` inside).
#[inline]
fn axis_distance(v: f32, lo: f32, hi: f32) -> f32 {
    if v < lo {
        lo - v
    } else if v > hi {
        v - hi
    } else {
        0.0
    }
}

/// Squared 3D lower bound of the distance from `point` to any node stored in
/// the existing cells of ring `r` around the cell `(cx, cz)`.
///
/// Ring `r` holds the cells at Chebyshev distance exactly `r`: the frame
/// `B_r \ R_{r-1}`. Clipped to the grid the frame splits into up to four
/// axis-aligned bands (top/bottom rows, left/right columns); every node of the
/// ring lies inside one of them, so the distance to the nearest band bounds the
/// ring. Returns `None` when the ring has no existing cell at all (the walk is
/// over).
#[allow(clippy::too_many_arguments)]
fn ring_lower_bound_sq(
    point: [f32; 3],
    cx: i64,
    cz: i64,
    r: i64,
    ox: f32,
    oz: f32,
    cell: f32,
    nx: i64,
    nz: i64,
    dy_box: f32,
) -> Option<f32> {
    let mut best = f32::INFINITY;
    let mut consider = |ix0: i64, ix1: i64, iz0: i64, iz1: i64| {
        if ix0 > ix1 || iz0 > iz1 {
            return;
        }
        let x0 = ox + ix0 as f32 * cell;
        let x1 = ox + (ix1 + 1) as f32 * cell;
        let z0 = oz + iz0 as f32 * cell;
        let z1 = oz + (iz1 + 1) as f32 * cell;
        let dx = axis_distance(point[0], x0, x1);
        let dz = axis_distance(point[2], z0, z1);
        let d2 = dx * dx + dz * dz;
        if d2 < best {
            best = d2;
        }
    };
    let ix0 = (cx - r).max(0);
    let ix1 = (cx + r).min(nx - 1);
    if ix0 <= ix1 {
        let top = cz - r;
        if top >= 0 && top < nz {
            consider(ix0, ix1, top, top);
        }
        let bottom = cz + r;
        if bottom >= 0 && bottom < nz {
            consider(ix0, ix1, bottom, bottom);
        }
    }
    let iz0 = (cz - r + 1).max(0);
    let iz1 = (cz + r - 1).min(nz - 1);
    if iz0 <= iz1 {
        let left = cx - r;
        if left >= 0 && left < nx {
            consider(left, left, iz0, iz1);
        }
        let right = cx + r;
        if right >= 0 && right < nx {
            consider(right, right, iz0, iz1);
        }
    }
    if best.is_finite() {
        Some(best + dy_box * dy_box)
    } else {
        None
    }
}

/// SplitMix64 step: deterministic seed stream for [`NavGraph::choose_ring_node`].
#[inline]
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Evaluates the default steep threshold of every link once at graph
/// construction and stores it as a bit per slot in [`Node::steep_mask`].
fn fill_steep_masks(nodes: &mut [Node]) {
    let prepared = PreparedSteep::new(&SteepThreshold::DEFAULT);
    for id in 0..nodes.len() {
        let pos = nodes[id].pos;
        let degree = nodes[id].degree as usize;
        let links = nodes[id].links;
        let mut mask = 0u8;
        for (slot, &to) in links[..degree].iter().enumerate() {
            if prepared.is_steep_pos(pos, nodes[to as usize].pos) {
                mask |= 1 << slot;
            }
        }
        nodes[id].steep_mask = mask;
    }
}

/// Chooses the spatial grid cell size: fine enough to keep a handful of nodes
/// per cell, never finer than the AI graph cell, capped at [`MAX_GRID_CELLS`].
/// Also returns the vertical bounds `[min_y, max_y]` of the node positions.
fn plan_grid(nodes: &[Node], graph_cell: f32) -> (GridInfo, [f32; 2]) {
    let mut lo = [f32::INFINITY; 2];
    let mut hi = [f32::NEG_INFINITY; 2];
    let mut y_lo = f32::INFINITY;
    let mut y_hi = f32::NEG_INFINITY;
    for n in nodes {
        lo[0] = lo[0].min(n.pos[0]);
        lo[1] = lo[1].min(n.pos[2]);
        hi[0] = hi[0].max(n.pos[0]);
        hi[1] = hi[1].max(n.pos[2]);
        y_lo = y_lo.min(n.pos[1]);
        y_hi = y_hi.max(n.pos[1]);
    }
    if !lo[0].is_finite() || !lo[1].is_finite() {
        lo = [0.0, 0.0];
        hi = [graph_cell, graph_cell];
    }
    let y_bounds = if y_lo.is_finite() && y_hi.is_finite() {
        [y_lo, y_hi]
    } else {
        [0.0, 0.0]
    };
    let xr = (hi[0] - lo[0]).max(graph_cell);
    let zr = (hi[1] - lo[1]).max(graph_cell);
    let n = nodes.len().max(1) as f32;
    let mut cell = ((xr * zr) / (n / GRID_NODES_PER_CELL))
        .sqrt()
        .max(graph_cell);
    let mut cells_x = ((xr / cell).ceil() as usize).max(1);
    let mut cells_z = ((zr / cell).ceil() as usize).max(1);
    while cells_x.saturating_mul(cells_z) > MAX_GRID_CELLS {
        cell *= 1.5;
        cells_x = ((xr / cell).ceil() as usize).max(1);
        cells_z = ((zr / cell).ceil() as usize).max(1);
    }
    (
        GridInfo {
            cell_size: cell,
            origin: lo,
            cells_x: cells_x.min(u32::MAX as usize) as u32,
            cells_z: cells_z.min(u32::MAX as usize) as u32,
        },
        y_bounds,
    )
}
