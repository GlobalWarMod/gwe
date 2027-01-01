//! Object replication primitives (D26/D27, wave 22A): spawn/despawn records, field-mask diffing
//! at wire precision, the interest set (radius + hysteresis + optional sectors) and the snapshot
//! acknowledgement message.
//!
//! # Lifecycle inside a snapshot
//!
//! Lifecycle changes travel **inside** the same [`SnapshotDelta`] as the field deltas so one
//! packet is atomic relative to the client's baseline tick:
//!
//! * `spawns: Vec<SpawnRecord>` — objects the client has to create (`object_id`, `kind` and the
//!   full [`ObjectState`]). When `header.base_tick == 0` the delta is a **full snapshot**: the
//!   replica contents are replaced and `spawns` lists every object currently in the client's
//!   interest set;
//! * `despawns: Vec<u32>` — object ids removed since `base_tick` (left the interest set or were
//!   destroyed on the server);
//! * `objects: Vec<ObjectDelta>` — field-mask deltas for objects present on both sides.
//!
//! Ordering inside every list is deterministic: ids ascending (`BTreeMap`/sort), independent of
//! the tick at which the host observed the objects.
//!
//! # Field-mask diffing
//!
//! [`diff_mask`] compares two [`ObjectState`]s at the **wire precision** of the codec, so a state
//! that was received and merged back produces an empty mask and is never re-sent:
//!
//! | field | compared as | worst-case error |
//! |---|---|---|
//! | position | fixed point `1/128 m`, ±1024 m (`POS_SCALE`) | 3.9 mm |
//! | yaw / pitch | `u16` per full turn | 4.79e-5 rad |
//! | velocity | raw IEEE-754 `f32` bits | exact |
//! | animation clip | `u16` value | exact |
//! | animation phase | `u16` per `0..=1` | 1.5e-5 |
//! | hp | varint in `0.1` HP units | 0.05 HP |
//! | flags | `u32` | exact |
//!
//! # Interest set
//!
//! [`InterestSet`] keeps the set of object ids a client receives. An object **enters** when its
//! distance to the viewer is at most [`InterestConfig::radius`] (and its sector passes the
//! optional sector filter); an object already inside **stays** until its distance exceeds
//! `radius + hysteresis` or its sector stops being visible. The hysteresis band prevents objects
//! on the boundary from flapping in and out of the stream every snapshot.
//!
//! Sector filtering is optional: [`InterestSet::update`] takes `visible_sectors: Option<&[u32]>`
//! and every object carries `sector: Option<u32>` (as produced by
//! `gwe_assets_xray::SectorGraph::sector_at`). `None` for `visible_sectors` disables sector
//! filtering (radius only); objects without a sector (conservative, like sectorless visuals in
//! the portal culler) are always allowed when sector filtering is active.

use std::collections::BTreeSet;

use crate::codec::{
    quantize_angle_u16, quantize_pos_component, quantize_unit_u16, NetReader, NetWriter,
};
use crate::delta::{
    quantize_hp, read_object_fields, write_object_fields, NetFieldMask, ObjectDelta, ObjectState,
};
use crate::error::NetError;
use crate::types::Tick;

/// Maximum number of spawn records in one snapshot delta.
pub const MAX_SPAWNS: usize = 4096;
/// Maximum number of despawn ids in one snapshot delta.
pub const MAX_DESPOWNS: usize = 4096;

// ---------------------------------------------------------------------------------------------
// Wire records
// ---------------------------------------------------------------------------------------------

/// One object creation record carried by a [`SnapshotDelta`]: the stable object id, the entity
/// kind and the full replicated state.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SpawnRecord {
    /// `ObjectId` raw value (`gwe_core::ObjectId::raw()`, never `0`, `0xFFFF` or `0xFFFF_FFFF`).
    pub object_id: u32,
    /// Entity kind (game-defined; e.g. `1` = NPC, `2` = player). Travels as `u16` LE.
    pub kind: u16,
    /// Full replicated state (all [`NetFieldMask::ALL`] fields are written).
    pub state: ObjectState,
}

