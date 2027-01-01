//! Snapshot delta primitives (D27, wave 21A): the delta header, object field masks, single-object
//! records and a small client-side replica applier.
//!
//! # Model
//!
//! The server owns the world and sends [`SnapshotDelta`] packets. A delta carries:
//!
//! * `tick` — the snapshot tick it produces;
//! * [`DeltaHeader`] — `base_tick` (the snapshot tick the delta is applied on top of; `0` means
//!   the delta is a *full snapshot*), `acked_tick` + `ack_bits` (the input ticks of the receiving
//!   client that were processed, for player reconciliation);
//! * `objects` — one [`ObjectDelta`] per changed object: the `ObjectId` raw value (`u32`, the
//!   `gwe_core::ObjectId` number) and an encoded object record.
//!
//! An object record is a [`NetFieldMask`] (varint) followed by the masked fields written by
//! [`write_object_fields`]; [`DeltaWriter`] / [`DeltaReader`] wrap that pair. A full record uses
//! [`NetFieldMask::ALL`]; a delta record carries only the fields that changed, so the reader
//! merges it into the object state it already has.
//!
//! [`DeltaReplica`] is the client-side mirror: it applies deltas on top of its stored base state
//! and returns [`NetError::MissingBase`] when a delta arrives for a base it does not have — the
//! caller then sends a [`SnapshotRequest`](crate::messages::SnapshotRequest) and waits for a full
//! snapshot (`base_tick == 0`).

use std::collections::BTreeMap;

use crate::codec::{dequantize_unit_u16, quantize_unit_u16, NetReader, NetWriter};
use crate::error::NetError;
use crate::replication::{SpawnRecord, MAX_DESPOWNS, MAX_SPAWNS};
use crate::types::Tick;

/// Raw value of `gwe_core::ObjectId::INVALID` — never a valid wire object id.
pub const OBJECT_ID_INVALID: u32 = 0;
/// Raw value of `gwe_core::ObjectId::NONE` — never a valid wire object id.
pub const OBJECT_ID_NONE: u32 = 0xFFFF;
/// Raw value of `gwe_core::ObjectId::RESERVED` — never a valid wire object id.
pub const OBJECT_ID_RESERVED: u32 = 0xFFFF_FFFF;

/// Maximum number of object records inside one [`SnapshotDelta`].
pub const MAX_DELTA_OBJECTS: usize = 4096;
/// Exclusive limit of the NPC slot transmitted by a snapshot.
pub const MAX_NPC_SLOTS: u32 = 1_000_000;
/// Maximum encoded size of one object record (mask + fields), in bytes.
///
/// The cap includes headroom for optional NPC presentation fields.
pub const MAX_OBJECT_RECORD_BYTES: usize = 512;

/// HP quantizer scale: 1 unit = 0.1 HP (`u16` range `0..=6553.5` HP).
pub const HP_SCALE: f32 = 10.0;
/// Largest HP representable in a delta record.
pub const HP_MAX: f32 = 6553.5;

/// Quantizes HP to `0.1 HP` units (clamped to `0..=6553.5`, `NaN` maps to `0`).
pub fn quantize_hp(hp: f32) -> u32 {
    if hp.is_nan() {
        return 0;
    }
    (hp.clamp(0.0, HP_MAX) * HP_SCALE).round() as u32
}

/// Inverse of [`quantize_hp`].
pub fn dequantize_hp(quantized: u32) -> f32 {
    quantized.min(65_535) as f32 / HP_SCALE
}

// ---------------------------------------------------------------------------------------------
// Header
// ---------------------------------------------------------------------------------------------

/// Delta header: the snapshot base, the acknowledged client input tick and the 32-bit ack
/// bitfield (D27).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeltaHeader {
    /// Tick of the snapshot this delta is relative to; [`Tick::ZERO`] means the delta is a full
    /// snapshot and replaces the replica contents.
    pub base_tick: Tick,
    /// Last client input tick the server has processed (for player reconciliation).
    pub acked_tick: Tick,
    /// Bitfield of the 32 input ticks before `acked_tick`: bit `i` set means tick
    /// `acked_tick - 1 - i` was received (bit 0 = `acked_tick - 1`, bit 31 = `acked_tick - 32`).
    pub ack_bits: u32,
}

impl DeltaHeader {
    /// `true` when this delta is a full snapshot (`base_tick == 0`).
    pub fn is_full(&self) -> bool {
        self.base_tick == Tick::ZERO
    }

    /// `true` when input tick `tick` is acknowledged by this header.
    pub fn acks_input(&self, tick: Tick) -> bool {
        if tick == self.acked_tick {
            return true;
        }
        if tick.raw() >= self.acked_tick.raw() {
            return false;
        }
        let age = self.acked_tick.raw() - tick.raw();
        age <= 32 && (self.ack_bits & (1 << (age - 1))) != 0
    }

    /// Writes the header (`base_tick`, `acked_tick`, `ack_bits` as varints).
    pub fn encode(&self, w: &mut NetWriter) {
        w.write_varint_u64(self.base_tick.raw());
        w.write_varint_u64(self.acked_tick.raw());
        w.write_varint_u32(self.ack_bits);
    }

    /// Reads a header written by [`DeltaHeader::encode`].
    pub fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(Self {
            base_tick: Tick::new(r.read_varint_u64()?),
            acked_tick: Tick::new(r.read_varint_u64()?),
            ack_bits: r.read_varint_u32()?,
        })
    }
}

/// Builds `ack_bits` for `acked_tick` from the input ticks that were received.
///
/// Ticks equal to or newer than `acked_tick` and ticks older than `acked_tick - 32` are ignored
/// (the ack bitfield only covers the 32 ticks before `acked_tick`; `acked_tick` itself is
/// implicitly acknowledged by [`DeltaHeader::acks_input`]).
pub fn build_ack_bits(acked_tick: Tick, received: &[Tick]) -> u32 {
    let mut bits = 0u32;
    for tick in received {
        if tick.raw() < acked_tick.raw() {
            let age = acked_tick.raw() - tick.raw();
            if (1..=32).contains(&age) {
                bits |= 1 << (age - 1);
            }
        }
    }
    bits
}

// ---------------------------------------------------------------------------------------------
// Field mask and object state
// ---------------------------------------------------------------------------------------------

/// Bitmask of the replicated fields of one object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct NetFieldMask(pub u16);

