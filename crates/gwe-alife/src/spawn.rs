//! X-Ray spawn files: `all.spawn` (global) and `levels/<level>/level.spawn`.
//!
//! # Global `all.spawn`
//!
//! Top-level chunk stream (`xrGame/alife_spawn_registry.cpp`):
//!
//! | chunk | content |
//! |---|---|
//! | 0 | `CALifeSpawnHeader` (44 B): `u32 version`, `guid[16]`, `graph_guid[16]`, `u32 object_count`, `u32 level_count` |
//! | 1 | spawn graph (`CGraphAbstractSerialize<CServerEntityWrapper*, float, _SPAWN_ID>`) |
//! | 2 | artefact spawn positions |
//! | 3 | patrol paths |
//! | 4 | embedded `CGameGraph` (see [`crate::game_graph`]) |
//!
//! Chunk 1 is a chunk stream: sub-chunk 0 holds the vertex count, sub-chunk 1
//! holds one chunk per vertex (`id` = vertex index): inner chunk 0 = `u16`
//! spawn id, inner chunk 1 = `CServerEntityWrapper` stream (chunk 0 = spawn
//! packet, chunk 1 = update packet). Sub-chunk 2 holds the spawn-graph edges.
//!
//! The spawn packet (`CSE_Abstract::Spawn_Write`, `xrServer_Object_Base.cpp`)
//! starts with: `u16 M_SPAWN (1)`, Z-string `section`, Z-string `name`,
//! `u8 game_id`, `u8 rp`, `vec3 position`, `vec3 angle`, `u16 respawn_time`,
//! `u16 id`, `u16 parent_id`, `u16 phantom_id`, `u16 flags`, and when
//! `flags & (1 << 5)` (`M_SPAWN_VERSION`) is set, `u16 version`. The
//! class-specific tail is not needed for the ALife world model and is
//! ignored.
//!
//! # Per-level `level.spawn`
//!
//! Not chunk-id keyed: a flat sequence of `[u32 entity_index][u32 size]`
//! followed directly by the spawn packet (`size` bytes, no wrapper chunks
//! and no update packet).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use gwe_assets_xray::chunk::{read_chunks_lenient, Cursor};

use crate::error::{AlifeError, AlifeResult};

/// Packet id of a spawn packet (`M_SPAWN`, `xrMessages.h`).
pub const M_SPAWN: u16 = 1;
/// Spawn flags bit: a `u16` version field follows the flags (`M_SPAWN_VERSION`).
pub const M_SPAWN_VERSION: u16 = 1 << 5;
/// `all.spawn` chunk 0: `CALifeSpawnHeader`.
pub const ALL_SPAWN_HEADER_CHUNK: u32 = 0;
/// `all.spawn` chunk 1: spawn graph with all object spawn packets.
pub const ALL_SPAWN_OBJECTS_CHUNK: u32 = 1;
/// `all.spawn` chunk 2: artefact spawn positions.
pub const ALL_SPAWN_ARTEFACT_CHUNK: u32 = 2;
/// `all.spawn` chunk 3: patrol paths.
pub const ALL_SPAWN_PATROL_CHUNK: u32 = 3;
/// `all.spawn` chunk 4: embedded `CGameGraph`.
pub const ALL_SPAWN_GAME_GRAPH_CHUNK: u32 = 4;
/// Section of a smart terrain object.
pub const SMART_TERRAIN_SECTION: &str = "smart_terrain";
/// Section of a game graph anchor object placed in `level.spawn`.
pub const GRAPH_POINT_SECTION: &str = "graph_point";

/// Parsed `CALifeSpawnHeader` of `all.spawn` (chunk 0).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnHeader {
    /// Spawn format version (`XRAI_VERSION`, GlobalWar ships 10).
    pub version: u32,
    /// Spawn GUID.
    pub guid: [u8; 16],
    /// GUID of the embedded game graph.
    pub graph_guid: [u8; 16],
    /// Declared number of spawn objects.
    pub object_count: u32,
    /// Declared number of levels.
    pub level_count: u32,
}