impl SpawnRecord {
    /// Creates a spawn record.
    pub fn new(object_id: u32, kind: u16, state: ObjectState) -> Self {
        Self {
            object_id,
            kind,
            state,
        }
    }

    /// Writes the record: id varint, kind `u16` LE, full-state object record (mask + fields).
    pub fn encode(&self, w: &mut NetWriter) {
        w.write_varint_u32(self.object_id);
        w.write_u16_le(self.kind);
        let mask = self.field_mask();
        w.write_varint_u32(u32::from(mask.bits()));
        write_object_fields(w, &self.state, mask);
    }

    /// All fields present in this spawn record.
    pub fn field_mask(&self) -> NetFieldMask {
        if self.state.npc.is_some() {
            NetFieldMask::ALL
        } else {
            NetFieldMask::COMMON
        }
    }

    /// Reads a record written by [`SpawnRecord::encode`]; reserved object ids are rejected.
    pub fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let object_id = r.read_varint_u32()?;
        ObjectDelta::validate_id(object_id)?;
        let kind = r.read_u16_le()?;
        let mask_raw = r.read_varint_u32()?;
        if mask_raw > u32::from(NetFieldMask::ALL.bits()) {
            return Err(NetError::InvalidFieldMask(mask_raw as u16));
        }
        let mask = NetFieldMask(mask_raw as u16);
        let mut state = ObjectState::default();
        read_object_fields(r, &mut state, mask)?;
        Ok(Self {
            object_id,
            kind,
            state,
        })
    }
}

/// Snapshot acknowledgement (`SnapshotAck`, client -> server): the tick of the last snapshot the
/// client applied. The server bases the next delta for that client on the snapshot at this tick.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotAck {
    /// Snapshot tick the client has applied (the client's current replica tick).
    pub tick: Tick,
}

