//! X-Ray game graph (`CGameGraph`, `xrAICore/Navigation/game_graph_space.h`).
//!
//! The game graph is the level-to-level navigation graph of the ALife: every
//! vertex belongs to a level, has a level-local and a global position and a
//! small set of outgoing edges with path distances. In GlobalWar content the
//! graph is embedded into `spawns/all.spawn` as chunk 4 (version 10), right
//! after the spawn objects; `levels/<level>/level.game` is *not* the game
//! graph — it holds patrol paths and `rpoints` (way chunks), which
//! [`crate::loader`] additionally reads through `gwe-assets-xray`.
//!
//! # Stream layout (`CGameGraph`, `#pragma pack(push, 1)`)
//!
//! * `CHeader`: `u8 version`, `u16 vertex_count`, `u32 edge_count`,
//!   `u32 death_point_count`, `guid[16]`, `u8 level_count`, then per level:
//!   `SLevel` = Z-string `name`, `Fvector offset`, `u8 id`, Z-string `section`,
//!   `guid[16]`.
//! * `CGameVertex[vertex_count]` (42 bytes): `Fvector level_point`,
//!   `Fvector game_point`, `u32 (level_id:8 | level_vertex_id:24)`,
//!   `u8 vertex_types[4]`, `u32 edge_offset`, `u32 death_point_offset`,
//!   `u8 edge_count`, `u8 death_point_count`. Both offsets are byte offsets
//!   relative to the first vertex.
//! * `CEdge[edge_count]` (6 bytes): `u16 vertex_id`, `f32 path_distance`.
//! * `CLevelPoint death_point_count` (20 bytes each) — skipped.
//! * per-level cross tables (`CGameLevelCrossTable`, `u32 size` + table) —
//!   skipped.
//!
//! Only the header, vertices and edges are needed by the ALife, so parsing
//! stops right after the edge table (the 96 MB graph chunk of GlobalWar is
//! 99.6 % death points and cross tables).

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use gwe_assets_xray::chunk::{read_chunks_lenient, Cursor};

use crate::error::{AlifeError, AlifeResult};
use crate::spawn::ALL_SPAWN_GAME_GRAPH_CHUNK;

/// Size of one `CGameVertex` record as stored (`sizeof(CGameVertex)`).
pub const VERTEX_SIZE: usize = 42;
/// Size of one `GameGraph::CEdge` record as stored (`sizeof(CEdge)`).
pub const EDGE_SIZE: usize = 6;
/// Size of one `CLevelPoint` record (death points, not kept).
pub const DEATH_POINT_SIZE: usize = 20;
/// Number of location types stored per vertex (`LOCATION_TYPE_COUNT`).
pub const LOCATION_TYPE_COUNT: usize = 4;
/// Size of the level-local cross-table probe chunk read from `all.spawn`.
const HEADER_PROBE_BYTES: usize = 64 * 1024;

/// One level entry of the game graph header (`GameGraph::SLevel`).
#[derive(Debug, Clone, PartialEq)]
pub struct GameLevel {
    /// Level id (`_LEVEL_ID`, matches [`GraphVertex::level_id`]).
    pub id: u8,
    /// Level name from the game graph (e.g. `labx8`).
    pub name: String,
    /// Level section name (e.g. `level31`).
    pub section: String,
    /// Global offset of the level in game space.
    pub offset: [f32; 3],
    /// Level GUID.
    pub guid: [u8; 16],
}

/// Parsed `CGameGraph::CHeader`.
#[derive(Debug, Clone, PartialEq)]
pub struct GameGraphHeader {
    /// Graph format version (`XRAI_VERSION_*`, GlobalWar ships 10).
    pub version: u8,
    /// Declared vertex count (`u16` on disk).
    pub vertex_count: u16,
    /// Declared edge count.
    pub edge_count: u32,
    /// Declared death point count (not parsed).
    pub death_point_count: u32,
    /// Graph GUID.
    pub guid: [u8; 16],
    /// Levels in file order.
    pub levels: Vec<GameLevel>,
    /// Byte offset of the vertex array inside the graph stream.
    pub nodes_offset: usize,
}

