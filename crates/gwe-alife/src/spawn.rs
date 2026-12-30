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
//! `flags & (1 << 5)` (`M_SPAWN_VERSION`) is set, `u16 version`.
//!
//! # Story ids
//!
//! The state of a `CSE_ALifeObject` (`STATE_Write` of
//! `xrServer_Objects_ALife.cpp`) stores the numeric `story_id` of the object;
//! its head is `u16 graph_id`, `f32 distance`, `u32 direct_control`,
//! `u32 node_id`, `u32 flags`, Z-string `ini_string` (the object spawn ini,
//! `se_obj:spawn_ini()`), `u32 story_id` (`version > 61`) and
//! `u32 spawn_story_id` (`version > 111`). `INVALID_STORY_ID` (`u32::MAX`)
//! means "no story id". Classes that are not derived from `CSE_ALifeObject`
//! (`graph_point` = `CSE_ALifeGraphPoint`) have a completely different state
//! head and no story id; those packets are recognised and skipped.
//!
//! GlobalWar keeps its story ids as **strings** (`scripts/story_objects.script`:
//! `[story_object]` section of the object spawn ini, `story_id = <name>` or a
//! bare `<name>` line; a section's `story_id = <name>` config key is the other
//! source, it is not read here). [`SpawnObject::story_name`] holds that string,
//! [`SpawnObject::story_id`] and [`SpawnObject::spawn_story_id`] hold the numeric
//! state ids, and [`SpawnFile::story_objects`], [`SpawnFile::story_object`],
//! [`SpawnFile::story_object_by_id`] and [`crate::story::StoryIndex`] index them.
//!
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

use gwe_assets_xray::chunk::{read_chunks_bounded, Cursor};

const MAX_SPAWN_BYTES: u64 = 512 * 1024 * 1024;
const MAX_GRAPH_BYTES: usize = 128 * 1024 * 1024;
const MAX_RECORDS: usize = 131_072;
const MAX_TABLES: usize = 4096;

fn check_size(size: u64) -> AlifeResult<()> {
    if size > MAX_SPAWN_BYTES {
        return Err(AlifeError::invalid("spawn file", format!("{size} bytes exceeds 512 MiB")));
    }
    Ok(())
}

fn check_table(id: u32, size: usize) -> AlifeResult<()> {
    if id == ALL_SPAWN_HEADER_CHUNK && size != 44 {
        return Err(AlifeError::invalid("all.spawn header", format!("expected 44 bytes, found {size}")));
    }
    if id == ALL_SPAWN_OBJECTS_CHUNK && size > MAX_GRAPH_BYTES {
        return Err(AlifeError::invalid("all.spawn objects", format!("graph exceeds 128 MiB ({size} bytes)")));
    }
    Ok(())
}

fn check_count(header: &SpawnHeader, actual: usize) -> AlifeResult<()> {
    if header.object_count as usize != actual {
        return Err(AlifeError::invalid("all.spawn", format!("declared {} objects, found {actual}", header.object_count)));
    }
    Ok(())
}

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
/// `m_story_id` value meaning "no story id" (`INVALID_STORY_ID`).
pub const INVALID_STORY_ID: u32 = u32::MAX;
/// Section name of the story id block in an object spawn ini
/// (`scripts/story_objects.script`).
pub const STORY_OBJECT_SECTION: &str = "story_object";

/// Object state version from which `CSE_ALifeObject` writes the numeric
/// `m_story_id` (`CSE_ALifeObject::STATE_Read`, `m_wVersion > 61`).
pub const STATE_STORY_ID_VERSION: u16 = 61;
/// Object state version from which the numeric `m_spawn_story_id` follows
/// (`CSE_ALifeObject::STATE_Read`, `m_wVersion > 111`); from the same version
/// on the state size field directly follows `m_tSpawnID`.
pub const STATE_SPAWN_STORY_ID_VERSION: u16 = 111;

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
        if object_count as usize > MAX_RECORDS {
            return Err(AlifeError::invalid("all.spawn header", format!("object count {object_count} exceeds {MAX_RECORDS}")));
        }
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
    /// Global game vertex from the ALife state, if assigned.
    pub game_vertex: Option<u16>,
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
    /// Numeric story id of the object state (`m_story_id`); `None` when
    /// `INVALID_STORY_ID` or the packet carries no ALife object state.
    pub story_id: Option<u32>,
    /// Numeric spawn story id of the object state (`m_spawn_story_id`); `None`
    /// when `INVALID_STORY_ID`.
    pub spawn_story_id: Option<u32>,
    /// String story id of the `[story_object]` section of the object spawn ini
    /// (`scripts/story_objects.script`, GlobalWar style).
    pub story_name: Option<String>,
    /// Object spawn INI for a potential interactive door.
    pub door_ini: Option<String>,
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