/// FNV-1a checksum of a canonical [`SpawnRecord`] list encoding (plan 53 N2): hosts send it
/// in every [`SnapshotPart`](crate::messages::SnapshotPart) header and clients verify the
/// assembled full snapshot before applying it, so a lost/duplicated/foreign part can never
/// install a partial or mixed state.
pub fn spawns_checksum(spawns: &[SpawnRecord]) -> u64 {
    let mut writer = NetWriter::with_capacity(64);
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for spawn in spawns {
        writer.clear();
        spawn.encode(&mut writer);
        for &byte in writer.as_slice() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

// ---------------------------------------------------------------------------------------------
// Field-mask diffing
// ---------------------------------------------------------------------------------------------

/// Computes the [`NetFieldMask`] of fields that differ between `base` and `next` at the wire
/// precision of the codec (see the [module docs](self) for the comparison rules).
///
/// A field is set in the mask when its quantized wire value differs, so merging a decoded record
/// into `base` yields a state that diffs to [`NetFieldMask::NONE`] against `next`.
pub fn diff_mask(base: &ObjectState, next: &ObjectState) -> NetFieldMask {
    let mut bits = 0u16;
    if (0..3).any(|i| {
        quantize_pos_component(base.position[i]) != quantize_pos_component(next.position[i])
    }) {
        bits |= NetFieldMask::POSITION.bits();
    }
    if quantize_angle_u16(base.yaw) != quantize_angle_u16(next.yaw)
        || quantize_angle_u16(base.pitch) != quantize_angle_u16(next.pitch)
    {
        bits |= NetFieldMask::ROTATION.bits();
    }
    if (0..3).any(|i| base.velocity[i].to_bits() != next.velocity[i].to_bits()) {
        bits |= NetFieldMask::VELOCITY.bits();
    }
    if base.anim_clip != next.anim_clip
        || quantize_unit_u16(base.anim_phase) != quantize_unit_u16(next.anim_phase)
    {
        bits |= NetFieldMask::ANIMATION.bits();
    }
    if quantize_hp(base.hp) != quantize_hp(next.hp) {
        bits |= NetFieldMask::HP.bits();
    }
    if base.flags != next.flags {
        bits |= NetFieldMask::FLAGS.bits();
    }
    if base.npc != next.npc {
        bits |= NetFieldMask::NPC.bits();
    }
    NetFieldMask(bits)
}

// ---------------------------------------------------------------------------------------------
// Interest set
// ---------------------------------------------------------------------------------------------

/// Radius and hysteresis of an [`InterestSet`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InterestConfig {
    /// Enter radius in meters: an object outside enters when its distance is `<= radius`.
    pub radius: f32,
    /// Hysteresis band in meters: an object already inside leaves only when its distance is
    /// `> radius + hysteresis`.
    pub hysteresis: f32,
    /// Whether sector filtering is enabled when the caller passes visible sectors (`true` =
    /// apply the sector filter, `false` = radius only even if sectors are provided).
    pub use_sectors: bool,
}

impl InterestConfig {
    /// Default radius in meters (matches the 150-250 m guidance of plan 25).
    pub const DEFAULT_RADIUS: f32 = 250.0;
    /// Default hysteresis band in meters.
    pub const DEFAULT_HYSTERESIS: f32 = 25.0;

    /// Creates a radius/hysteresis configuration (negative/NaN values map to `0`).
    pub fn new(radius: f32, hysteresis: f32) -> Self {
        Self {
            radius: sanitize(radius),
            hysteresis: sanitize(hysteresis),
            use_sectors: false,
        }
    }

    /// Enables or disables sector filtering.
    pub fn with_sectors(mut self, use_sectors: bool) -> Self {
        self.use_sectors = use_sectors;
        self
    }

    /// Distance beyond which an object already inside the interest set leaves, in meters.
    pub fn leave_radius(&self) -> f32 {
        self.radius + self.hysteresis
    }
}

impl Default for InterestConfig {
    fn default() -> Self {
        Self {
            radius: Self::DEFAULT_RADIUS,
            hysteresis: Self::DEFAULT_HYSTERESIS,
            use_sectors: false,
        }
    }
}

fn sanitize(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

/// One candidate object of an [`InterestSet::update`] pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InterestObject {
    /// Stable object id (`gwe_core::ObjectId::raw()`).
    pub object_id: u32,
    /// World position in meters.
    pub position: [f32; 3],
    /// Sector of the object (`SectorGraph::sector_at`), `None` when unknown / sectorless.
    pub sector: Option<u32>,
}

/// Result of one [`InterestSet::update`] pass (ids ascending).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InterestDiff {
    /// Objects that entered the interest set (need a spawn record).
    pub entered: Vec<u32>,
    /// Objects that left the interest set (need a despawn).
    pub left: Vec<u32>,
    /// Number of objects visible after the pass.
    pub visible: usize,
}

impl InterestDiff {
    /// `true` when nothing entered and nothing left.
    pub fn is_empty(&self) -> bool {
        self.entered.is_empty() && self.left.is_empty()
    }
}

/// Per-client interest set with hysteresis and an optional sector filter (see the
/// [module docs](self)).
#[derive(Clone, Debug)]
pub struct InterestSet {
    config: InterestConfig,
    inside: BTreeSet<u32>,
}

impl InterestSet {
    /// Creates an empty interest set.
    pub fn new(config: InterestConfig) -> Self {
        Self {
            config,
            inside: BTreeSet::new(),
        }
    }

    /// Effective configuration.
    pub fn config(&self) -> InterestConfig {
        self.config
    }