/// One game graph vertex (`CGameGraph::CGameVertex`).
#[derive(Debug, Clone, PartialEq)]
pub struct GraphVertex {
    /// Position in the level coordinate space.
    pub level_point: [f32; 3],
    /// Position in the global (multi-level) game space.
    pub game_point: [f32; 3],
    /// Id of the level the vertex belongs to.
    pub level_id: u8,
    /// Node id in the level's `level.ai` graph (`level_vertex_id`).
    pub level_vertex_id: u32,
    /// Vertex type bytes (`tVertexTypes[4]`, terrain mask).
    pub vertex_types: [u8; LOCATION_TYPE_COUNT],
    /// Number of outgoing edges.
    pub edge_count: u8,
    /// Number of death points (not parsed).
    pub death_point_count: u8,
}

/// One directed game graph edge with its path distance (metres).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GraphEdge {
    /// Target vertex id.
    pub to: u32,
    /// Path distance in metres (`m_path_distance`).
    pub distance: f32,
}

/// A shortest path found in the game graph.
#[derive(Debug, Clone, PartialEq)]
pub struct GamePath {
    /// Vertex sequence from the source to the destination inclusive.
    pub vertices: Vec<u32>,
    /// Total path distance in metres.
    pub distance: f32,
}

/// Bookkeeping of [`GameGraph::load_from_spawn_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphLoadInfo {
    /// Payload offset of the graph chunk inside `all.spawn`.
    pub chunk_offset: u64,
    /// Declared payload size of the graph chunk.
    pub chunk_size: u64,
    /// Bytes actually read from disk (header + vertices + edges only).
    pub bytes_read: u64,
}

/// Reusable Dijkstra scratch buffers (one per thread / world).
///
/// Reusing the scratch avoids heap allocations in the offline tick.
#[derive(Debug, Clone)]
pub struct PathScratch {
    tree: Option<(u32, std::sync::Arc<()>)>,
    dist: Vec<f32>,
    prev: Vec<u32>,
    heap: BinaryHeap<HeapEntry>,
}

impl PathScratch {
    /// Allocate scratch for a graph with `vertex_count` vertices and
    /// `edge_count` edges (pre-reserves the heap so a run does not grow it).
    pub fn new(vertex_count: usize, edge_count: usize) -> Self {
        Self {
            tree: None,
            dist: vec![f32::INFINITY; vertex_count],
            prev: vec![u32::MAX; vertex_count],
            heap: BinaryHeap::with_capacity(edge_count.saturating_add(vertex_count).max(8)),
        }
    }

    /// Number of vertices the scratch was sized for.
    pub fn vertex_count(&self) -> usize {
        self.dist.len()
    }

    /// Shortest distance to `vertex` from the source of the last run
    /// (`f32::INFINITY` when unreachable or out of range).
    pub fn dist(&self, vertex: u32) -> f32 {
        self.dist.get(vertex as usize).copied().unwrap_or(f32::INFINITY)
    }

    /// Predecessor of `vertex` on the shortest path tree of the last run.
    pub fn prev(&self, vertex: u32) -> Option<u32> {
        let p = *self.prev.get(vertex as usize)?;
        (p != u32::MAX).then_some(p)
    }
}

#[derive(Debug, Clone, Copy)]
struct HeapEntry {
    dist: f32,
    vertex: u32,
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.dist.to_bits() == other.dist.to_bits() && self.vertex == other.vertex
    }
}

impl Eq for HeapEntry {}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap by distance, ties broken by the lower vertex id so the
        // expansion order is deterministic.
        other
            .dist
            .total_cmp(&self.dist)
            .then_with(|| other.vertex.cmp(&self.vertex))
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Parsed X-Ray game graph with CSR adjacency.
#[derive(Debug, Clone)]
pub struct GameGraph {
    // Shared only by immutable clones. A scratch retains the token, so
    // allocator address reuse cannot make a replacement graph match.
    identity: std::sync::Arc<()>,
    header: GameGraphHeader,
    vertices: Vec<GraphVertex>,
    edge_starts: Vec<u32>,
    edges: Vec<GraphEdge>,
}