impl NetFieldMask {
    /// No fields.
    pub const NONE: Self = Self(0);
    /// World position (quantized: 1/128 m, ±1024 m, ≤ 9 bytes).
    pub const POSITION: Self = Self(1 << 0);
    /// View angles: yaw + pitch (2 × u16 quantized, 4 bytes).
    pub const ROTATION: Self = Self(1 << 1);
    /// Linear velocity: 3 × f32 LE (12 bytes).
    pub const VELOCITY: Self = Self(1 << 2);
    /// Animation: clip `u16` + normalized phase `u16` (4 bytes).
    pub const ANIMATION: Self = Self(1 << 3);
    /// Health: varint `u32` in 0.1 HP units (1–3 bytes).
    pub const HP: Self = Self(1 << 4);
    /// Game flags: varint `u32` (1–5 bytes).
    pub const FLAGS: Self = Self(1 << 5);
    /// NPC identity and combat presentation.
    pub const NPC: Self = Self(1 << 6);
    /// The common fields carried by every spawn.
    pub const COMMON: Self = Self(0x003F);
    /// Every defined field.
    pub const ALL: Self = Self(0x007F);

    /// Raw bits.
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Drops unknown bits, keeping only the defined fields.
    pub const fn from_bits_truncate(bits: u16) -> Self {
        Self(bits & Self::ALL.0)
    }

    /// `true` when every field of `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// `true` when at least one field of `other` is set in `self`.
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// Union of two masks.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// `true` when no field is set.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// NPC presentation data carried with the corresponding position and life.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct NpcPresentation {
    pub slot: u32,
    pub generation: u32,
    pub motion_epoch: u32,
    pub weapon: u64,
    pub cover: Option<NpcCover>,
    /// Completed simulation tick of the most recent shot, if any.
    pub last_shot_tick: Option<u64>,
    pub reload_window: Option<(u64, u64)>,
    pub ammo: u32,
    pub aiming: bool,
    /// First completed tick of the current unsupported movement interval.
    pub air_since_tick: Option<u64>,
    /// Authoritative death onset. Restored corpses have no onset tick.
    pub death_tick: Option<u64>,
}

const NPC_AIMING: u8 = 1 << 0;
const NPC_HAS_AIR_TICK: u8 = 1 << 1;
const NPC_HAS_DEATH_TICK: u8 = 1 << 2;
const NPC_PRESENTATION_FLAGS: u8 = NPC_AIMING | NPC_HAS_AIR_TICK | NPC_HAS_DEATH_TICK;

/// A held SmartCover pose. Profile ids 0 through 5 are assigned by the session.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NpcCover {
    pub profile: u8,
    pub yaw: f32,
    pub since_tick: u64,
}

/// Replicated state of one object: exactly the fields [`NetFieldMask`] can carry.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ObjectState {
    /// World position in meters (quantized: 1/128 m, ±1024 m).
    pub position: [f32; 3],
    /// View yaw in radians (quantized to `u16` over a full turn).
    pub yaw: f32,
    /// View pitch in radians (quantized to `u16` over a full turn).
    pub pitch: f32,
    /// Linear velocity in m/s (raw `f32` LE).
    pub velocity: [f32; 3],
    /// Animation clip index.
    pub anim_clip: u16,
    /// Normalized animation phase in `0..=1` (quantized to `u16`).
    pub anim_phase: f32,
    /// Health in HP (quantized to 0.1 HP, saturating at 6553.5).
    pub hp: f32,
    /// Game-defined flags bitmask.
    pub flags: u32,
    /// Presentation fields of NPCs only.
    pub npc: Option<NpcPresentation>,
}

/// Writes the fields of `state` selected by `mask` into `w`, in canonical order (position,
/// rotation, velocity, animation, HP, flags, NPC presentation).
///
/// Returns the mask actually written (`mask` truncated to [`NetFieldMask::ALL`]).
pub fn write_object_fields(
    w: &mut NetWriter,
    state: &ObjectState,
    mask: NetFieldMask,
) -> NetFieldMask {
    let mask = NetFieldMask::from_bits_truncate(mask.bits());
    if mask.contains(NetFieldMask::POSITION) {
        w.write_pos(state.position);
    }
    if mask.contains(NetFieldMask::ROTATION) {
        w.write_angle(state.yaw);
        w.write_angle(state.pitch);
    }
    if mask.contains(NetFieldMask::VELOCITY) {
        for component in state.velocity {
            w.write_f32(component);
        }
    }
    if mask.contains(NetFieldMask::ANIMATION) {
        w.write_u16_le(state.anim_clip);
        w.write_u16_le(quantize_unit_u16(state.anim_phase));
    }
    if mask.contains(NetFieldMask::HP) {
        w.write_varint_u32(quantize_hp(state.hp));
    }
    if mask.contains(NetFieldMask::FLAGS) {
        w.write_varint_u32(state.flags);
    }
    if mask.contains(NetFieldMask::NPC) {
        w.write_bool(state.npc.is_some());
        if let Some(npc) = state.npc {
            w.write_varint_u32(npc.slot);
            w.write_varint_u32(npc.generation);
            w.write_varint_u32(npc.motion_epoch);
            w.write_u64_le(npc.weapon);
            w.write_varint_u32(npc.ammo);
            let mut flags = 0;
            if npc.aiming {
                flags |= NPC_AIMING;
            }
            if npc.air_since_tick.is_some() {
                flags |= NPC_HAS_AIR_TICK;
            }
            if npc.death_tick.is_some() {
                flags |= NPC_HAS_DEATH_TICK;
            }
            w.write_u8(flags);
            w.write_bool(npc.cover.is_some());
            if let Some(cover) = npc.cover {
                w.write_u8(cover.profile);
                w.write_f32(cover.yaw);
                w.write_varint_u64(cover.since_tick);
            }
            w.write_varint_u64(npc.last_shot_tick.unwrap_or(0));
            w.write_bool(npc.reload_window.is_some());
            if let Some((start, end)) = npc.reload_window {
                w.write_varint_u64(start);
                w.write_varint_u64(end);
            }
            if let Some(tick) = npc.air_since_tick {
                w.write_varint_u64(tick);
            }
            if let Some(tick) = npc.death_tick {
                w.write_varint_u64(tick);
            }
        }
    }
    mask
}

/// Reads the fields selected by `mask` from `r` into `state`; fields outside `mask` are left
/// untouched.
pub fn read_object_fields(
    r: &mut NetReader<'_>,
    state: &mut ObjectState,
    mask: NetFieldMask,
) -> Result<(), NetError> {
    let mask = NetFieldMask::from_bits_truncate(mask.bits());
    if mask.contains(NetFieldMask::POSITION) {
        state.position = r.read_pos()?;
    }
    if mask.contains(NetFieldMask::ROTATION) {
        state.yaw = r.read_angle()?;
        state.pitch = r.read_angle()?;
    }
    if mask.contains(NetFieldMask::VELOCITY) {
        state.velocity = [r.read_f32()?, r.read_f32()?, r.read_f32()?];
    }
    if mask.contains(NetFieldMask::ANIMATION) {
        state.anim_clip = r.read_u16_le()?;
        state.anim_phase = dequantize_unit_u16(r.read_u16_le()?);
    }
    if mask.contains(NetFieldMask::HP) {
        state.hp = dequantize_hp(r.read_varint_u32()?);
    }
    if mask.contains(NetFieldMask::FLAGS) {
        state.flags = r.read_varint_u32()?;
    }
    if mask.contains(NetFieldMask::NPC) {
        state.npc = if r.read_bool()? {
            Some(read_npc(r)?)
        } else {
            None
        };
    }
    Ok(())
}

