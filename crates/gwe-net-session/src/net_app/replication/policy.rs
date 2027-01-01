use gwe_net::{
    Channel, DeltaHeader, DeltaWriter, NetFieldMask, NetMessage, ObjectState, PeerId,
    SnapshotDelta, SpawnRecord, Tick,
};

use super::config::{FLAG_MOVING, KIND_ITEM, KIND_NPC};

/// One message the host has to send to a peer.
#[derive(Clone, Debug, PartialEq)]
pub struct Outgoing {
    /// Target peer.
    pub peer: PeerId,
    /// Transport channel (`ReliableUnordered` for full snapshots/parts, `Unreliable` for deltas).
    pub channel: Channel,
    /// Protocol message (`NetMessage::Delta` or `NetMessage::SnapshotPart`).
    pub message: NetMessage,
    /// Snapshot tick of the logical snapshot this message belongs to (all parts of a split
    /// full snapshot share it; the client acknowledges this tick after complete assembly).
    pub tick: Tick,
    /// Part index (`0` for a single-message snapshot).
    pub part_index: u32,
    /// Part count (`1` for a single-message snapshot, `> 1` for a split full snapshot).
    pub part_count: u32,
}

/// Why the transport refused one snapshot message (plan 69 R3): a temporary lack of queue
/// room, a payload above the transport message limit, or a closed/disconnected session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefusalKind {
    /// No room in the transport queue right now (temporary: retry later).
    NoSpace,
    /// The message is larger than the transport payload limit (never fits as is).
    Oversized,
    /// The peer or session is closed; retrying to it is pointless.
    Closed,
}

/// Transport outcome of one emitted snapshot message, reported back to
/// [`super::HostReplication::note_send_result`] (plan 53 N1, plan 69 R1/R3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendOutcome {
    /// The transport accepted the exact encoded envelope bytes.
    Delivered {
        /// Size of the encoded envelope (`PROTOCOL_VERSION` + tag + payload) in bytes.
        envelope_bytes: usize,
    },
    /// The transport refused the message (oversized, closed, queue full, disconnected...).
    ///
    /// `oversized: false` is the legacy mapping of any non-size refusal and is classified
    /// as a temporary lack of space ([`RefusalKind::NoSpace`]); callers that can tell a
    /// closed session apart report [`SendOutcome::Closed`] instead.
    Refused {
        /// Size of the encoded envelope in bytes.
        envelope_bytes: usize,
        /// Transport payload limit in bytes at the send point.
        limit: usize,
        /// `true` when the refusal was an oversized payload (`envelope_bytes > limit` or
        /// `TransportError::PayloadTooLarge`).
        oversized: bool,
    },
    /// The transport had no room for the message right now (temporary; plan 69 R3).
    NoSpace {
        /// Size of the encoded envelope in bytes.
        envelope_bytes: usize,
        /// Transport payload limit in bytes at the send point.
        limit: usize,
    },
    /// The peer/session is closed (terminal for this replication stream; plan 69 R3).
    Closed {
        /// Size of the encoded envelope in bytes.
        envelope_bytes: usize,
    },
}

impl SendOutcome {
    /// `true` when the transport accepted the message.
    pub fn is_delivered(self) -> bool {
        matches!(self, SendOutcome::Delivered { .. })
    }

    /// Encoded envelope size of this message in bytes.
    pub fn envelope_bytes(self) -> usize {
        match self {
            SendOutcome::Delivered { envelope_bytes }
            | SendOutcome::Refused {
                envelope_bytes, ..
            }
            | SendOutcome::NoSpace {
                envelope_bytes, ..
            }
            | SendOutcome::Closed { envelope_bytes } => envelope_bytes,
        }
    }

    /// Transport payload limit reported with a refusal (`0` for delivered messages).
    pub fn limit(self) -> usize {
        match self {
            SendOutcome::Refused { limit, .. } | SendOutcome::NoSpace { limit, .. } => limit,
            SendOutcome::Delivered { .. } | SendOutcome::Closed { .. } => 0,
        }
    }

    /// Refusal reason, or `None` when the transport accepted the message.
    pub fn refusal_kind(self) -> Option<RefusalKind> {
        match self {
            SendOutcome::Delivered { .. } => None,
            SendOutcome::Refused {
                oversized: true, ..
            } => Some(RefusalKind::Oversized),
            SendOutcome::Refused {
                oversized: false, ..
            }
            | SendOutcome::NoSpace { .. } => Some(RefusalKind::NoSpace),
            SendOutcome::Closed { .. } => Some(RefusalKind::Closed),
        }
    }
}

/// Feedback returned by [`super::HostReplication::note_send_result`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendFeedback {
    /// Transport accepted a message (the logical snapshot is accepted once all parts are).
    Accepted,
    /// Transport refused a message; the snapshot entry is marked rejected and can never
    /// advance the acknowledged base.
    Rejected,
    /// Temporary refusal (no queue room): the part stays pending and is retried later with
    /// a bounded timer; it is not counted towards the permanent retry guard.
    Deferred,
    /// The failure threshold for this unconfirmed content was reached: further retries of
    /// identical content are suspended until the content changes or a resync resets it.
    Blocked,
}