impl GameGraph {
    /// Parse a complete `CGameGraph` stream (e.g. payload of `all.spawn`
    /// chunk 4). `data` must contain the header, the vertex array and the
    /// edge table; death points and cross tables may follow (not read).
    pub fn parse(data: &[u8]) -> AlifeResult<Self> {
        let mut cursor = Cursor::new(data);
        let header = parse_header(&mut cursor)?;
        let nodes_offset = cursor.position();
        Self::from_header_and_body(header, nodes_offset, data)
    }

    /// Parse the game graph embedded in a whole `.spawn` buffer (chunk 4).
    pub fn from_spawn(data: &[u8]) -> AlifeResult<Self> {
        let (chunks, tail) = read_chunks_lenient(data);
        if let Some(err) = tail {
            return Err(AlifeError::invalid("all.spawn", format!("chunk stream: {err}")));
        }
        let chunk = chunks
            .iter()
            .find(|c| c.id == ALL_SPAWN_GAME_GRAPH_CHUNK)
            .ok_or(AlifeError::MissingChunk {
                context: "all.spawn",
                chunk: ALL_SPAWN_GAME_GRAPH_CHUNK,
            })?;
        if chunk.compressed {
            return Err(AlifeError::invalid("all.spawn", "compressed graph chunk is not supported"));
        }
        Self::parse(&data[chunk.offset..chunk.end()])
    }

    /// Load only the graph part of `all.spawn` from disk: top-level chunk
    /// headers are scanned with seeks and the graph chunk header, vertices
    /// and edges are read (225 KB for GlobalWar instead of the 96 MB chunk).
    pub fn load_from_spawn_file(path: &Path) -> AlifeResult<(Self, GraphLoadInfo)> {
        let io_err = |source: std::io::Error| AlifeError::Io {
            path: path.display().to_string(),
            source,
        };
        let mut file = File::open(path).map_err(io_err)?;
        let file_len = file.metadata().map_err(io_err)?.len();
        // Scan top-level chunk headers.
        let mut pos = 0u64;
        let mut graph_chunk: Option<(u64, u64)> = None;
        while pos + 8 <= file_len {
            file.seek(SeekFrom::Start(pos)).map_err(io_err)?;
            let mut hdr = [0u8; 8];
            file.read_exact(&mut hdr).map_err(io_err)?;
            let id = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
            let size = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as u64;
            let data_off = pos + 8;
            if data_off + size > file_len {
                return Err(AlifeError::truncated(
                    "all.spawn chunk",
                    size as usize,
                    (file_len - data_off) as usize,
                ));
            }
            if id == ALL_SPAWN_GAME_GRAPH_CHUNK {
                graph_chunk = Some((data_off, size));
                break;
            }
            pos = data_off + size;
        }
        let (chunk_offset, chunk_size) = graph_chunk.ok_or(AlifeError::MissingChunk {
            context: "all.spawn",
            chunk: ALL_SPAWN_GAME_GRAPH_CHUNK,
        })?;

        file.seek(SeekFrom::Start(chunk_offset)).map_err(io_err)?;
        let probe_len = (chunk_size as usize).min(HEADER_PROBE_BYTES);
        let mut buf = vec![0u8; probe_len];
        file.read_exact(&mut buf).map_err(io_err)?;
        let mut bytes_read = probe_len as u64;

        // Header from the probe (levels are short Z-strings, 64 KB is plenty).
        let mut cursor = Cursor::new(&buf);
        let header = parse_header(&mut cursor)?;
        let nodes_offset = cursor.position();
        let vc = header.vertex_count as usize;
        let ec = header.edge_count as usize;
        let needed = nodes_offset
            .checked_add(vc * VERTEX_SIZE)
            .and_then(|v| v.checked_add(ec * EDGE_SIZE))
            .ok_or_else(|| AlifeError::invalid("game graph", "vertex/edge sizes overflow"))?;
        if needed > chunk_size as usize {
            return Err(AlifeError::invalid(
                "game graph",
                format!(
                    "header declares {vc} vertices and {ec} edges ({needed} bytes) but chunk is {chunk_size} bytes"
                ),
            ));
        }
        if needed > buf.len() {
            let have = buf.len();
            buf.resize(needed, 0);
            file.seek(SeekFrom::Start(chunk_offset + have as u64)).map_err(io_err)?;
            file.read_exact(&mut buf[have..needed]).map_err(io_err)?;
            bytes_read += (needed - have) as u64;
        }
        let graph = Self::from_header_and_body(header, nodes_offset, &buf)?;
        Ok((
            graph,
            GraphLoadInfo {
                chunk_offset,
                chunk_size,
                bytes_read,
            },
        ))
    }