impl SpawnHeader {
    /// Parse the 44-byte header payload.
    pub fn parse(data: &[u8]) -> AlifeResult<Self> {
        let mut c = Cursor::new(data);
        let version = c.u32()?;
        let mut guid = [0u8; 16];
        guid.copy_from_slice(c.read_bytes(16)?);
        let mut graph_guid = [0u8; 16];
        graph_guid.copy_from_slice(c.read_bytes(16)?);
        let object_count = c.u32()?;
        let level_count = c.u32()?;
        Ok(Self {
            version,
            guid,
            graph_guid,
            object_count,
            level_count,
        })
    }
}

/// One spawn object with the fields stored in the common spawn packet head.
#[derive(Debug, Clone, PartialEq)]
pub struct SpawnObject {
    /// Spawn id: `_SPAWN_ID` vertex id in `all.spawn`, entity chunk index in
    /// `level.spawn`.
    pub spawn_id: u32,
    /// Object id from the spawn packet (`_OBJECT_ID`; `0xFFFF` for objects
    /// that are not ALife dynamic objects).
    pub id: u16,
    /// Parent object id (`0xFFFF` = none; inventory items point to the box /
    /// owner).
    pub parent: u16,
    /// Section name (`s_name`, configuration section of the entity).
    pub section: String,
    /// Spawn name / `name_replace` (e.g. smart terrain name, model path).
    pub name: String,
    /// World position.
    pub position: [f32; 3],
    /// World angles (Euler, radians).
    pub angle: [f32; 3],
    /// Respawn time field of the spawn packet.
    pub respawn_time: u16,
    /// Spawn flags (`s_flags`).
    pub flags: u16,
    /// Spawn packet version (`m_wVersion`, 0 when the flag is not set).
    pub version: u16,
}

impl SpawnObject {
    /// Whether this object is a smart terrain zone.
    pub fn is_smart_terrain(&self) -> bool {
        self.section.eq_ignore_ascii_case(SMART_TERRAIN_SECTION)
    }

    /// Whether this object is a game graph anchor (`graph_point`).
    pub fn is_graph_point(&self) -> bool {
        self.section.eq_ignore_ascii_case(GRAPH_POINT_SECTION)
    }
}

/// Parsed `.spawn` file contents.
#[derive(Debug, Clone, Default)]
pub struct SpawnFile {
    /// Header (`Some` only for global `all.spawn`).
    pub header: Option<SpawnHeader>,
    /// Spawn objects in file order.
    pub objects: Vec<SpawnObject>,
    /// Non-fatal inconsistencies found while parsing.
    pub warnings: Vec<String>,
}

impl SpawnFile {
    /// Parse per-level `level.spawn` (flat `[id][size][packet]` list).
    pub fn parse_level_spawn(data: &[u8]) -> AlifeResult<Self> {
        let mut out = SpawnFile::default();
        let (chunks, tail) = read_chunks_lenient(data);
        if let Some(err) = tail {
            out.warnings.push(format!("level.spawn: {err}"));
        }
        out.objects.reserve(chunks.len());
        for ch in chunks {
            if ch.compressed {
                out.warnings.push(format!("skipped compressed chunk {}", ch.id));
                continue;
            }
            let payload = &data[ch.offset..ch.end()];
            let obj = parse_packet(payload, ch.id)?;
            out.objects.push(obj);
        }
        Ok(out)
    }