    /// Ids currently inside the set, ascending.
    pub fn ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.inside.iter().copied()
    }

    /// The current set (ascending ids).
    pub fn set(&self) -> &BTreeSet<u32> {
        &self.inside
    }

    /// `true` when `object_id` is inside the set.
    pub fn contains(&self, object_id: u32) -> bool {
        self.inside.contains(&object_id)
    }

    /// Number of objects inside the set.
    pub fn len(&self) -> usize {
        self.inside.len()
    }

    /// `true` when no object is inside the set.
    pub fn is_empty(&self) -> bool {
        self.inside.is_empty()
    }

    /// Empties the set.
    pub fn clear(&mut self) {
        self.inside.clear();
    }

    /// Recomputes the set for a viewer position and the current candidate objects.
    ///
    /// * `viewer` — viewer position in meters (all three axes count towards the distance);
    /// * `objects` — all live objects with their positions and optional sectors (ids not listed
    ///   leave the set);
    /// * `visible_sectors` — sectors visible to the viewer (`SectorGraph`/portal culler output).
    ///   `None` or [`InterestConfig::use_sectors`] `false` disables sector filtering. When active,
    ///   objects with `sector == None` are kept conservatively.
    ///
    /// Returns the entered/left ids in ascending order. The set of visible ids after the call is
    /// independent of the order of `objects` (duplicates: the last entry wins).
    pub fn update(
        &mut self,
        viewer: [f32; 3],
        objects: &[InterestObject],
        visible_sectors: Option<&[u32]>,
    ) -> InterestDiff {
        let enter_sq = self.config.radius * self.config.radius;
        let leave_sq = self.config.leave_radius() * self.config.leave_radius();
        let sector_filter = if self.config.use_sectors {
            visible_sectors
        } else {
            None
        };
        let visible = |object: &InterestObject, was_inside: bool| {
            let sector_ok = match (sector_filter, object.sector) {
                (None, _) => true,
                (Some(_), None) => true,
                (Some(visible), Some(sector)) => visible.contains(&sector),
            };
            if !sector_ok {
                return false;
            }
            let dx = object.position[0] - viewer[0];
            let dy = object.position[1] - viewer[1];
            let dz = object.position[2] - viewer[2];
            let dist_sq = dx * dx + dy * dy + dz * dz;
            let limit = if was_inside { leave_sq } else { enter_sq };
            dist_sq.is_finite() && dist_sq <= limit
        };
        // The host publishes unique ids in order. Merge with the previous set and
        // touch the tree only at entry/exit instead of rebuilding it per viewer.
        if objects.windows(2).all(|pair| pair[0].object_id < pair[1].object_id) {
            let mut previous = self.inside.iter().copied().peekable();
            let mut entered = Vec::new();
            let mut left = Vec::new();
            for object in objects {
                let id = object.object_id;
                while let Some(old) = previous.next_if(|&old| old < id) {
                    left.push(old);
                }
                let inside = previous.next_if_eq(&id).is_some();
                match (inside, visible(object, inside)) {
                    (false, true) => entered.push(id),
                    (true, false) => left.push(id),
                    _ => {}
                }
            }
            left.extend(previous);
            for id in &left {
                self.inside.remove(id);
            }
            self.inside.extend(entered.iter().copied());
            return InterestDiff { entered, left, visible: self.inside.len() };
        }
        let mut next: BTreeSet<u32> = BTreeSet::new();
        for object in objects {
            if visible(object, self.inside.contains(&object.object_id)) {
                next.insert(object.object_id);
            }
        }
        let entered: Vec<u32> = next.difference(&self.inside).copied().collect();
        let left: Vec<u32> = self.inside.difference(&next).copied().collect();
        let visible = next.len();
        self.inside = next;
        InterestDiff {
            entered,
            left,
            visible,
        }
    }
}