    fn from_header_and_body(header: GameGraphHeader, nodes_offset: usize, data: &[u8]) -> AlifeResult<Self> {
        let vc = header.vertex_count as usize;
        let ec = header.edge_count as usize;
        let node_block = vc * VERTEX_SIZE;
        let edge_block = ec * EDGE_SIZE;
        let edges_end = nodes_offset
            .checked_add(node_block)
            .and_then(|v| v.checked_add(edge_block))
            .ok_or_else(|| AlifeError::invalid("game graph", "vertex/edge sizes overflow"))?;
        if data.len() < edges_end {
            return Err(AlifeError::truncated(
                "game graph vertices/edges",
                edges_end,
                data.len(),
            ));
        }
        let node_bytes = &data[nodes_offset..nodes_offset + node_block];
        let edge_bytes = &data[nodes_offset + node_block..edges_end];

        // Flat edge table first: validate the raw records.
        let mut flat_edges = Vec::with_capacity(ec);
        for i in 0..ec {
            let b = &edge_bytes[i * EDGE_SIZE..(i + 1) * EDGE_SIZE];
            let to = u16::from_le_bytes(b[0..2].try_into().unwrap()) as u32;
            let distance = f32::from_le_bytes(b[2..6].try_into().unwrap());
            if to as usize >= vc {
                return Err(AlifeError::invalid(
                    "game graph edge",
                    format!("edge {i} points to vertex {to} out of {vc}"),
                ));
            }
            if !distance.is_finite() {
                return Err(AlifeError::invalid(
                    "game graph edge",
                    format!("edge {i} has non-finite distance"),
                ));
            }
            flat_edges.push(GraphEdge { to, distance });
        }

        // Vertices and CSR adjacency.
        let mut vertices = Vec::with_capacity(vc);
        let mut edge_starts = Vec::with_capacity(vc + 1);
        let mut csr = Vec::with_capacity(ec);
        let mut cursor = Cursor::new(node_bytes);
        for v in 0..vc {
            let level_point = cursor.vec3()?;
            let game_point = cursor.vec3()?;
            let packed = cursor.u32()?;
            let level_id = (packed & 0xFF) as u8;
            let level_vertex_id = packed >> 8;
            let types = cursor.read_bytes(LOCATION_TYPE_COUNT)?;
            let mut vertex_types = [0u8; LOCATION_TYPE_COUNT];
            vertex_types.copy_from_slice(types);
            let edge_offset = cursor.u32()? as usize;
            let _death_point_offset = cursor.u32()?;
            let edge_count = cursor.u8()?;
            let death_point_count = cursor.u8()?;

            let rel = edge_offset.checked_sub(node_block).ok_or_else(|| {
                AlifeError::invalid(
                    "game graph vertex",
                    format!("vertex {v} edge_offset {edge_offset} lies inside the vertex array"),
                )
            })?;
            if rel % EDGE_SIZE != 0 {
                return Err(AlifeError::invalid(
                    "game graph vertex",
                    format!("vertex {v} edge_offset {edge_offset} is not edge aligned"),
                ));
            }
            let start = rel / EDGE_SIZE;
            let end = start + edge_count as usize;
            if end > ec {
                return Err(AlifeError::invalid(
                    "game graph vertex",
                    format!(
                        "vertex {v} edges {start}..{end} exceed edge count {ec}"
                    ),
                ));
            }
            edge_starts.push(csr.len() as u32);
            csr.extend_from_slice(&flat_edges[start..end]);
            vertices.push(GraphVertex {
                level_point,
                game_point,
                level_id,
                level_vertex_id,
                vertex_types,
                edge_count,
                death_point_count,
            });
        }
        edge_starts.push(csr.len() as u32);

        Ok(Self {
            identity: Default::default(),
            header,
            vertices,
            edge_starts,
            edges: csr,
        })
    }