    /// Parse a whole global `all.spawn` buffer (header chunk 0 + spawn graph
    /// chunk 1; chunks 2..4 are not parsed here).
    pub fn parse_all_spawn(data: &[u8]) -> AlifeResult<Self> {
        let (chunks, tail) = read_chunks_lenient(data);
        let mut out = SpawnFile::default();
        if let Some(err) = tail {
            out.warnings.push(format!("all.spawn: {err}"));
        }
        let header_chunk = chunks
            .iter()
            .find(|c| c.id == ALL_SPAWN_HEADER_CHUNK)
            .ok_or(AlifeError::MissingChunk {
                context: "all.spawn",
                chunk: ALL_SPAWN_HEADER_CHUNK,
            })?;
        if header_chunk.compressed {
            return Err(AlifeError::invalid("all.spawn header", "compressed chunk is not supported"));
        }
        out.header = Some(SpawnHeader::parse(&data[header_chunk.offset..header_chunk.end()])?);
        let obj_chunk = chunks
            .iter()
            .find(|c| c.id == ALL_SPAWN_OBJECTS_CHUNK)
            .ok_or(AlifeError::MissingChunk {
                context: "all.spawn",
                chunk: ALL_SPAWN_OBJECTS_CHUNK,
            })?;
        if obj_chunk.compressed {
            return Err(AlifeError::invalid("all.spawn objects", "compressed chunk is not supported"));
        }
        let objects = parse_spawn_graph(&data[obj_chunk.offset..obj_chunk.end()])?;
        out.objects = objects;
        Ok(out)
    }

    /// Read only the header and spawn graph of a global `all.spawn` from
    /// disk (skips the patrol paths and the 96 MB game graph chunk with
    /// seeks; reads the header and the spawn graph chunk only).
    pub fn load_all_spawn_file(path: &Path) -> AlifeResult<Self> {
        let io_err = |source: std::io::Error| AlifeError::Io {
            path: path.display().to_string(),
            source,
        };
        let mut file = File::open(path).map_err(io_err)?;
        let file_len = file.metadata().map_err(io_err)?.len();
        let mut pos = 0u64;
        let mut header: Option<SpawnHeader> = None;
        let mut objects: Option<Vec<SpawnObject>> = None;
        while pos + 8 <= file_len && (header.is_none() || objects.is_none()) {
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
            if id == ALL_SPAWN_HEADER_CHUNK {
                let mut buf = vec![0u8; size as usize];
                file.read_exact(&mut buf).map_err(io_err)?;
                header = Some(SpawnHeader::parse(&buf)?);
            } else if id == ALL_SPAWN_OBJECTS_CHUNK {
                let mut buf = vec![0u8; size as usize];
                file.read_exact(&mut buf).map_err(io_err)?;
                objects = Some(parse_spawn_graph(&buf)?);
            }
            pos = data_off + size;
        }
        let header = header.ok_or(AlifeError::MissingChunk {
            context: "all.spawn",
            chunk: ALL_SPAWN_HEADER_CHUNK,
        })?;
        let objects = objects.ok_or(AlifeError::MissingChunk {
            context: "all.spawn",
            chunk: ALL_SPAWN_OBJECTS_CHUNK,
        })?;
        Ok(SpawnFile {
            header: Some(header),
            objects,
            warnings: Vec::new(),
        })
    }

    /// Ascending iterator over objects of a section (ASCII case-insensitive).
    pub fn objects_in_section<'a>(&'a self, section: &'a str) -> impl Iterator<Item = &'a SpawnObject> + 'a {
        self.objects
            .iter()
            .filter(move |o| o.section.eq_ignore_ascii_case(section))
    }

    /// Number of objects of a section (ASCII case-insensitive).
    pub fn count_section(&self, section: &str) -> usize {
        self.objects_in_section(section).count()
    }

    /// Number of distinct section names.
    pub fn distinct_sections(&self) -> usize {
        self.section_counts().len()
    }

    /// Object counts grouped by section name (BTreeMap: deterministic order).
    pub fn section_counts(&self) -> BTreeMap<String, usize> {
        let mut map = BTreeMap::new();
        for o in &self.objects {
            *map.entry(o.section.clone()).or_insert(0) += 1;
        }
        map
    }

    /// Find the first smart terrain object with the given name
    /// (ASCII case-insensitive).
    pub fn smart_terrain(&self, name: &str) -> Option<&SpawnObject> {
        self.objects
            .iter()
            .find(|o| o.is_smart_terrain() && o.name.eq_ignore_ascii_case(name))
    }
}