fn read_npc(r: &mut NetReader<'_>) -> Result<NpcPresentation, NetError> {
    let slot = r.read_varint_u32()?;
    let generation = r.read_varint_u32()?;
    if slot >= MAX_NPC_SLOTS || generation == 0 {
        return Err(NetError::InvalidNpcPresentation);
    }
    let motion_epoch = r.read_varint_u32()?;
    let weapon = r.read_u64_le()?;
    let ammo = r.read_varint_u32()?;
    let flags = r.read_u8()?;
    if flags & !NPC_PRESENTATION_FLAGS != 0 {
        return Err(NetError::InvalidNpcPresentation);
    }
    let cover = if r.read_bool()? {
        let profile = r.read_u8()?;
        let yaw = r.read_f32()?;
        let since_tick = r.read_varint_u64()?;
        if profile >= 6 || !yaw.is_finite() {
            return Err(NetError::InvalidNpcPresentation);
        }
        Some(NpcCover {
            profile,
            yaw,
            since_tick,
        })
    } else {
        None
    };
    let shot_tick = r.read_varint_u64()?;
    let last_shot_tick = (shot_tick != 0).then_some(shot_tick);
    let reload_window = if r.read_bool()? {
        let start = r.read_varint_u64()?;
        let end = r.read_varint_u64()?;
        if start >= end {
            return Err(NetError::InvalidNpcPresentation);
        }
        Some((start, end))
    } else {
        None
    };
    let air_since_tick = if flags & NPC_HAS_AIR_TICK != 0 { Some(r.read_varint_u64()?) } else { None };
    let death_tick = if flags & NPC_HAS_DEATH_TICK != 0 { Some(r.read_varint_u64()?) } else { None };
    Ok(NpcPresentation {
        slot,
        generation,
        motion_epoch,
        weapon,
        cover,
        last_shot_tick,
        reload_window,
        ammo,
        aiming: flags & NPC_AIMING != 0,
        air_since_tick,
        death_tick,
    })
}

// ---------------------------------------------------------------------------------------------
// One-object record
// ---------------------------------------------------------------------------------------------

/// Encodes one object record: the field mask (varint) followed by the masked fields.
///
/// A full record is written with [`NetFieldMask::ALL`]; a delta record with only the changed
/// fields.
#[derive(Clone, Debug, Default)]
pub struct DeltaWriter {
    writer: NetWriter,
}

impl DeltaWriter {
    /// Creates an empty record writer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends one record for `state` using `mask`; returns the mask actually written.
    pub fn write(&mut self, state: &ObjectState, mask: NetFieldMask) -> NetFieldMask {
        let written = NetFieldMask::from_bits_truncate(mask.bits());
        self.writer.write_varint_u32(written.bits() as u32);
        write_object_fields(&mut self.writer, state, written)
    }

    /// Drops the buffered record.
    pub fn clear(&mut self) {
        self.writer.clear();
    }

    /// The encoded record bytes.
    pub fn as_slice(&self) -> &[u8] {
        self.writer.as_slice()
    }

    /// Current record size in bytes.
    pub fn len(&self) -> usize {
        self.writer.len()
    }

    /// `true` when no record has been written.
    pub fn is_empty(&self) -> bool {
        self.writer.is_empty()
    }

    /// Consumes the writer and returns the encoded record.
    pub fn into_bytes(self) -> Vec<u8> {
        self.writer.into_vec()
    }
}

/// Decodes a record written by [`DeltaWriter`] and merges it into an [`ObjectState`].
#[derive(Clone, Debug)]
pub struct DeltaReader<'a> {
    reader: NetReader<'a>,
    mask: NetFieldMask,
}

impl<'a> DeltaReader<'a> {
    /// Creates a reader over an encoded record (reads the mask).
    ///
    /// Returns [`NetError::InvalidFieldMask`] when the mask has bits outside
    /// [`NetFieldMask::ALL`].
    pub fn new(bytes: &'a [u8]) -> Result<Self, NetError> {
        let mut reader = NetReader::new(bytes);
        let raw = reader.read_varint_u32()?;
        if raw > NetFieldMask::ALL.bits() as u32 {
            return Err(NetError::InvalidFieldMask(raw as u16));
        }
        Ok(Self {
            reader,
            mask: NetFieldMask(raw as u16),
        })
    }

    /// The field mask stored in the record.
    pub fn mask(&self) -> NetFieldMask {
        self.mask
    }

    /// Merges the record into `state` (unmasked fields keep their previous values) and checks
    /// that the record is fully consumed.
    pub fn apply(mut self, state: &mut ObjectState) -> Result<NetFieldMask, NetError> {
        read_object_fields(&mut self.reader, state, self.mask)?;
        self.reader.finish("object record")?;
        Ok(self.mask)
    }
}

/// One changed object inside a [`SnapshotDelta`]: the object id and its encoded record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectDelta {
    /// `ObjectId` raw value (`gwe_core::ObjectId::raw()`); `gwe-net` stays dependency-free and
    /// keeps ids as `u32`.
    pub object_id: u32,
    /// Encoded record (mask + fields), see [`DeltaWriter`].
    pub payload: Vec<u8>,
}

impl ObjectDelta {
    /// Creates an object delta from an id and an encoded record.
    pub fn new(object_id: u32, payload: Vec<u8>) -> Self {
        Self { object_id, payload }
    }

    /// Rejects the reserved ids (`0`, `0xFFFF`, `0xFFFF_FFFF`).
    pub fn validate_id(object_id: u32) -> Result<(), NetError> {
        if object_id == OBJECT_ID_INVALID
            || object_id == OBJECT_ID_NONE
            || object_id == OBJECT_ID_RESERVED
        {
            Err(NetError::InvalidObjectId(object_id))
        } else {
            Ok(())
        }
    }

    /// Decodes [`ObjectDelta::payload`] and merges it into `state`.
    pub fn apply(&self, state: &mut ObjectState) -> Result<NetFieldMask, NetError> {
        DeltaReader::new(&self.payload)?.apply(state)
    }
}

/// A snapshot delta packet: `tick` is the snapshot tick it produces, `header` carries the base
/// tick and the acknowledged input, and the payload lists lifecycle records (`spawns`,
/// `despawns`, see [`crate::replication`]) plus the field-mask `objects` deltas.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotDelta {
    /// Tick of the snapshot this delta produces.
    pub tick: Tick,
    /// Base snapshot, acknowledged input tick and ack bitfield.
    pub header: DeltaHeader,
    /// Field-mask deltas of objects present in the base snapshot.
    pub objects: Vec<ObjectDelta>,
    /// Objects the client has to create, with their full state (a full snapshot when
    /// `header.is_full()`).
    pub spawns: Vec<SpawnRecord>,
    /// Object ids removed since the base snapshot.
    pub despawns: Vec<u32>,
}