    /// Build a synthetic graph from explicit positions and directed edges.
    ///
    /// Useful for tests and for levels that are not part of the global game
    /// graph (the GlobalWar `factory` test map has `graph_point` spawn objects
    /// but no game graph level). Edge distances must be finite and >= 0.
    pub fn from_edges(
        level_id: u8,
        level_name: &str,
        positions: &[[f32; 3]],
        edges: &[(u32, u32, f32)],
    ) -> AlifeResult<Self> {
        if positions.len() > u16::MAX as usize {
            return Err(AlifeError::invalid("game graph", "too many vertices"));
        }
        let vc = positions.len();
        let mut adjacency: Vec<Vec<GraphEdge>> = vec![Vec::new(); vc];
        for &(from, to, distance) in edges {
            if from as usize >= vc || to as usize >= vc {
                return Err(AlifeError::invalid(
                    "game graph",
                    format!("edge {from}->{to} is out of range ({vc} vertices)"),
                ));
            }
            if !distance.is_finite() || distance < 0.0 {
                return Err(AlifeError::invalid(
                    "game graph",
                    format!("edge {from}->{to} has invalid distance {distance}"),
                ));
            }
            adjacency[from as usize].push(GraphEdge { to, distance });
        }
        let vertices: Vec<GraphVertex> = positions
            .iter()
            .enumerate()
            .map(|(i, &p)| GraphVertex {
                level_point: p,
                game_point: p,
                level_id,
                level_vertex_id: i as u32,
                vertex_types: [0; LOCATION_TYPE_COUNT],
                edge_count: adjacency[i].len() as u8,
                death_point_count: 0,
            })
            .collect();
        let mut edge_starts = Vec::with_capacity(vc + 1);
        let mut csr = Vec::new();
        for list in &adjacency {
            edge_starts.push(csr.len() as u32);
            csr.extend_from_slice(list);
        }
        edge_starts.push(csr.len() as u32);
        let header = GameGraphHeader {
            version: 10,
            vertex_count: vc as u16,
            edge_count: csr.len() as u32,
            death_point_count: 0,
            guid: [0; 16],
            levels: vec![GameLevel {
                id: level_id,
                name: level_name.to_string(),
                section: format!("level{level_id:02}"),
                offset: [0.0; 3],
                guid: [0; 16],
            }],
            nodes_offset: 0,
        };
        Ok(Self {
            identity: Default::default(),
            header,
            vertices,
            edge_starts,
            edges: csr,
        })
    }

    /// Build a deterministic local graph from points by connecting every
    /// point to its `neighbors` nearest neighbours (symmetrised, Euclidean
    /// distance). Real `graph_point` positions with synthetic edges — used
    /// for levels absent from the global game graph (`factory`).
    pub fn from_level_points(points: &[[f32; 3]], neighbors: usize) -> AlifeResult<Self> {
        let n = points.len();
        let k = neighbors.clamp(1, n.saturating_sub(1).max(1));
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        for i in 0..n {
            let mut best: Vec<(f32, usize)> = Vec::with_capacity(n.saturating_sub(1));
            for j in 0..n {
                if i == j {
                    continue;
                }
                let d = dist_sq(points[i], points[j]);
                best.push((d, j));
            }
            best.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            for &(_, j) in best.iter().take(k) {
                let (a, b) = if i < j { (i as u32, j as u32) } else { (j as u32, i as u32) };
                pairs.push((a, b));
            }
        }
        pairs.sort_unstable();
        pairs.dedup();
        let mut edges: Vec<(u32, u32, f32)> = Vec::with_capacity(pairs.len() * 2);
        for (a, b) in pairs {
            let d = dist_sq(points[a as usize], points[b as usize]).sqrt();
            edges.push((a, b, d));
            edges.push((b, a, d));
        }
        Self::from_edges(0, "local", points, &edges)
    }