/// Parse the spawn graph chunk (`all.spawn` chunk 1) into objects.
fn parse_spawn_graph(payload: &[u8]) -> AlifeResult<Vec<SpawnObject>> {
    let (subs, tail) = read_chunks_lenient(payload);
    if let Some(err) = tail {
        // Not fatal: the vertex stream is still readable.
        let _ = err;
    }
    let vertex_stream = subs
        .iter()
        .find(|c| c.id == 1 && !c.compressed)
        .map(|c| &payload[c.offset..c.end()])
        .ok_or(AlifeError::MissingChunk {
            context: "spawn graph",
            chunk: 1,
        })?;
    let (vertices, _) = read_chunks_lenient(vertex_stream);
    let mut objects = Vec::with_capacity(vertices.len());
    for vch in vertices {
        if vch.compressed {
            return Err(AlifeError::invalid(
                "spawn graph vertex",
                format!("vertex chunk {} is compressed", vch.id),
            ));
        }
        let vpayload = &vertex_stream[vch.offset..vch.end()];
        let (inner, _) = read_chunks_lenient(vpayload);
        let mut spawn_id: Option<u32> = None;
        let mut wrapper: Option<&[u8]> = None;
        for c in inner {
            if c.compressed {
                continue;
            }
            match c.id {
                0 => {
                    let bytes = &vpayload[c.offset..c.end()];
                    let mut cur = Cursor::new(bytes);
                    spawn_id = Some(cur.u16()? as u32);
                }
                1 => wrapper = Some(&vpayload[c.offset..c.end()]),
                _ => {}
            }
        }
        let spawn_id = spawn_id.ok_or_else(|| {
            AlifeError::invalid("spawn graph vertex", format!("vertex chunk {} has no id", vch.id))
        })?;
        let wrapper = wrapper.ok_or_else(|| {
            AlifeError::invalid("spawn graph vertex", format!("vertex {spawn_id} has no entity chunk"))
        })?;
        let (wchunks, _) = read_chunks_lenient(wrapper);
        let spawn_chunk = wchunks
            .iter()
            .find(|c| c.id == 0 && !c.compressed)
            .ok_or_else(|| {
                AlifeError::invalid(
                    "spawn graph vertex",
                    format!("vertex {spawn_id} has no spawn packet chunk"),
                )
            })?;
        let chunk_bytes = &wrapper[spawn_chunk.offset..spawn_chunk.end()];
        let mut cur = Cursor::new(chunk_bytes);
        let packet_len = cur.u16()? as usize;
        let packet = cur.read_bytes(packet_len)?;
        objects.push(parse_packet(packet, spawn_id)?);
    }
    Ok(objects)
}

/// Parse one spawn packet (`CSE_Abstract::Spawn_Write` common head).
fn parse_packet(packet: &[u8], spawn_id: u32) -> AlifeResult<SpawnObject> {
    let mut c = Cursor::new(packet);
    let m = c.u16()?;
    if m != M_SPAWN {
        return Err(AlifeError::invalid(
            "spawn packet",
            format!("object {spawn_id}: packet id {m} != M_SPAWN ({M_SPAWN})"),
        ));
    }
    let section = c.string_z()?;
    let name = c.string_z()?;
    let _game_id = c.u8()?;
    let _rp = c.u8()?;
    let position = c.vec3()?;
    let angle = c.vec3()?;
    let respawn_time = c.u16()?;
    let id = c.u16()?;
    let parent = c.u16()?;
    let _phantom = c.u16()?;
    let flags = c.u16()?;
    let version = if flags & M_SPAWN_VERSION != 0 && c.remaining() >= 2 {
        c.u16()?
    } else {
        0
    };
    Ok(SpawnObject {
        spawn_id,
        id,
        parent,
        section,
        name,
        position,
        angle,
        respawn_time,
        flags,
        version,
    })
}