/// Outcome of [`super::ClientReplication::note_request_result`] for one emitted
/// `SnapshotRequest` (plan 69 R3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestFeedback {
    /// Transport accepted the request; the client waits for the full snapshot.
    Accepted,
    /// Temporary refusal (no space): a deferred retry is scheduled with a bounded timer.
    Deferred,
    /// Permanent refusal (payload above the transport limit): no retry.
    Failed,
    /// Session closed: no retry.
    Closed,
    /// The upper bound of request attempts was reached: no further retry until a full
    /// snapshot resets the request state.
    Exhausted,
}
/// Priority class of one entity record for the per-client snapshot budget (wave 23B).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum SendPriority {
    /// Players, near entities, recently changed entities and gameplay-critical fields
    /// (`HP` / `FLAGS`) — selected first under a tight budget.
    High = 0,
    /// Far moving entities.
    Normal = 1,
    /// Far idle/static entities (rarely changing) — deferred first.
    Low = 2,
}

/// Per-client outbound replication statistics (wave 23B diagnostics / benchmarks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientTrafficStats {
    /// Snapshots emitted (full + delta).
    pub snapshots_sent: u64,
    /// Full snapshots emitted.
    pub full_snapshots_sent: u64,
    /// Estimated wire bytes emitted (encoded delta + envelope).
    pub bytes_sent: u64,
    /// Spawn records sent.
    pub spawns_sent: u64,
    /// Despawn records sent.
    pub despawns_sent: u64,
    /// Object delta records sent.
    pub objects_sent: u64,
    /// Records deferred because the per-snapshot budget was exhausted (cumulative: they stay
    /// pending against the acknowledged baseline and are sent in a later snapshot).
    pub dropped_records: u64,
    /// Far entity records skipped this publish by the cadence divisor.
    pub rate_skipped: u64,
    /// Far position-only changes skipped below the epsilon.
    pub epsilon_skipped: u64,
    /// Identical unacknowledged deltas coalesced (not re-sent).
    pub coalesced: u64,
    /// Sent-history entries evicted at the bounded history cap.
    pub history_evictions: u64,
    /// Sent records per priority class.
    pub high_records: u64,
    pub normal_records: u64,
    pub low_records: u64,
    /// Visible entities per priority class (last publish).
    pub visible_entities: usize,
    pub high_entities: usize,
    pub normal_entities: usize,
    pub low_entities: usize,
    /// Visible entities per cadence tier (last publish).
    pub full_rate_entities: usize,
    pub far_rate_entities: usize,
    pub idle_rate_entities: usize,
    /// Plan 53 N1/N2 per-client counters separated by stage:
    /// logical snapshots formatted (full builds + deltas), messages (parts) formatted.
    pub formatted_snapshots: u64,
    pub formatted_parts: u64,
    /// Messages accepted by the transport and their real encoded envelope bytes; logical
    /// snapshots accepted once every part was accepted.
    pub accepted_messages: u64,
    pub accepted_bytes: u64,
    pub accepted_snapshots: u64,
    /// Snapshots whose acknowledgement advanced the client's base.
    pub confirmed_snapshots: u64,
    /// Transport refusals (all / oversized payload) and retry emissions while unacknowledged.
    pub send_failures: u64,
    pub oversized_failures: u64,
    /// Temporary refusal reasons separated by kind (plan 69 R3): no queue room / closed peer.
    pub no_space_failures: u64,
    pub closed_failures: u64,
    pub retries: u64,
    /// Emissions suppressed because the same content failed too many times (retry guard).
    pub sends_suppressed: u64,
    /// Completed time without a confirmed base snapshot (ms, summed over waits).
    pub time_without_base_ms: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum DeliveryRank {
    Critical,
    NpcShot,
    Waiting,
    MotionChange,
    Regular(SendPriority),
}

/// One pending record of a client delta before budget selection.
pub(super) struct PendingRecord {
    pub(super) kind: PendingKind,
    pub(super) priority: SendPriority,
    /// Computed once per eligible record. The original class is kept for accounting.
    pub(super) rank: DeliveryRank,
    pub(super) rotation: u64,
    pub(super) distance_sq: f32,
    pub(super) object_id: u32,
    pub(super) cost: usize,
}