/// Candidate custom-zone state from a local v128 spawn packet.
#[derive(Clone, Debug)]
pub struct ZoneGeometry {
    /// Local trigger shapes as compiled by the level editor.
    pub shapes: Vec<TriggerShape>,
    /// Spawn fallback when the section provides no max_start_power.
    pub max_power: f32,
    /// Timed activation interval in seconds, zero for always enabled.
    pub enabled_seconds: u32,
    /// Timed deactivation interval in seconds.
    pub disabled_seconds: u32,
    /// Activation offset in seconds.
    pub offset_seconds: u32,
}

/// Parsed `.spawn` file contents.
#[derive(Debug, Clone, Default)]
pub struct SpawnFile {
    /// Header (`Some` only for global `all.spawn`).
    pub header: Option<SpawnHeader>,
    /// Spawn objects in file order.
    pub objects: Vec<SpawnObject>,
    /// Typed GlobalWar v128 transition records, indexed by spawn id within this file.
    pub transitions: Vec<Transition>,
    /// Candidate zone geometry keyed by local spawn id. Resolve the section class before use.
    pub zone_geometry: std::collections::BTreeMap<u32, ZoneGeometry>,
    /// Non-fatal inconsistencies found while parsing.
    pub warnings: Vec<String>,
}

impl SpawnFile {
    /// Parse per-level `level.spawn` (flat `[id][size][packet]` list).
    pub fn parse_level_spawn(data: &[u8]) -> AlifeResult<Self> {
        let mut out = SpawnFile::default();
        check_size(data.len() as u64)?;
        let chunks = read_chunks_bounded(data, MAX_RECORDS)
            .map_err(|e| AlifeError::invalid("level.spawn", e.to_string()))?;
        out.objects.reserve(chunks.len());
        for ch in chunks {
            if ch.compressed {
                out.warnings.push(format!("skipped compressed chunk {}", ch.id));
                continue;
            }
            let payload = &data[ch.offset..ch.end()];
            let obj = parse_packet(payload, ch.id, &mut out.transitions, Some(&mut out.zone_geometry))?;
            out.objects.push(obj);
        }
        Ok(out)
    }