    /// Parsed header.
    pub fn header(&self) -> &GameGraphHeader {
        &self.header
    }

    /// Graph format version.
    pub fn version(&self) -> u8 {
        self.header.version
    }

    /// Number of vertices.
    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }

    /// Number of edges (directed).
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Declared death point count from the header (death points are not
    /// stored by this reader).
    pub fn death_point_count(&self) -> u32 {
        self.header.death_point_count
    }

    /// All vertices in id order.
    pub fn vertices(&self) -> &[GraphVertex] {
        &self.vertices
    }

    /// One vertex by id.
    pub fn vertex(&self, id: u32) -> Option<&GraphVertex> {
        self.vertices.get(id as usize)
    }

    /// All outgoing edges in CSR order (vertex id order, then file order).
    pub fn edges(&self) -> &[GraphEdge] {
        &self.edges
    }

    /// Outgoing edges of a vertex.
    pub fn neighbors(&self, vertex: u32) -> &[GraphEdge] {
        let Some(&[start, end]) = self.edge_starts.get(vertex as usize..).and_then(|s| s.first_chunk::<2>()) else {
            return &[];
        };
        &self.edges[start as usize..end as usize]
    }

    /// All header levels.
    pub fn levels(&self) -> &[GameLevel] {
        &self.header.levels
    }

    /// Level entry by id.
    pub fn level(&self, id: u8) -> Option<&GameLevel> {
        self.header.levels.iter().find(|l| l.id == id)
    }

    /// Level entry by name or section (ASCII case-insensitive).
    pub fn level_by_name(&self, name: &str) -> Option<&GameLevel> {
        self.header
            .levels
            .iter()
            .find(|l| l.name.eq_ignore_ascii_case(name) || l.section.eq_ignore_ascii_case(name))
    }

    /// Distance of the direct edge `from -> to`, if present (first match).
    pub fn edge_distance(&self, from: u32, to: u32) -> Option<f32> {
        self.neighbors(from).iter().find(|e| e.to == to).map(|e| e.distance)
    }

    /// Closest vertex to `position` among vertices of `level_id`
    /// (Euclidean, 3D, ties broken by the lower vertex id).
    pub fn nearest_vertex(&self, position: [f32; 3], level_id: u8) -> Option<u32> {
        let mut best: Option<(f32, u32)> = None;
        for (i, v) in self.vertices.iter().enumerate() {
            if v.level_id != level_id {
                continue;
            }
            let d = dist_sq(v.level_point, position);
            let id = i as u32;
            match best {
                None => best = Some((d, id)),
                Some((bd, bid)) => {
                    if d < bd || (d == bd && id < bid) {
                        best = Some((d, id));
                    }
                }
            }
        }
        best.map(|(_, id)| id)
    }

    /// Run Dijkstra from `from` into `scratch` (no allocations once the
    /// scratch is warm). Deterministic: ties are expanded by lower vertex id.
    pub fn dijkstra(&self, from: u32, scratch: &mut PathScratch) {
        let n = self.vertices.len();
        if scratch.dist.len() != n {
            *scratch = PathScratch::new(n, self.edges.len());
        }
        scratch.dist.fill(f32::INFINITY);
        scratch.prev.fill(u32::MAX);
        scratch.heap.clear();
        scratch.tree = None;
        if from as usize >= n {
            return;
        }
        scratch.tree = Some((from, self.identity.clone()));
        scratch.dist[from as usize] = 0.0;
        scratch.heap.push(HeapEntry {
            dist: 0.0,
            vertex: from,
        });
        while let Some(HeapEntry { dist, vertex }) = scratch.heap.pop() {
            if dist > scratch.dist[vertex as usize] {
                continue;
            }
            let start = self.edge_starts[vertex as usize] as usize;
            let end = self.edge_starts[vertex as usize + 1] as usize;
            for edge in &self.edges[start..end] {
                let nd = dist + edge.distance;
                let slot = &mut scratch.dist[edge.to as usize];
                if nd < *slot {
                    *slot = nd;
                    scratch.prev[edge.to as usize] = vertex;
                    scratch.heap.push(HeapEntry {
                        dist: nd,
                        vertex: edge.to,
                    });
                }
            }
        }
    }

    /// Reconstruct the path from `from` to `to` from the last
    /// [`GameGraph::dijkstra`] run on `scratch` into `out` (cleared first).
    /// Returns the path distance, or `None` when `to` is unreachable.
    pub fn path_from_scratch(
        &self,
        from: u32,
        to: u32,
        scratch: &PathScratch,
        out: &mut Vec<u32>,
    ) -> Option<f32> {
        let n = self.vertices.len();
        out.clear();
        let (source, identity) = scratch.tree.as_ref()?;
        if *source != from || !std::sync::Arc::ptr_eq(identity, &self.identity)
            || from as usize >= n || to as usize >= n || scratch.dist.len() != n
        {
            return None;
        }
        let distance = scratch.dist[to as usize];
        if !distance.is_finite() {
            return None;
        }
        let mut cur = to;
        out.push(cur);
        while cur != from {
            let p = scratch.prev[cur as usize];
            if p == u32::MAX || p as usize >= n || out.len() > n {
                out.clear();
                return None;
            }
            out.push(p);
            cur = p;
        }
        out.reverse();
        Some(distance)
    }

    /// Shortest path between two vertices (Dijkstra, directed edges).
    ///
    /// Equal `from`/`to` gives a one-vertex path with distance `0.0`.
    /// Out-of-range ids and unreachable destinations return `None`.
    pub fn shortest_path(&self, from: u32, to: u32) -> Option<GamePath> {
        if from as usize >= self.vertices.len() || to as usize >= self.vertices.len() {
            return None;
        }
        let mut scratch = PathScratch::new(self.vertices.len(), self.edges.len());
        self.dijkstra(from, &mut scratch);
        let mut vertices = Vec::new();
        let distance = self.path_from_scratch(from, to, &scratch, &mut vertices)?;
        Some(GamePath { vertices, distance })
    }

    /// Shortest path distance between two vertices.
    pub fn shortest_path_distance(&self, from: u32, to: u32) -> Option<f32> {
        self.shortest_path(from, to).map(|p| p.distance)
    }

    /// Extract the sub-graph of one level: only vertices of `level_id` and
    /// edges whose target stays on the same level (cross-level transitions
    /// are dropped). Returns the sub-graph and the local -> global vertex id
    /// map, or `None` when the level has no vertices in this graph.
    pub fn level_subgraph(&self, level_id: u8) -> Option<(GameGraph, Vec<u32>)> {
        let mut map = vec![u32::MAX; self.vertices.len()];
        let mut global_ids = Vec::new();
        let mut vertices = Vec::new();
        for (i, v) in self.vertices.iter().enumerate() {
            if v.level_id == level_id {
                map[i] = vertices.len() as u32;
                global_ids.push(i as u32);
                vertices.push(v.clone());
            }
        }
        if vertices.is_empty() {
            return None;
        }
        let mut edge_starts = Vec::with_capacity(vertices.len() + 1);
        let mut csr = Vec::new();
        for &gid in &global_ids {
            edge_starts.push(csr.len() as u32);
            for e in self.neighbors(gid) {
                let local_to = map[e.to as usize];
                if local_to != u32::MAX {
                    csr.push(GraphEdge {
                        to: local_to,
                        distance: e.distance,
                    });
                }
            }
        }
        edge_starts.push(csr.len() as u32);
        // Refresh per-vertex edge_count to the intra-level degree.
        for (local, v) in vertices.iter_mut().enumerate() {
            v.edge_count = (edge_starts[local + 1] - edge_starts[local]) as u8;
        }
        let mut header = self.header.clone();
        header.levels.retain(|l| l.id == level_id);
        header.vertex_count = vertices.len() as u16;
        header.edge_count = csr.len() as u32;
        header.death_point_count = 0;
        Some((
            GameGraph {
                identity: Default::default(),
                header,
                vertices,
                edge_starts,
                edges: csr,
            },
            global_ids,
        ))
    }

    /// Level ids actually present among vertices, ascending.
    pub fn vertex_level_ids(&self) -> Vec<u8> {
        let mut ids: Vec<u8> = self.vertices.iter().map(|v| v.level_id).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    /// Centroid of the bounding box of the vertices of `level_id` (or of all
    /// vertices when the level has none).
    pub fn level_bounds_center(&self, level_id: u8) -> Option<[f32; 3]> {
        let mut min = [f32::INFINITY; 3];
        let mut max = [f32::NEG_INFINITY; 3];
        let mut any = false;
        for v in &self.vertices {
            if v.level_id != level_id {
                continue;
            }
            any = true;
            for a in 0..3 {
                min[a] = min[a].min(v.level_point[a]);
                max[a] = max[a].max(v.level_point[a]);
            }
        }
        if !any {
            for v in &self.vertices {
                for a in 0..3 {
                    min[a] = min[a].min(v.level_point[a]);
                    max[a] = max[a].max(v.level_point[a]);
                }
                any = true;
            }
        }
        any.then(|| [(min[0] + max[0]) * 0.5, (min[1] + max[1]) * 0.5, (min[2] + max[2]) * 0.5])
    }
}

/// Parse only the `CGameGraph` header from a cursor positioned at the start of
/// the graph stream (used both for full parsing and for the disk probe).
pub(crate) fn parse_header(cursor: &mut Cursor<'_>) -> AlifeResult<GameGraphHeader> {
    let version = cursor.u8()?;
    let vertex_count = cursor.u16()?;
    let edge_count = cursor.u32()?;
    let death_point_count = cursor.u32()?;
    let guid_bytes = cursor.read_bytes(16)?;
    let mut guid = [0u8; 16];
    guid.copy_from_slice(guid_bytes);
    let level_count = cursor.u8()?;
    let mut levels = Vec::with_capacity(level_count as usize);
    for _ in 0..level_count {
        let name = cursor.string_z()?;
        let offset = cursor.vec3()?;
        let id = cursor.u8()?;
        let section = cursor.string_z()?;
        let g = cursor.read_bytes(16)?;
        let mut lguid = [0u8; 16];
        lguid.copy_from_slice(g);
        levels.push(GameLevel {
            id,
            name,
            section,
            offset,
            guid: lguid,
        });
    }
    Ok(GameGraphHeader {
        version,
        vertex_count,
        edge_count,
        death_point_count,
        guid,
        levels,
        nodes_offset: cursor.position(),
    })
}

fn dist_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = a[0] - b[0];
    let dy = a[1] - b[1];
    let dz = a[2] - b[2];
    dx * dx + dy * dy + dz * dz
}