impl SnapshotDelta {
    /// Creates an empty delta.
    pub fn new(tick: Tick, header: DeltaHeader) -> Self {
        Self {
            tick,
            header,
            objects: Vec::new(),
            spawns: Vec::new(),
            despawns: Vec::new(),
        }
    }

    /// `true` when the delta is a full snapshot (`header.base_tick == 0`).
    pub fn is_full(&self) -> bool {
        self.header.is_full()
    }

    /// Writes `tick`, the header, the object records and the spawn/despawn records.
    pub fn encode(&self, w: &mut NetWriter) {
        w.write_varint_u64(self.tick.raw());
        self.header.encode(w);
        w.write_varint_u32(self.objects.len() as u32);
        for object in &self.objects {
            w.write_varint_u32(object.object_id);
            w.write_bytes(&object.payload);
        }
        w.write_varint_u32(self.spawns.len() as u32);
        for spawn in &self.spawns {
            spawn.encode(w);
        }
        w.write_varint_u32(self.despawns.len() as u32);
        for &object_id in &self.despawns {
            w.write_varint_u32(object_id);
        }
    }

    /// Reads a delta written by [`SnapshotDelta::encode`], enforcing [`MAX_DELTA_OBJECTS`],
    /// [`MAX_SPAWNS`], [`MAX_DESPOWNS`], [`MAX_OBJECT_RECORD_BYTES`] and the reserved object id
    /// rules.
    pub fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let tick = Tick::new(r.read_varint_u64()?);
        let header = DeltaHeader::decode(r)?;
        let count = r.read_varint_u32()? as usize;
        if count > MAX_DELTA_OBJECTS {
            return Err(NetError::CountLimit {
                what: "delta objects",
                count,
                max: MAX_DELTA_OBJECTS,
            });
        }
        let mut objects = Vec::with_capacity(count);
        for _ in 0..count {
            let object_id = r.read_varint_u32()?;
            ObjectDelta::validate_id(object_id)?;
            let payload = r
                .read_bytes("object record", MAX_OBJECT_RECORD_BYTES)?
                .to_vec();
            objects.push(ObjectDelta { object_id, payload });
        }
        let spawn_count = r.read_varint_u32()? as usize;
        if spawn_count > MAX_SPAWNS {
            return Err(NetError::CountLimit {
                what: "delta spawns",
                count: spawn_count,
                max: MAX_SPAWNS,
            });
        }
        let mut spawns = Vec::with_capacity(spawn_count);
        for _ in 0..spawn_count {
            spawns.push(SpawnRecord::decode(r)?);
        }
        let despawn_count = r.read_varint_u32()? as usize;
        if despawn_count > MAX_DESPOWNS {
            return Err(NetError::CountLimit {
                what: "delta despawns",
                count: despawn_count,
                max: MAX_DESPOWNS,
            });
        }
        let mut despawns = Vec::with_capacity(despawn_count);
        for _ in 0..despawn_count {
            let object_id = r.read_varint_u32()?;
            ObjectDelta::validate_id(object_id)?;
            despawns.push(object_id);
        }
        Ok(Self {
            tick,
            header,
            objects,
            spawns,
            despawns,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Replica
// ---------------------------------------------------------------------------------------------

/// Outcome of [`DeltaReplica::apply`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// `true` when the delta was a full snapshot and replaced the replica contents.
    pub full: bool,
    /// Number of object records applied.
    pub applied: usize,
    /// Replica tick after the apply.
    pub tick: Tick,
}

/// Client-side mirror of the replicated objects; applies [`SnapshotDelta`] on top of its base.
#[derive(Clone, Debug, Default)]
pub struct DeltaReplica {
    tick: Tick,
    objects: BTreeMap<u32, ObjectState>,
}

impl DeltaReplica {
    /// Creates an empty replica (`tick == 0`, no objects).
    pub fn new() -> Self {
        Self::default()
    }

    /// Tick of the last applied snapshot (`Tick::ZERO` before the first one).
    pub fn tick(&self) -> Tick {
        self.tick
    }

    /// Number of replicated objects.
    pub fn len(&self) -> usize {
        self.objects.len()
    }

    /// `true` when no object is replicated yet.
    pub fn is_empty(&self) -> bool {
        self.objects.is_empty()
    }

    /// Replicated state of `object_id`, if present.
    pub fn object(&self, object_id: u32) -> Option<&ObjectState> {
        self.objects.get(&object_id)
    }

    /// Ids of the replicated objects in ascending order.
    pub fn object_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.objects.keys().copied()
    }

    /// Drops every object and resets the tick to zero.
    pub fn clear(&mut self) {
        self.tick = Tick::ZERO;
        self.objects.clear();
    }

    /// Wave 22C: applies authoritative damage `amount` to a replicated object's HP (`None`
    /// when the object is not replicated or `amount` is not a finite non-negative number).
    /// Returns the HP left. The next snapshot delta remains authoritative.
    pub fn apply_damage(&mut self, object_id: u32, amount: f32) -> Option<f32> {
        if !amount.is_finite() || amount < 0.0 {
            return None;
        }
        let state = self.objects.get_mut(&object_id)?;
        state.hp = (state.hp - amount).max(0.0);
        Some(state.hp)
    }

    /// Wave 22C: marks a replicated object dead (HP `0`, `alive_mask` flags cleared).
    pub fn mark_dead(&mut self, object_id: u32, alive_mask: u32) -> bool {
        match self.objects.get_mut(&object_id) {
            Some(state) => {
                state.hp = 0.0;
                state.flags &= !alive_mask;
                true
            }
            None => false,
        }
    }

    /// Wave 22C: removes a replicated object immediately (e.g. a picked-up item); returns
    /// `true` when it existed.
    pub fn remove_object(&mut self, object_id: u32) -> bool {
        self.objects.remove(&object_id).is_some()
    }

    /// Applies `delta` atomically (on error the replica is unchanged).
    ///
    /// * `header.base_tick == 0` — full snapshot: the replica contents are replaced by the
    ///   `spawns`/`despawns`/`objects` of the delta;
    /// * `header.base_tick == self.tick` — lifecycle records and field deltas are merged on top of
    ///   the stored state;
    /// * anything else — [`NetError::MissingBase`]: the caller should send a
    ///   [`SnapshotRequest`](crate::messages::SnapshotRequest) and wait for a full snapshot.
    ///
    /// `spawns` insert the full state of new objects, `despawns` remove object ids, and
    /// `objects` merge their [`NetFieldMask`] fields into the existing state. Every id is
    /// validated before anything is committed.
    pub fn apply(&mut self, delta: &SnapshotDelta) -> Result<ApplyOutcome, NetError> {
        let full = delta.header.is_full();
        if !full && delta.header.base_tick != self.tick {
            return Err(NetError::MissingBase {
                tick: delta.header.base_tick.raw(),
                expected: self.tick.raw(),
            });
        }
        let mut removals: std::collections::BTreeSet<u32> = std::collections::BTreeSet::new();
        for &object_id in &delta.despawns {
            ObjectDelta::validate_id(object_id)?;
            removals.insert(object_id);
        }
        let mut updates: BTreeMap<u32, ObjectState> = BTreeMap::new();
        for spawn in &delta.spawns {
            ObjectDelta::validate_id(spawn.object_id)?;
            updates.insert(spawn.object_id, spawn.state);
        }
        for object in &delta.objects {
            ObjectDelta::validate_id(object.object_id)?;
            let mut state = updates
                .get(&object.object_id)
                .or_else(|| self.objects.get(&object.object_id))
                .copied()
                .unwrap_or_default();
            object.apply(&mut state)?;
            updates.insert(object.object_id, state);
        }
        for state in updates.values() {
            if state.npc.is_some_and(|npc| {
                npc.last_shot_tick == Some(0)
                    || [npc.last_shot_tick, npc.air_since_tick, npc.death_tick]
                        .into_iter().flatten().any(|tick| tick > delta.tick.raw())
            }) {
                return Err(NetError::InvalidNpcPresentation);
            }
        }
        let applied = updates.len();
        if full {
            self.objects.clear();
        } else {
            for object_id in &removals {
                self.objects.remove(object_id);
            }
        }
        self.objects.extend(updates);
        self.tick = delta.tick;
        Ok(ApplyOutcome {
            full,
            applied,
            tick: self.tick,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{ANGLE_MAX_ERROR_RADIANS, POS_MAX_ERROR_METERS};

    fn full_state() -> ObjectState {
        ObjectState {
            position: [123.25, -55.5, 12.75],
            yaw: 1.25,
            pitch: -0.5,
            velocity: [1.5, 0.0, -3.25],
            anim_clip: 7,
            anim_phase: 0.5,
            hp: 123.4,
            flags: 0x00AB_CDEF,
            npc: None,
        }
    }

    fn assert_state_close(actual: &ObjectState, expected: &ObjectState) {
        for (a, b) in actual.position.iter().zip(expected.position.iter()) {
            assert!((a - b).abs() <= POS_MAX_ERROR_METERS + 1e-6, "{a} vs {b}");
        }
        assert!((actual.yaw - expected.yaw).abs() <= ANGLE_MAX_ERROR_RADIANS + 1e-6);
        assert!((actual.pitch - expected.pitch).abs() <= ANGLE_MAX_ERROR_RADIANS + 1e-6);
        assert_eq!(actual.velocity, expected.velocity);
        assert_eq!(actual.anim_clip, expected.anim_clip);
        assert!((actual.anim_phase - expected.anim_phase).abs() <= 1.0 / 65_535.0 + 1e-6);
        assert!((actual.hp - expected.hp).abs() <= 0.05 + 1e-4);
        assert_eq!(actual.flags, expected.flags);
    }

    fn encode_record(state: &ObjectState, mask: NetFieldMask) -> Vec<u8> {
        let mut writer = DeltaWriter::new();
        let written = writer.write(state, mask);
        assert_eq!(written, NetFieldMask::from_bits_truncate(mask.bits()));
        writer.into_bytes()
    }

    #[test]
    fn field_mask_helpers() {
        assert!(NetFieldMask::NONE.is_empty());
        assert!(NetFieldMask::ALL.contains(NetFieldMask::POSITION));
        assert!(NetFieldMask::ALL.contains(NetFieldMask::FLAGS));
        assert!(NetFieldMask::ALL.contains(NetFieldMask::ALL));
        assert!(!NetFieldMask::POSITION.contains(NetFieldMask::ROTATION));
        assert!(NetFieldMask::POSITION.intersects(NetFieldMask::ALL));
        assert!(!NetFieldMask::POSITION.intersects(NetFieldMask::HP));
        assert_eq!(
            NetFieldMask::POSITION.union(NetFieldMask::HP),
            NetFieldMask(NetFieldMask::POSITION.0 | NetFieldMask::HP.0)
        );
        assert_eq!(NetFieldMask::from_bits_truncate(0xFFFF), NetFieldMask::ALL);
        assert_eq!(NetFieldMask::ALL.bits(), 0x7F);
        assert_eq!(NetFieldMask::default(), NetFieldMask::NONE);
    }

    #[test]
    fn npc_record_rejects_out_of_range_slot_and_invalid_pose() {
        let case = |slot, generation, profile, yaw| NpcPresentation {
            slot,
            generation,
            cover: Some(NpcCover {
                profile,
                yaw,
                since_tick: 10,
            }),
            ..NpcPresentation::default()
        };
        let mut state = full_state();
        let mut decoded = ObjectState::default();
        for npc in [
            case(MAX_NPC_SLOTS, 1, 0, 0.0),
            case(u32::MAX, 1, 0, 0.0),
            case(0, 0, 0, 0.0),
            case(0, 1, 6, 0.0),
            case(0, 1, 0, f32::NAN),
        ] {
            state.npc = Some(npc);
            let bytes = encode_record(&state, NetFieldMask::NPC);
            assert_eq!(
                DeltaReader::new(&bytes).unwrap().apply(&mut decoded),
                Err(NetError::InvalidNpcPresentation)
            );
        }
        let npc = case(MAX_NPC_SLOTS - 1, 1, 5, 0.0);
        state.npc = Some(npc);
        let bytes = encode_record(&state, NetFieldMask::NPC);
        DeltaReader::new(&bytes).unwrap().apply(&mut decoded).unwrap();
        assert_eq!(decoded.npc, Some(npc));
    }

    #[test]
    fn npc_shot_tick_is_validated_against_the_snapshot_atomically() {
        let mut state = full_state();
        state.npc = Some(NpcPresentation {
            slot: 1,
            generation: 1,
            last_shot_tick: Some(12),
            ..Default::default()
        });
        let mut replica = DeltaReplica::new();
        let mut full = SnapshotDelta::new(Tick::new(11), DeltaHeader::default());
        full.spawns.push(SpawnRecord::new(42, 0, state));
        assert_eq!(replica.apply(&full), Err(NetError::InvalidNpcPresentation));
        assert_eq!(replica.tick(), Tick::ZERO);

        full.tick = Tick::new(12);
        replica.apply(&full).unwrap();
        assert_eq!(replica.object(42).unwrap().npc.unwrap().last_shot_tick, Some(12));

        let mut delta = SnapshotDelta::new(Tick::new(13), DeltaHeader {
            base_tick: Tick::new(12),
            ..Default::default()
        });
        state.npc.as_mut().unwrap().last_shot_tick = Some(14);
        delta.objects.push(ObjectDelta::new(42, encode_record(&state, NetFieldMask::NPC)));
        assert_eq!(replica.apply(&delta), Err(NetError::InvalidNpcPresentation));
        assert_eq!(replica.tick(), Tick::new(12));
        assert_eq!(replica.object(42).unwrap().npc.unwrap().last_shot_tick, Some(12));
    }

    #[test]
    fn npc_motion_ticks_round_trip_and_reject_future_onsets() {
        let mut state = full_state();
        let mut npc = NpcPresentation { generation: 1, air_since_tick: Some(12), ..Default::default() };
        state.npc = Some(npc);
        let mut replica = DeltaReplica::new();
        let mut full = SnapshotDelta::new(Tick::new(11), DeltaHeader::default());
        full.spawns.push(SpawnRecord::new(42, 0, state));
        assert_eq!(replica.apply(&full), Err(NetError::InvalidNpcPresentation));
        full.tick = Tick::new(12);
        replica.apply(&full).unwrap();
        assert_eq!(replica.object(42).unwrap().npc, Some(npc));

        let mut delta = SnapshotDelta::new(Tick::new(13), DeltaHeader {
            base_tick: Tick::new(12), ..Default::default()
        });
        npc.air_since_tick = None;
        npc.death_tick = Some(14);
        state.npc = Some(npc);
        delta.objects.push(ObjectDelta::new(42, encode_record(&state, NetFieldMask::NPC)));
        assert_eq!(replica.apply(&delta), Err(NetError::InvalidNpcPresentation));
        assert_eq!(replica.tick(), Tick::new(12));
        assert_eq!(replica.object(42).unwrap().npc.unwrap().air_since_tick, Some(12));

        delta.tick = Tick::new(14);
        replica.apply(&delta).unwrap();
        assert_eq!(replica.object(42).unwrap().npc, Some(npc));

        // Death at simulation tick zero is distinct from an unknown onset.
        npc.death_tick = Some(0);
        state.npc = Some(npc);
        let bytes = encode_record(&state, NetFieldMask::NPC);
        let mut decoded = ObjectState::default();
        DeltaReader::new(&bytes).unwrap().apply(&mut decoded).unwrap();
        assert_eq!(decoded.npc, Some(npc));
    }

    #[test]
    fn full_object_record_roundtrip() {
        let state = full_state();
        let bytes = encode_record(&state, NetFieldMask::ALL);
        assert!(
            bytes.len() <= 39,
            "full record without NPC data should stay tiny, got {} bytes",
            bytes.len()
        );
        let mut decoded = ObjectState::default();
        let mask = DeltaReader::new(&bytes).unwrap().apply(&mut decoded).unwrap();
        assert_eq!(mask, NetFieldMask::ALL);
        assert_state_close(&decoded, &state);
    }

    #[test]
    fn masked_record_only_touches_selected_fields() {
        let base = full_state();
        let mut changed = base;
        changed.position = [-10.0, 2.5, 300.0];
        changed.hp = 42.0;
        let delta_mask = NetFieldMask::POSITION.union(NetFieldMask::HP);
        let sparse = encode_record(&changed, delta_mask);
        let full = encode_record(&changed, NetFieldMask::ALL);
        assert!(
            sparse.len() < full.len(),
            "sparse record {} must be smaller than full {}",
            sparse.len(),
            full.len()
        );
        let mut merged = base;
        let mask = DeltaReader::new(&sparse).unwrap().apply(&mut merged).unwrap();
        assert_eq!(mask, delta_mask);
        for (a, b) in merged.position.iter().zip(changed.position.iter()) {
            assert!((a - b).abs() <= POS_MAX_ERROR_METERS + 1e-6);
        }
        assert!((merged.hp - 42.0).abs() < 1e-3);
        // Untouched fields keep the base values exactly.
        assert_eq!(merged.velocity, base.velocity);
        assert_eq!(merged.anim_clip, base.anim_clip);
        assert_eq!(merged.flags, base.flags);
        assert_eq!(merged.yaw, base.yaw);
    }

    #[test]
    fn empty_mask_record_is_only_the_mask_byte() {
        let base = full_state();
        let bytes = encode_record(&base, NetFieldMask::NONE);
        assert_eq!(bytes, vec![0]);
        let mut state = base;
        let mask = DeltaReader::new(&bytes).unwrap().apply(&mut state).unwrap();
        assert_eq!(mask, NetFieldMask::NONE);
        assert_eq!(state, base);
    }

    #[test]
    fn delta_chain_applies_on_top_of_base() {
        let base = full_state();
        let full_delta = SnapshotDelta {
            tick: Tick::new(10),
            header: DeltaHeader {
                base_tick: Tick::ZERO,
                acked_tick: Tick::new(10),
                ack_bits: 0,
            },
            objects: vec![ObjectDelta::new(42, encode_record(&base, NetFieldMask::ALL))],
            spawns: Vec::new(),
            despawns: Vec::new(),
        };

        let mut replica = DeltaReplica::new();
        let outcome = replica.apply(&full_delta).unwrap();
        assert!(outcome.full);
        assert_eq!(outcome.applied, 1);
        assert_eq!(replica.tick(), Tick::new(10));
        assert_eq!(replica.len(), 1);
        assert!(replica.object(42).is_some());

        // Delta at tick 11 on top of tick 10: only the position changed.
        let mut moved = base;
        moved.position = [1.0, 2.0, 3.0];
        let delta_11 = SnapshotDelta {
            tick: Tick::new(11),
            header: DeltaHeader {
                base_tick: Tick::new(10),
                acked_tick: Tick::new(11),
                ack_bits: build_ack_bits(Tick::new(11), &[Tick::new(9)]),
            },
            objects: vec![ObjectDelta::new(
                42,
                encode_record(&moved, NetFieldMask::POSITION),
            )],
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        let outcome = replica.apply(&delta_11).unwrap();
        assert!(!outcome.full);
        assert_eq!(replica.tick(), Tick::new(11));
        let state = replica.object(42).unwrap();
        assert!((state.position[0] - 1.0).abs() <= POS_MAX_ERROR_METERS + 1e-6);
        assert_eq!(state.flags, base.flags);
        assert_eq!(state.velocity, base.velocity);

        // Delta at tick 12 on top of tick 11: hp + flags + a brand new object.
        let mut hurt = *state;
        hurt.hp = 7.5;
        hurt.flags = 0;
        let mut fresh = ObjectState::default();
        fresh.position = [5.0, 5.0, 5.0];
        let delta_12 = SnapshotDelta {
            tick: Tick::new(12),
            header: DeltaHeader {
                base_tick: Tick::new(11),
                acked_tick: Tick::new(12),
                ack_bits: 0,
            },
            objects: vec![
                ObjectDelta::new(
                    42,
                    encode_record(&hurt, NetFieldMask::HP.union(NetFieldMask::FLAGS)),
                ),
                ObjectDelta::new(
                    43,
                    encode_record(&fresh, NetFieldMask::POSITION.union(NetFieldMask::ALL)),
                ),
            ],
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        let outcome = replica.apply(&delta_12).unwrap();
        assert_eq!(outcome.applied, 2);
        assert_eq!(replica.tick(), Tick::new(12));
        assert_eq!(replica.len(), 2);
        let state = replica.object(42).unwrap();
        assert!((state.hp - 7.5).abs() < 1e-3);
        assert_eq!(state.flags, 0);
        assert_eq!(replica.object_ids().collect::<Vec<_>>(), vec![42, 43]);
    }

    #[test]
    fn missing_base_asks_for_a_full_snapshot() {
        let state = full_state();
        let delta = SnapshotDelta {
            tick: Tick::new(11),
            header: DeltaHeader {
                base_tick: Tick::new(10),
                acked_tick: Tick::ZERO,
                ack_bits: 0,
            },
            objects: vec![ObjectDelta::new(
                42,
                encode_record(&state, NetFieldMask::POSITION),
            )],
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        let mut replica = DeltaReplica::new();
        assert_eq!(
            replica.apply(&delta),
            Err(NetError::MissingBase {
                tick: 10,
                expected: 0
            })
        );
        assert!(replica.is_empty());
        assert_eq!(replica.tick(), Tick::ZERO);

        // After a full snapshot the same base works.
        let full = SnapshotDelta {
            tick: Tick::new(10),
            header: DeltaHeader::default(),
            objects: vec![ObjectDelta::new(42, encode_record(&state, NetFieldMask::ALL))],
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        assert!(replica.apply(&full).unwrap().full);
        assert_eq!(replica.tick(), Tick::new(10));

        // A delta for a stale base (tick 9) is rejected too and leaves the replica untouched.
        let stale = SnapshotDelta {
            tick: Tick::new(10),
            header: DeltaHeader {
                base_tick: Tick::new(9),
                ..DeltaHeader::default()
            },
            objects: Vec::new(),
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        assert_eq!(
            replica.apply(&stale),
            Err(NetError::MissingBase {
                tick: 9,
                expected: 10
            })
        );
        assert_eq!(replica.tick(), Tick::new(10));
        assert_eq!(replica.len(), 1);
    }

    #[test]
    fn ack_bits_cover_32_ticks_before_the_acked_tick() {
        let acked = Tick::new(100);
        let received = [
            Tick::new(100),
            Tick::new(99),
            Tick::new(97),
            Tick::new(68),
            Tick::new(67),
            Tick::new(101),
        ];
        let ack_bits = build_ack_bits(acked, &received);
        // ages: 1 (99) -> bit 0, 3 (97) -> bit 2, 32 (68) -> bit 31; 67 is age 33 (outside).
        assert_eq!(ack_bits, 1 | (1 << 2) | (1 << 31));
        let header = DeltaHeader {
            base_tick: Tick::new(90),
            acked_tick: acked,
            ack_bits,
        };
        assert!(header.acks_input(Tick::new(100)));
        assert!(header.acks_input(Tick::new(99)));
        assert!(!header.acks_input(Tick::new(98)));
        assert!(header.acks_input(Tick::new(97)));
        assert!(!header.acks_input(Tick::new(96)));
        assert!(header.acks_input(Tick::new(68)));
        assert!(!header.acks_input(Tick::new(67)));
        assert!(!header.acks_input(Tick::new(101)));

        // Header round-trip.
        let mut w = NetWriter::new();
        header.encode(&mut w);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(DeltaHeader::decode(&mut r).unwrap(), header);
        assert_eq!(r.remaining(), 0);
        assert!(!header.is_full());
        assert!(DeltaHeader::default().is_full());
        assert_eq!(DeltaHeader::default().base_tick, Tick::ZERO);
    }

    #[test]
    fn snapshot_delta_wire_roundtrip() {
        let state = full_state();
        let delta = SnapshotDelta {
            tick: Tick::new(1234),
            header: DeltaHeader {
                base_tick: Tick::new(1200),
                acked_tick: Tick::new(1233),
                ack_bits: 0xDEAD_BEEF,
            },
            objects: vec![
                ObjectDelta::new(1, encode_record(&state, NetFieldMask::ALL)),
                ObjectDelta::new(0x1_0000, encode_record(&state, NetFieldMask::POSITION)),
            ],
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        let mut w = NetWriter::new();
        delta.encode(&mut w);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        let decoded = SnapshotDelta::decode(&mut r).unwrap();
        assert_eq!(r.remaining(), 0);
        assert_eq!(decoded, delta);
    }

    #[test]
    fn snapshot_delta_rejects_reserved_object_ids_and_limits() {
        let mut delta = SnapshotDelta::new(Tick::new(5), DeltaHeader::default());
        delta.objects.push(ObjectDelta::new(0, vec![0]));
        let mut w = NetWriter::new();
        delta.encode(&mut w);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(
            SnapshotDelta::decode(&mut r),
            Err(NetError::InvalidObjectId(0))
        );

        for bad in [OBJECT_ID_NONE, OBJECT_ID_RESERVED] {
            assert_eq!(
                ObjectDelta::validate_id(bad),
                Err(NetError::InvalidObjectId(bad))
            );
        }
        assert_eq!(ObjectDelta::validate_id(1), Ok(()));
        assert_eq!(ObjectDelta::validate_id(0x1_0000), Ok(()));

        // Oversized object record.
        let mut delta = SnapshotDelta::new(Tick::new(5), DeltaHeader::default());
        delta
            .objects
            .push(ObjectDelta::new(1, vec![0u8; MAX_OBJECT_RECORD_BYTES + 1]));
        let mut w = NetWriter::new();
        delta.encode(&mut w);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(
            SnapshotDelta::decode(&mut r),
            Err(NetError::LengthLimit {
                what: "object record",
                len: MAX_OBJECT_RECORD_BYTES + 1,
                max: MAX_OBJECT_RECORD_BYTES,
            })
        );

        // Too many objects.
        let mut w = NetWriter::new();
        w.write_varint_u64(5);
        DeltaHeader::default().encode(&mut w);
        w.write_varint_u32(MAX_DELTA_OBJECTS as u32 + 1);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(
            SnapshotDelta::decode(&mut r),
            Err(NetError::CountLimit {
                what: "delta objects",
                count: MAX_DELTA_OBJECTS + 1,
                max: MAX_DELTA_OBJECTS,
            })
        );
    }

    #[test]
    fn malformed_records_are_rejected() {
        // Mask with bits outside ALL.
        assert_eq!(
            DeltaReader::new(&[0x80, 0x01]).unwrap_err(),
            NetError::InvalidFieldMask(0x80)
        );
        // Truncated record: mask says POSITION but no bytes follow; the reader is constructed
        // fine and fails when the fields are read.
        let mut state = ObjectState::default();
        assert_eq!(
            DeltaReader::new(&[NetFieldMask::POSITION.bits() as u8])
                .unwrap()
                .apply(&mut state),
            Err(NetError::UnexpectedEof {
                needed: 1,
                available: 0
            })
        );
        // Trailing bytes after a complete record.
        let mut bytes = encode_record(&full_state(), NetFieldMask::POSITION);
        bytes.push(0);
        assert_eq!(
            DeltaReader::new(&bytes)
                .unwrap()
                .apply(&mut ObjectState::default()),
            Err(NetError::TrailingBytes { count: 1 })
        );
        // Empty payload.
        assert_eq!(
            ObjectDelta::new(1, Vec::new()).apply(&mut state),
            Err(NetError::UnexpectedEof {
                needed: 1,
                available: 0
            })
        );
    }

    #[test]
    fn hp_quantization_clamps_and_roundtrips() {
        assert_eq!(quantize_hp(-10.0), 0);
        assert_eq!(quantize_hp(f32::NAN), 0);
        assert_eq!(quantize_hp(0.0), 0);
        assert_eq!(quantize_hp(123.4), 1234);
        assert_eq!(dequantize_hp(1234), 123.4);
        assert_eq!(quantize_hp(100_000.0), 65_535);
        assert_eq!(dequantize_hp(65_535), HP_MAX);
        assert_eq!(quantize_hp(f32::INFINITY), 65_535);
        assert_eq!(dequantize_hp(1_000_000), HP_MAX);
    }

    #[test]
    fn lifecycle_records_apply_atomically_to_the_replica() {
        let base = full_state();
        let mut replica = DeltaReplica::new();
        // Full snapshot (base_tick 0) with two spawns.
        let mut full = SnapshotDelta::new(Tick::new(10), DeltaHeader::default());
        full.spawns.push(SpawnRecord::new(1, 1, base));
        full.spawns.push(SpawnRecord::new(2, 1, full_state()));
        let outcome = replica.apply(&full).unwrap();
        assert!(outcome.full);
        assert_eq!(outcome.applied, 2);
        assert_eq!(replica.len(), 2);
        assert_eq!(replica.tick(), Tick::new(10));

        // Delta on top of tick 10: object 2 removed, object 3 spawned, object 1 field-updated.
        let mut next = base;
        next.position = [0.0, 0.0, 0.0];
        let mut delta = SnapshotDelta::new(
            Tick::new(11),
            DeltaHeader {
                base_tick: Tick::new(10),
                acked_tick: Tick::ZERO,
                ack_bits: 0,
            },
        );
        delta.despawns.push(2);
        delta.spawns.push(SpawnRecord::new(3, 2, ObjectState { flags: 9, ..base }));
        let mut writer = DeltaWriter::new();
        writer.write(&next, NetFieldMask::POSITION);
        delta.objects.push(ObjectDelta::new(1, writer.into_bytes()));
        let outcome = replica.apply(&delta).unwrap();
        assert!(!outcome.full);
        assert_eq!(replica.len(), 2);
        assert_eq!(replica.object_ids().collect::<Vec<_>>(), vec![1, 3]);
        assert!(replica.object(2).is_none());
        assert_eq!(replica.object(3).unwrap().flags, 9);
        assert!(replica.object(1).unwrap().position[0].abs() <= POS_MAX_ERROR_METERS + 1e-6);

        // An invalid id anywhere leaves the replica untouched (atomic apply).
        let mut bad = SnapshotDelta::new(
            Tick::new(12),
            DeltaHeader {
                base_tick: Tick::new(11),
                acked_tick: Tick::ZERO,
                ack_bits: 0,
            },
        );
        bad.despawns.push(1);
        bad.spawns.push(SpawnRecord::new(4, 1, base));
        bad.despawns.push(0);
        assert_eq!(
            replica.apply(&bad),
            Err(NetError::InvalidObjectId(0))
        );
        assert_eq!(replica.tick(), Tick::new(11));
        assert_eq!(replica.object_ids().collect::<Vec<_>>(), vec![1, 3]);
    }

    #[test]
    fn snapshot_delta_wire_roundtrip_with_lifecycle_and_limits() {
        let mut delta = SnapshotDelta::new(
            Tick::new(20),
            DeltaHeader {
                base_tick: Tick::new(19),
                acked_tick: Tick::new(20),
                ack_bits: 7,
            },
        );
        delta.spawns.push(SpawnRecord::new(5, 3, full_state()));
        delta.despawns.push(6);
        let mut w = NetWriter::new();
        delta.encode(&mut w);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        let decoded = SnapshotDelta::decode(&mut r).unwrap();
        let mut reencoded = NetWriter::new();
        decoded.encode(&mut reencoded);
        assert_eq!(reencoded.into_vec(), bytes);
        assert_eq!(decoded.spawns[0].kind, 3);
        assert_eq!(decoded.despawns, vec![6]);
        assert_eq!(r.remaining(), 0);

        // Spawn limit enforced.
        let mut w = NetWriter::new();
        w.write_varint_u64(20);
        DeltaHeader::default().encode(&mut w);
        w.write_varint_u32(0);
        w.write_varint_u32(MAX_SPAWNS as u32 + 1);
        let bytes = w.into_vec();
        assert_eq!(
            SnapshotDelta::decode(&mut NetReader::new(&bytes)),
            Err(NetError::CountLimit {
                what: "delta spawns",
                count: MAX_SPAWNS + 1,
                max: MAX_SPAWNS,
            })
        );
        // Despawn limit and reserved ids enforced.
        let mut w = NetWriter::new();
        w.write_varint_u64(20);
        DeltaHeader::default().encode(&mut w);
        w.write_varint_u32(0);
        w.write_varint_u32(0);
        w.write_varint_u32(MAX_DESPOWNS as u32 + 1);
        let bytes = w.into_vec();
        assert_eq!(
            SnapshotDelta::decode(&mut NetReader::new(&bytes)),
            Err(NetError::CountLimit {
                what: "delta despawns",
                count: MAX_DESPOWNS + 1,
                max: MAX_DESPOWNS,
            })
        );
        let mut w = NetWriter::new();
        w.write_varint_u64(20);
        DeltaHeader::default().encode(&mut w);
        w.write_varint_u32(0);
        w.write_varint_u32(0);
        w.write_varint_u32(1);
        w.write_varint_u32(OBJECT_ID_NONE);
        let bytes = w.into_vec();
        assert_eq!(
            SnapshotDelta::decode(&mut NetReader::new(&bytes)),
            Err(NetError::InvalidObjectId(OBJECT_ID_NONE))
        );
    }
}