    /// Parse a whole global `all.spawn` buffer (header chunk 0 + spawn graph
    /// chunk 1; chunks 2..4 are not parsed here).
    pub fn parse_all_spawn(data: &[u8]) -> AlifeResult<Self> {
        check_size(data.len() as u64)?;
        let chunks = read_chunks_bounded(data, MAX_TABLES)
            .map_err(|e| AlifeError::invalid("all.spawn", e.to_string()))?;
        for id in [ALL_SPAWN_HEADER_CHUNK, ALL_SPAWN_OBJECTS_CHUNK] {
            if chunks.iter().filter(|ch| ch.id == id).count() > 1 {
                return Err(AlifeError::invalid("all.spawn", format!("duplicate chunk {id}")));
            }
        }
        let mut out = SpawnFile::default();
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
        check_table(header_chunk.id, header_chunk.size)?;
        let header = SpawnHeader::parse(&data[header_chunk.offset..header_chunk.end()])?;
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
        check_table(obj_chunk.id, obj_chunk.size)?;
        let objects = parse_spawn_graph(&data[obj_chunk.offset..obj_chunk.end()], &mut out.transitions)?;
        check_count(&header, objects.len())?;
        out.header = Some(header);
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
        check_size(file_len)?;
        let mut tables = 0;
        let mut pos = 0u64;
        let mut header: Option<SpawnHeader> = None;
        let mut transitions = Vec::new();
        let mut objects: Option<Vec<SpawnObject>> = None;
        while pos + 8 <= file_len {
            tables += 1;
            if tables > MAX_TABLES {
                return Err(AlifeError::invalid("all.spawn", "too many top-level chunks"));
            }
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
            check_table(id, size as usize)?;
            if (id == ALL_SPAWN_HEADER_CHUNK && header.is_some())
                || (id == ALL_SPAWN_OBJECTS_CHUNK && objects.is_some())
            {
                return Err(AlifeError::invalid("all.spawn", format!("duplicate chunk {id}")));
            }
            if id == ALL_SPAWN_HEADER_CHUNK {
                let mut buf = vec![0u8; size as usize];
                file.read_exact(&mut buf).map_err(io_err)?;
                header = Some(SpawnHeader::parse(&buf)?);
            } else if id == ALL_SPAWN_OBJECTS_CHUNK {
                let mut buf = vec![0u8; size as usize];
                file.read_exact(&mut buf).map_err(io_err)?;
                objects = Some(parse_spawn_graph(&buf, &mut transitions)?);
            }
            pos = data_off + size;
        }
        if pos != file_len {
            return Err(AlifeError::invalid("all.spawn", "trailing incomplete chunk header"));
        }
        let header = header.ok_or(AlifeError::MissingChunk {
            context: "all.spawn",
            chunk: ALL_SPAWN_HEADER_CHUNK,
        })?;
        let objects = objects.ok_or(AlifeError::MissingChunk {
            context: "all.spawn",
            chunk: ALL_SPAWN_OBJECTS_CHUNK,
        })?;
        check_count(&header, objects.len())?;
        Ok(SpawnFile {
            header: Some(header),
            objects,
            transitions,
            zone_geometry: Default::default(),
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

    /// Objects carrying a story id: a string `[story_object]` name from the
    /// spawn ini or a numeric state story id, in file order.
    pub fn story_objects(&self) -> impl Iterator<Item = &SpawnObject> + '_ {
        self.objects
            .iter()
            .filter(|o| o.story_name.is_some() || o.story_id.is_some())
    }

    /// First object whose spawn ini names this story id (ASCII case-insensitive).
    pub fn story_object(&self, story_name: &str) -> Option<&SpawnObject> {
        self.objects.iter().find(|o| {
            o.story_name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(story_name))
        })
    }

    /// First object whose numeric state `story_id` equals `story_id`.
    pub fn story_object_by_id(&self, story_id: u32) -> Option<&SpawnObject> {
        self.objects.iter().find(|o| o.story_id == Some(story_id))
    }
}

/// Parse the spawn graph chunk (`all.spawn` chunk 1) into objects.
fn parse_spawn_graph(payload: &[u8], transitions: &mut Vec<Transition>) -> AlifeResult<Vec<SpawnObject>> {
    let subs = read_chunks_bounded(payload, MAX_TABLES)?;
    let vertex_stream = subs
        .iter()
        .find(|c| c.id == 1 && !c.compressed)
        .map(|c| &payload[c.offset..c.end()])
        .ok_or(AlifeError::MissingChunk {
            context: "spawn graph",
            chunk: 1,
        })?;
    let vertices = read_chunks_bounded(vertex_stream, MAX_RECORDS)?;
    if let Some(count) = subs.iter().find(|c| c.id == 0 && !c.compressed) {
        let declared = Cursor::new(&payload[count.offset..count.end()]).u32()? as usize;
        if declared != vertices.len() {
            return Err(AlifeError::invalid("all.spawn graph", format!("declared {declared} vertices, found {}", vertices.len())));
        }
    }
    let mut objects = Vec::with_capacity(vertices.len());
    for vch in vertices {
        if vch.compressed {
            return Err(AlifeError::invalid(
                "spawn graph vertex",
                format!("vertex chunk {} is compressed", vch.id),
            ));
        }
        let vpayload = &vertex_stream[vch.offset..vch.end()];
        let inner = read_chunks_bounded(vpayload, 64)?;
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
        let wchunks = read_chunks_bounded(wrapper, 64)?;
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
        objects.push(parse_packet(packet, spawn_id, transitions, None)?);
    }
    Ok(objects)
}

/// Trigger geometry in object-local coordinates.
#[derive(Clone, Debug, PartialEq)]
pub enum TriggerShape {
    /// Centre and radius.
    Sphere([f32; 3], f32),
    /// Three basis vectors and translation.
    Box([[f32; 3]; 4]),
}

/// Directed GlobalWar transition. Script conditions remain in the spawn ini.
#[derive(Clone, Debug, PartialEq)]
pub struct Transition {
    /// Source object key within the owning file.
    pub spawn_id: u32,
    /// Source game graph vertex.
    pub source: u16,
    /// Trigger volumes.
    pub shapes: Vec<TriggerShape>,
    /// Destination game graph vertex.
    pub target: u16,
    /// Destination AI map node.
    pub node: u32,
    /// Arrival position.
    pub position: [f32; 3],
    /// Arrival angles.
    pub angles: [f32; 3],
    /// Destination level.
    pub level: String,
    /// Destination marker.
    pub marker: String,
}

impl Transition {
    fn parse(spawn_id: u32, tail: &[u8]) -> AlifeResult<Self> {
        let mut c = Cursor::new(tail);
        c.read_bytes(4)?;
        let client = c.u16()?;
        c.read_bytes(client as usize + 2)?;
        let len = c.u16()?.checked_sub(2).ok_or_else(|| AlifeError::invalid("transition", "state length"))?;
        let mut s = Cursor::new(c.read_bytes(len as usize)?);
        let source = s.u16()?;
        s.read_bytes(16)?;
        s.string_z()?;
        s.read_bytes(8)?;
        let shapes = read_trigger_shapes(&mut s)?;
        let _restrictor = s.u8()?;
        Ok(Self {
            spawn_id, source, shapes, target: s.u16()?, node: s.u32()?,
            position: finite_vector(&mut s)?, angles: finite_vector(&mut s)?,
            level: s.string_z()?, marker: s.string_z()?,
        })
    }