#[test]
fn route_tree_is_bound_to_source_and_graph_and_failure_clears_output() {
    let make = |distance| GameGraph::from_edges(
        0, "test", &[[0.; 3]; 4], &[(0, 1, distance), (1, 2, 1.)],
    ).unwrap();
    let graph = make(2.);
    let other = make(7.);
    let mut scratch = PathScratch::new(0, 0);
    let mut out = vec![99];
    assert!(graph.path_from_scratch(0, 2, &scratch, &mut out).is_none());
    assert!(out.is_empty());
    graph.dijkstra(0, &mut scratch);
    assert_eq!(graph.clone().path_from_scratch(0, 2, &scratch, &mut out), Some(3.));
    assert_eq!(out, [0, 1, 2]);
    for (g, a, b) in [(&other, 0, 2), (&graph, 1, 2), (&graph, 0, 3), (&graph, 0, 4)] {
        out.push(99);
        assert!(g.path_from_scratch(a, b, &scratch, &mut out).is_none());
        assert!(out.is_empty());
    }
    for id in [4, u32::MAX] {
        assert!(graph.neighbors(id).is_empty());
        assert_eq!(graph.edge_distance(id, 0), None);
        graph.dijkstra(id, &mut scratch);
        assert!(graph.path_from_scratch(0, 0, &scratch, &mut out).is_none());
    }
}