pub(super) enum PendingKind {
    Spawn(SpawnRecord),
    Despawn,
    /// Slice of the current client's contiguous encoding buffer. Only
    /// selected records get an owned payload in the outgoing delta.
    Object(std::ops::Range<usize>),
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct SendCounts {
    pub(super) high: u64,
    pub(super) normal: u64,
    pub(super) low: u64,
}

impl SendCounts {
    pub(super) fn add(&mut self, priority: SendPriority) {
        match priority {
            SendPriority::High => self.high += 1,
            SendPriority::Normal => self.normal += 1,
            SendPriority::Low => self.low += 1,
        }
    }
}

pub(super) fn varint_len_u64(mut value: u64) -> usize {
    let mut len = 1;
    while value >= 0x80 {
        value >>= 7;
        len += 1;
    }
    len
}

pub(super) fn varint_len_u32(value: u32) -> usize {
    varint_len_u64(u64::from(value))
}

/// Fixed envelope + tick + delta header + three count prefixes (conservative 2 bytes per
/// count; the budget test uses this as reserved overhead).
pub(super) fn delta_fixed_overhead(tick: Tick, header: &DeltaHeader) -> usize {
    2 + varint_len_u64(tick.raw())
        + varint_len_u64(header.base_tick.raw())
        + varint_len_u64(header.acked_tick.raw())
        + varint_len_u32(header.ack_bits)
        + 6
}

/// `SpawnRecord::encode` length in bytes using a reusable scratch writer.
pub(super) fn spawn_record_cost_with(scratch: &mut DeltaWriter, record: &SpawnRecord) -> usize {
    scratch.clear();
    let mask = record.field_mask();
    scratch.write(&record.state, mask);
    varint_len_u32(record.object_id)
        + 2
        + varint_len_u32(u32::from(mask.bits()))
        + scratch.len()
}

/// `SpawnRecord::encode` length in bytes (test/helper convenience).
#[allow(dead_code)]
pub(super) fn spawn_record_cost(record: &SpawnRecord) -> usize {
    let mut scratch = DeltaWriter::new();
    spawn_record_cost_with(&mut scratch, record)
}

pub(super) fn distance_sq(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let dz = b[2] - a[2];
    let sq = dx * dx + dy * dy + dz * dz;
    if sq.is_finite() {
        sq
    } else {
        f32::INFINITY
    }
}

pub(super) fn is_moving(state: &ObjectState) -> bool {
    if state.flags & FLAG_MOVING != 0 {
        return true;
    }
    let v = state.velocity;
    let speed_sq = v[0] * v[0] + v[1] * v[1] + v[2] * v[2];
    speed_sq.is_finite() && speed_sq > 0.05 * 0.05
}

/// Player-like replicated kinds (not NPC, item or unknown kind `0`) get top priority.
pub(super) fn is_player_kind(kind: u16) -> bool {
    kind != 0 && kind != KIND_NPC && kind != KIND_ITEM
}

pub(super) fn is_position_only(mask: NetFieldMask) -> bool {
    mask.bits() & !NetFieldMask::POSITION.bits() == 0
}

pub(super) fn hash_bytes(hash: &mut u64, bytes: &[u8]) {
    for &byte in bytes {
        *hash ^= u64::from(byte);
        *hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
}

pub(super) fn hash_state(hash: &mut u64, state: &ObjectState) {
    for value in state.position {
        hash_bytes(hash, &value.to_bits().to_le_bytes());
    }
    hash_bytes(hash, &state.yaw.to_bits().to_le_bytes());
    hash_bytes(hash, &state.pitch.to_bits().to_le_bytes());
    for value in state.velocity {
        hash_bytes(hash, &value.to_bits().to_le_bytes());
    }
    hash_bytes(hash, &state.anim_clip.to_le_bytes());
    hash_bytes(hash, &state.anim_phase.to_bits().to_le_bytes());
    hash_bytes(hash, &state.hp.to_bits().to_le_bytes());
    hash_bytes(hash, &state.flags.to_le_bytes());
    if let Some(tick) = state.npc.and_then(|npc| npc.last_shot_tick) {
        hash_bytes(hash, &tick.to_le_bytes());
    }
}

/// Content fingerprint of a delta ignoring `tick` (for stale-delta coalescing).
pub(super) fn delta_fingerprint(delta: &SnapshotDelta) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    hash_bytes(&mut hash, &delta.header.base_tick.raw().to_le_bytes());
    hash_bytes(&mut hash, &[u8::from(delta.is_full())]);
    hash_bytes(&mut hash, &(delta.objects.len() as u32).to_le_bytes());
    for object in &delta.objects {
        hash_bytes(&mut hash, &object.object_id.to_le_bytes());
        hash_bytes(&mut hash, &object.payload);
    }
    hash_bytes(&mut hash, &(delta.spawns.len() as u32).to_le_bytes());
    for spawn in &delta.spawns {
        hash_bytes(&mut hash, &spawn.object_id.to_le_bytes());
        hash_bytes(&mut hash, &spawn.kind.to_le_bytes());
        hash_state(&mut hash, &spawn.state);
    }
    hash_bytes(&mut hash, &(delta.despawns.len() as u32).to_le_bytes());
    for object_id in &delta.despawns {
        hash_bytes(&mut hash, &object_id.to_le_bytes());
    }
    hash
}