    /// Check compiled global ids before loading the destination.
    pub fn validate_graph(&self, graph: &crate::GameGraph) -> AlifeResult<(u8, u8)> {
        let invalid = |reason: &str| AlifeError::invalid("transition", format!("spawn {}: {reason}", self.spawn_id));
        let source = graph.vertex(self.source.into()).ok_or_else(|| invalid("source vertex"))?;
        let target = graph.vertex(self.target.into()).ok_or_else(|| invalid("destination vertex"))?;
        let level = graph.level_by_name(&self.level).ok_or_else(|| invalid("missing level"))?;
        if target.level_id != level.id { return Err(invalid("destination level mismatch")); }
        Ok((source.level_id, level.id))
    }
}

fn finite_vector(cursor: &mut Cursor<'_>) -> AlifeResult<[f32; 3]> {
    let v = cursor.vec3()?;
    if v.iter().any(|n| !n.is_finite()) {
        return Err(AlifeError::invalid("spawn trigger", "invalid vector"));
    }
    Ok(v)
}

fn read_trigger_shapes(cursor: &mut Cursor<'_>) -> AlifeResult<Vec<TriggerShape>> {
    let count = cursor.u8()?;
    if count == 0 || cursor.remaining() < usize::from(count) * 17 {
        return Err(AlifeError::invalid("spawn trigger", "invalid shape count"));
    }
    let mut shapes = Vec::with_capacity(usize::from(count));
    for _ in 0..count {
        let shape = match cursor.u8()? {
            0 => {
                let center = finite_vector(cursor)?;
                let radius = cursor.f32()?;
                if !radius.is_finite() || radius <= 0.0 {
                    return Err(AlifeError::invalid("spawn trigger", "invalid radius"));
                }
                TriggerShape::Sphere(center, radius)
            }
            1 => TriggerShape::Box([
                finite_vector(cursor)?,
                finite_vector(cursor)?,
                finite_vector(cursor)?,
                finite_vector(cursor)?,
            ]),
            _ => return Err(AlifeError::invalid("spawn trigger", "unknown shape")),
        };
        shapes.push(shape);
    }
    Ok(shapes)
}

impl ZoneGeometry {
    fn parse(cursor: &mut Cursor<'_>) -> AlifeResult<Self> {
        let shapes = read_trigger_shapes(cursor)?;
        let restrictor = cursor.u8()?;
        let max_power = cursor.f32()?;
        if restrictor > 3 || !max_power.is_finite() || max_power < 0.0 {
            return Err(AlifeError::invalid("zone trigger", "invalid restrictor or power"));
        }
        let _owner = cursor.u32()?;
        Ok(Self {
            shapes,
            max_power,
            enabled_seconds: cursor.u32()?,
            disabled_seconds: cursor.u32()?,
            offset_seconds: cursor.u32()?,
        })
    }
}

/// Parse one spawn packet (`CSE_Abstract::Spawn_Write` common head).
fn parse_packet(
    packet: &[u8],
    spawn_id: u32,
    transitions: &mut Vec<Transition>,
    zone_geometry: Option<&mut std::collections::BTreeMap<u32, ZoneGeometry>>,
) -> AlifeResult<SpawnObject> {
    let mut c = Cursor::new(packet);
    let m = c.u16()?;
    if m != M_SPAWN {
        return Err(AlifeError::invalid(
            "spawn packet",
            format!("object {spawn_id}: packet id {m} != M_SPAWN ({M_SPAWN})"),
        ));
    }
    let mut read_name = || {
        if !c.rest().iter().take(513).any(|&b| b == 0) {
            return Err(AlifeError::invalid("spawn packet", format!("object {spawn_id}: string exceeds 512 bytes or lacks NUL")));
        }
        Ok(c.string_z()?)
    };
    let section = read_name()?;
    let name = read_name()?;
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
    if section == "level_changer" && version == 128 {
        transitions.push(Transition::parse(spawn_id, c.rest()).map_err(|e|
            AlifeError::invalid("level_changer", format!("object {spawn_id}: {e}")))?);
    }
    let (story, zone) = parse_packet_story(
        &mut c, version, zone_geometry.is_some(),
        zone_geometry.is_some() && (section.contains("door") || name.contains("door")),
    );
    if let (Some(geometry), Some(zone)) = (zone_geometry, zone) {
        geometry.insert(spawn_id, zone);
    }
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
        game_vertex: story.game_vertex,
        story_id: story.story_id,
        spawn_story_id: story.spawn_story_id,
        story_name: story.story_name,
        door_ini: story.door_ini,
    })
}