impl Default for InterestSet {
    fn default() -> Self {
        Self::new(InterestConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{ANGLE_MAX_ERROR_RADIANS, POS_MAX_ERROR_METERS};
    use crate::delta::{DeltaHeader, ObjectDelta, SnapshotDelta};

    fn state() -> ObjectState {
        ObjectState {
            position: [12.5, -3.25, 40.0],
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

    fn object(id: u32, pos: [f32; 3], sector: Option<u32>) -> InterestObject {
        InterestObject {
            object_id: id,
            position: pos,
            sector,
        }
    }

    #[test]
    fn spawn_record_and_ack_roundtrip_through_delta_envelope() {
        let mut delta = SnapshotDelta::new(
            Tick::new(30),
            DeltaHeader {
                base_tick: Tick::new(27),
                acked_tick: Tick::ZERO,
                ack_bits: 0,
            },
        );
        delta.spawns.push(SpawnRecord::new(
            0x1_0000,
            1,
            state(),
        ));
        delta.spawns.push(SpawnRecord::new(
            7,
            2,
            ObjectState {
                flags: 0x42,
                ..ObjectState::default()
            },
        ));
        delta.despawns.push(9);
        delta.despawns.push(0x1_0005);
        delta.objects.push(ObjectDelta::new(3, {
            let mut writer = crate::delta::DeltaWriter::new();
            writer.write(&state(), NetFieldMask::POSITION.union(NetFieldMask::HP));
            writer.into_bytes()
        }));
        let message = crate::messages::NetMessage::Delta(delta.clone());
        let bytes = message.encode_envelope();
        let decoded = crate::messages::NetMessage::decode_envelope(&bytes).unwrap();
        match &decoded {
            crate::messages::NetMessage::Delta(decoded) => {
                // Re-encoding the decoded delta yields the identical wire bytes (the quantized
                // fields are stable; raw float inputs only survive to wire precision).
                let reencoded =
                    crate::messages::NetMessage::Delta(decoded.clone()).encode_envelope();
                assert_eq!(reencoded, bytes);
                assert_eq!(decoded.spawns.len(), 2);
                assert_eq!(decoded.despawns, vec![9, 0x1_0005]);
                let spawn = decoded.spawns[0];
                assert_eq!(spawn.object_id, 0x1_0000);
                assert_eq!(spawn.kind, 1);
                assert!((spawn.state.position[0] - 12.5).abs() <= POS_MAX_ERROR_METERS + 1e-6);
                assert!((spawn.state.yaw - 1.25).abs() <= ANGLE_MAX_ERROR_RADIANS + 1e-6);
                assert!((spawn.state.hp - 123.4).abs() <= 0.05 + 1e-4);
            }
            other => panic!("unexpected message {other:?}"),
        }

        // Ack roundtrip.
        let ack = crate::messages::NetMessage::SnapshotAck(SnapshotAck {
            tick: Tick::new(1234),
        });
        assert_eq!(
            crate::messages::NetMessage::decode_envelope(&ack.encode_envelope()).unwrap(),
            ack
        );
    }

    #[test]
    fn spawn_records_reject_reserved_ids_and_bad_masks() {
        let mut w = NetWriter::new();
        w.write_varint_u32(0);
        w.write_u16_le(1);
        w.write_varint_u32(NetFieldMask::ALL.bits() as u32);
        write_object_fields(&mut w, &state(), NetFieldMask::ALL);
        let bytes = w.into_vec();
        assert_eq!(
            SpawnRecord::decode(&mut NetReader::new(&bytes)),
            Err(NetError::InvalidObjectId(0))
        );

        let mut w = NetWriter::new();
        w.write_varint_u32(5);
        w.write_u16_le(1);
        w.write_varint_u32(0x80);
        let bytes = w.into_vec();
        assert_eq!(
            SpawnRecord::decode(&mut NetReader::new(&bytes)),
            Err(NetError::InvalidFieldMask(0x80))
        );
    }

    #[test]
    fn diff_mask_is_empty_for_quantized_identical_states() {
        let base = state();
        assert_eq!(diff_mask(&base, &base), NetFieldMask::NONE);

        // Roundtrip through the wire: merged state diffs to NONE against the original.
        let mut writer = crate::delta::DeltaWriter::new();
        writer.write(&base, NetFieldMask::ALL);
        let bytes = writer.into_bytes();
        let mut merged = ObjectState::default();
        crate::delta::DeltaReader::new(&bytes)
            .unwrap()
            .apply(&mut merged)
            .unwrap();
        assert_eq!(diff_mask(&merged, &base), NetFieldMask::NONE);

        // Sub-quantum changes are invisible.
        let mut nudged = base;
        nudged.position[0] += POS_MAX_ERROR_METERS * 0.5;
        nudged.yaw += ANGLE_MAX_ERROR_RADIANS * 0.5;
        nudged.hp += 0.01;
        nudged.anim_phase += 1.0 / 131_072.0;
        assert_eq!(diff_mask(&base, &nudged), NetFieldMask::NONE);
    }

    #[test]
    fn diff_mask_reports_only_changed_fields() {
        let base = state();

        let mut moved = base;
        moved.position[0] += 1.0;
        assert_eq!(diff_mask(&base, &moved), NetFieldMask::POSITION);

        let mut turned = base;
        turned.yaw += 0.1;
        assert_eq!(diff_mask(&base, &turned), NetFieldMask::ROTATION);

        let mut rushing = base;
        rushing.velocity[2] = 9.0;
        assert_eq!(diff_mask(&base, &rushing), NetFieldMask::VELOCITY);

        let mut animated = base;
        animated.anim_clip = 3;
        assert_eq!(diff_mask(&base, &animated), NetFieldMask::ANIMATION);
        let mut phased = base;
        phased.anim_phase = 0.75;
        assert_eq!(diff_mask(&base, &phased), NetFieldMask::ANIMATION);

        let mut hurt = base;
        hurt.hp = 50.0;
        assert_eq!(diff_mask(&base, &hurt), NetFieldMask::HP);

        let mut flagged = base;
        flagged.flags = 0;
        assert_eq!(diff_mask(&base, &flagged), NetFieldMask::FLAGS);

        let mut all = base;
        all.position = [0.0; 3];
        all.yaw = 0.0;
        all.velocity = [0.0; 3];
        all.anim_clip = 0;
        all.anim_phase = 0.0;
        all.hp = 0.0;
        all.flags = 0;
        assert_eq!(diff_mask(&base, &all), NetFieldMask::COMMON);
    }

    #[test]
    fn interest_set_radius_and_hysteresis() {
        let mut interest = InterestSet::new(InterestConfig::new(100.0, 20.0));
        // Inside at 90 m enters; 150 m does not.
        let objects = vec![object(1, [90.0, 0.0, 0.0], None), object(2, [150.0, 0.0, 0.0], None)];
        let diff = interest.update([0.0; 3], &objects, None);
        assert_eq!(diff.entered, vec![1]);
        assert!(diff.left.is_empty());
        assert_eq!(diff.visible, 1);
        assert!(interest.contains(1));
        assert!(!interest.contains(2));

        // Object 1 moves to 115 m: inside the hysteresis band (<= 120) stays.
        let objects = vec![object(1, [115.0, 0.0, 0.0], None)];
        let diff = interest.update([0.0; 3], &objects, None);
        assert!(diff.is_empty(), "115 m must stay: {diff:?}");
        assert!(interest.contains(1));

        // Object 2 moves to 99 m (<= 100) enters.
        let objects = vec![object(1, [115.0, 0.0, 0.0], None), object(2, [99.0, 0.0, 0.0], None)];
        let diff = interest.update([0.0; 3], &objects, None);
        assert_eq!(diff.entered, vec![2]);
        assert!(diff.left.is_empty());

        // Object 1 moves to 130 m (> 120) leaves; object 2 at 105 m stays (<= 120).
        let objects = vec![object(1, [130.0, 0.0, 0.0], None), object(2, [105.0, 0.0, 0.0], None)];
        let diff = interest.update([0.0; 3], &objects, None);
        assert_eq!(diff.left, vec![1]);
        assert!(diff.entered.is_empty());
        assert_eq!(interest.ids().collect::<Vec<_>>(), vec![2]);

        // The viewer moved instead: object 2 is now 95 m away (relative) and stays inside.
        let objects = vec![object(2, [105.0, 0.0, 0.0], None)];
        let diff = interest.update([10.0, 0.0, 0.0], &objects, None);
        assert!(diff.is_empty());
        assert!(interest.contains(2));

        // Objects absent from the candidate list leave.
        let diff = interest.update([0.0; 3], &[], None);
        assert_eq!(diff.left, vec![2]);
        assert!(interest.is_empty());
    }

    #[test]
    fn interest_set_is_independent_of_candidate_order_and_handles_bad_positions() {
        let mut a = InterestSet::new(InterestConfig::new(50.0, 10.0));
        let mut b = InterestSet::new(InterestConfig::new(50.0, 10.0));
        let objects = vec![
            object(3, [10.0, 0.0, 0.0], None),
            object(1, [20.0, 0.0, 0.0], None),
            object(2, [60.0, 0.0, 0.0], None),
            object(4, [f32::NAN, 0.0, 0.0], None),
            object(5, [0.0, 40.0, 0.0], None),
        ];
        let mut reversed = objects.clone();
        reversed.reverse();
        let first = a.update([0.0; 3], &objects, None);
        let second = b.update([0.0; 3], &reversed, None);
        assert_eq!(first, second);
        assert_eq!(first.entered, vec![1, 3, 5]);
        assert_eq!(a.ids().collect::<Vec<_>>(), vec![1, 3, 5]);
        assert!(!a.contains(4), "NaN position never enters");
    }

    #[test]
    fn ordered_interest_matches_shuffled_through_churn_and_hysteresis() {
        let mut sorted = InterestSet::new(InterestConfig::new(20.0, 5.0).with_sectors(true));
        let mut shuffled = sorted.clone();
        for step in 0..50 {
            let mut objects: Vec<_> = (0..100)
                .filter(|id| (id + step) % 7 != 0)
                .map(|id| object(id, [id as f32, 0.0, 0.0], Some(id % 3)))
                .collect();
            let viewer = [step as f32, 0.0, 0.0];
            let sectors = [step % 3, 0];
            let expected = sorted.update(viewer, &objects, Some(&sectors));
            objects.reverse();
            assert_eq!(shuffled.update(viewer, &objects, Some(&sectors)), expected);
            assert_eq!(shuffled.set(), sorted.set());
        }
    }

    #[test]
    fn interest_set_optional_sector_filter() {
        let mut interest =
            InterestSet::new(InterestConfig::new(100.0, 10.0).with_sectors(true));
        let objects = vec![
            object(1, [10.0, 0.0, 0.0], Some(2)),
            object(2, [10.0, 0.0, 0.0], Some(5)),
            object(3, [10.0, 0.0, 0.0], None),
            object(4, [200.0, 0.0, 0.0], Some(2)),
        ];
        // Visible sectors: 2 and 4 -> object 1 (sector 2), 3 (sectorless) enter; 2 (sector 5) and
        // 4 (too far) do not.
        let diff = interest.update([0.0; 3], &objects, Some(&[2, 4]));
        assert_eq!(diff.entered, vec![1, 3]);
        assert_eq!(diff.visible, 2);

        // Sector 2 closes: object 1 leaves immediately even though it is close.
        let diff = interest.update([0.0; 3], &objects, Some(&[4]));
        assert_eq!(diff.left, vec![1]);
        assert_eq!(diff.entered, Vec::<u32>::new());
        assert!(interest.contains(3));

        // Filtering disabled (None) -> radius only, object 2 enters.
        let diff = interest.update([0.0; 3], &objects, None);
        assert_eq!(diff.entered, vec![1, 2]);
        assert_eq!(interest.ids().collect::<Vec<_>>(), vec![1, 2, 3]);

        // `use_sectors == false` ignores the visible sector slice.
        let mut radius_only = InterestSet::new(InterestConfig::new(100.0, 10.0));
        let diff = radius_only.update([0.0; 3], &objects, Some(&[2]));
        assert_eq!(diff.entered, vec![1, 2, 3]);
    }
}