/// Story data read from the object state block after the spawn packet head.
#[derive(Debug, Default)]
struct PacketStory {
    game_vertex: Option<u16>,
    story_id: Option<u32>,
    spawn_story_id: Option<u32>,
    story_name: Option<String>,
    door_ini: Option<String>,
}

/// Skip `n` bytes of the cursor; `false` when they are not there.
fn skip_bytes(c: &mut Cursor<'_>, n: usize) -> bool {
    c.read_bytes(n).is_ok()
}

/// Read the story ids out of the state block that follows the spawn packet
/// head: the `CSE_Abstract::Spawn_Write` tail (`game_type`, script version,
/// client data, `m_tSpawnID`, state size) and the `CSE_ALifeObject::STATE_Write`
/// head (`graph_id`, `distance`, `direct_control`, `node_id`, `flags`, spawn
/// ini, `m_story_id`, `m_spawn_story_id`).
///
/// Only state versions above [`STATE_SPAWN_STORY_ID_VERSION`] are read: older
/// versions insert extra spawn fields before the state size (see
/// `CSE_Abstract::Spawn_Read`), and GlobalWar content is version 128 throughout.
/// Classes whose state is not a `CSE_ALifeObject` state (`graph_point` =
/// `CSE_ALifeGraphPoint` writes two Z-strings and four bytes) yield no story
/// data: the head does not parse or the string read is not a spawn ini.
fn parse_packet_story(
    c: &mut Cursor<'_>,
    version: u16,
    zone_geometry: bool,
    keep_door_ini: bool,
) -> (PacketStory, Option<ZoneGeometry>) {
    let mut out = PacketStory::default();
    if version <= STATE_SPAWN_STORY_ID_VERSION {
        return (out, None);
    }
    if !skip_bytes(c, 2) || !skip_bytes(c, 2) {
        return (out, None); // m_wVersion > 120 game type, m_wVersion > 69 script version
    }
    let Ok(client_size) = c.u16() else {
        return (out, None); // m_wVersion > 93 client data size
    };
    if !skip_bytes(c, client_size as usize) || !skip_bytes(c, 2) {
        return (out, None); // client data, m_tSpawnID (m_wVersion > 79)
    }
    let Ok(state_size) = c.u16() else {
        return (out, None); // state block size, the u16 itself included
    };
    if state_size < 2 {
        return (out, None);
    }
    let Ok(state) = c.read_bytes(state_size as usize - 2) else {
        return (out, None);
    };
    let mut s = Cursor::new(state);
    let Ok(vertex) = s.u16() else { return (out, None) };
    if s.f32().is_err()
        || s.u32().is_err()
        || s.u32().is_err()
        || s.u32().is_err()
    {
        return (out, None);
    }
    let Ok(ini) = s.string_z() else {
        return (out, None);
    };
    if !ini.is_empty() && !ini.trim_start().starts_with('[') {
        return (out, None);
    }
    let Ok(story) = s.u32() else {
        return (out, None);
    };
    let Ok(spawn_story) = s.u32() else {
        return (out, None);
    };
    out.game_vertex = (vertex != u16::MAX).then_some(vertex);
    out.story_id = (story != INVALID_STORY_ID).then_some(story);
    out.spawn_story_id = (spawn_story != INVALID_STORY_ID).then_some(spawn_story);
    out.story_name = story_name_from_spawn_ini(&ini);
    out.door_ini = keep_door_ini.then_some(ini);
    let geometry = if zone_geometry && version == 128 && s.remaining() >= 39 {
        ZoneGeometry::parse(&mut s).ok()
    } else {
        None
    };
    (out, geometry)
}

/// The GlobalWar string story id of an object spawn ini: the first usable line
/// of the `[story_object]` section, either `story_id = <name>` or a bare
/// `<name>` token (mirrors `check_spawn_ini_for_story_id` in
/// `scripts/story_objects.script`). Inline `;` comments are dropped.
pub fn story_name_from_spawn_ini(ini: &str) -> Option<String> {
    let mut in_section = false;
    for raw in ini.lines() {
        let line = raw.trim();
        if line.is_empty()
            || line.starts_with(';')
            || line.starts_with("//")
            || line.starts_with('#')
        {
            continue;
        }
        if let Some(rest) = line.strip_prefix('[') {
            if let Some(name) = rest.strip_suffix(']') {
                in_section = name.trim().eq_ignore_ascii_case(STORY_OBJECT_SECTION);
                continue;
            }
        }
        if !in_section {
            continue;
        }
        let line = line.split(';').next().unwrap_or("").trim();
        let name = match line.split_once('=') {
            Some((key, value)) if key.trim().eq_ignore_ascii_case("story_id") && !value.trim().is_empty() => {
                value.trim()
            }
            Some((key, _)) => key.trim(),
            None => line.split_whitespace().next().unwrap_or(""),
        };
        return (!name.is_empty()).then(|| name.to_string());
    }
    None
}

#[cfg(test)]
mod input_limits {
    use super::*;

    #[test]
    fn reject_oversized_and_inconsistent_all_spawn_before_allocation() {
        assert!(check_size(MAX_SPAWN_BYTES + 1).is_err());
        assert!(check_table(ALL_SPAWN_OBJECTS_CHUNK, MAX_GRAPH_BYTES + 1).is_err());
        let mut header = [0u8; 44];
        header[36..40].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(SpawnHeader::parse(&header).is_err());
        header[36..40].copy_from_slice(&1u32.to_le_bytes());
        assert!(check_count(&SpawnHeader::parse(&header).unwrap(), 0).is_err());
        let mut graph = vec![0, 0, 0, 0, 4, 0, 0, 0];
        graph.extend(u32::MAX.to_le_bytes());
        graph.extend([1, 0, 0, 0, 0, 0, 0, 0]);
        assert!(parse_spawn_graph(&graph, &mut Vec::new()).is_err());
    }
}
