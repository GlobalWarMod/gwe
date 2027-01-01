use std::collections::BTreeMap;
use std::iter::Peekable;
use std::sync::Arc;
use std::time::Instant;

use gwe_core::EntityId;
use gwe_net::{
    diff_mask, spawns_checksum, Channel, DeltaHeader, DeltaWriter, InterestObject, NetFieldMask,
    NetMessage, NetWriter, ObjectDelta, ObjectState, SnapshotDelta, SnapshotPart, SpawnRecord,
    Tick, MAX_DESPOWNS, MAX_SNAPSHOT_PARTS, MAX_SNAPSHOT_TOTAL_BYTES, MAX_SPAWNS,
};

use super::config::{
    ReplicatedObject, FLAG_ALIVE, FLAG_MOVING, KIND_NPC, MAX_HOST_RETRY_WINDOW_SNAPSHOTS,
    MAX_SEND_ATTEMPTS,
};
use super::policy::{
    delta_fingerprint, delta_fixed_overhead, distance_sq, is_moving, is_player_kind,
    is_position_only, spawn_record_cost_with, varint_len_u32, Outgoing, PendingKind,
    DeliveryRank, PendingRecord, SendCounts, SendPriority,
};
use super::state::{
    emit_active_round, record_send, ActiveFullBuild, ChangeStart, HostReplication, InterestTier,
    SnapshotSend,
};

// Dedicated servers do not load clips. Allow the death clock to run for the
// supported humanoid fall, then stop once the client acknowledges that tick.
const NPC_DEATH_CLOCK_SECONDS: u64 = 5;

// ---------------------------------------------------------------------------------------------
// Split full snapshot (plan 53 N2)
// ---------------------------------------------------------------------------------------------

/// Encoded length of one [`SpawnRecord`] in bytes.
fn spawn_record_len(scratch: &mut NetWriter, record: &SpawnRecord) -> usize {
    scratch.clear();
    record.encode(scratch);
    scratch.len()
}

/// Encoded length of an empty [`SnapshotPart`] envelope (version + tag + part header +
/// spawn count `0`) for the given header fields.
#[allow(clippy::too_many_arguments)]
fn part_overhead(
    build_id: u64,
    tick: Tick,
    part_index: u32,
    part_count: u32,
    total_bytes: u32,
    total_spawns: u32,
    checksum: u64,
) -> usize {
    let empty = SnapshotPart {
        build_id,
        tick,
        part_index,
        part_count,
        total_bytes,
        total_spawns,
        checksum,
        spawns: Vec::new(),
    };
    NetMessage::SnapshotPart(empty).encode_envelope().len()
}

/// Splits a full snapshot into [`SnapshotPart`] messages that each fit into `max_payload`
/// encoded envelope bytes (version + tag + part header + records), dividing by the **actual**
/// encoded sizes (plan 53 N2).
///
/// The complete build is verified by construction: `total_spawns`, `total_bytes` (sum of the
/// encoded envelopes of every part) and `checksum` ([`spawns_checksum`]) describe the whole
/// snapshot, so the client only applies it when every part arrived intact. Returns the parts
/// together with their exact envelope sizes.
fn split_full_snapshot(
    build_id: u64,
    tick: Tick,
    spawns: &[SpawnRecord],
    max_payload: usize,
) -> Result<Vec<(NetMessage, usize)>, String> {
    if spawns.is_empty() {
        return Err("empty full snapshot does not need splitting".to_owned());
    }
    if spawns.len() > MAX_SPAWNS {
        return Err(format!(
            "{} spawns exceed the per-snapshot cap {}",
            spawns.len(),
            MAX_SPAWNS
        ));
    }
    let total_spawns = spawns.len() as u32;
    let checksum = spawns_checksum(spawns);
    // Conservative reservation: maximum varint widths for part index, part count and
    // total_bytes, so the real header can never make a group larger than measured.
    let reserved = part_overhead(
        build_id,
        tick,
        u32::MAX,
        MAX_SNAPSHOT_PARTS,
        u32::MAX,
        total_spawns,
        checksum,
    );
    if reserved >= max_payload {
        return Err(format!(
            "part header alone is {reserved} bytes (limit {max_payload})"
        ));
    }

    // Greedy grouping by actual encoded spawn record lengths.
    let mut groups: Vec<Vec<SpawnRecord>> = Vec::new();
    let mut record_lens: Vec<Vec<usize>> = Vec::new();
    let mut scratch = NetWriter::with_capacity(64);
    let mut current: Vec<SpawnRecord> = Vec::new();
    let mut current_lens: Vec<usize> = Vec::new();
    // `reserved` includes the spawn count varint for `0` (one byte).
    let mut current_size = reserved;
    let mut current_count = 0u32;
    for spawn in spawns {
        let record_len = spawn_record_len(&mut scratch, spawn);
        let next_count = current_count + 1;
        let count_delta = varint_len_u32(next_count).saturating_sub(varint_len_u32(current_count));
        let add = record_len + count_delta;
        if current_count > 0 && current_size.saturating_add(add) > max_payload {
            groups.push(std::mem::take(&mut current));
            record_lens.push(std::mem::take(&mut current_lens));
            current_count = 0;
            current_size = reserved;
        }
        let add_first = record_len;
        if current_size.saturating_add(add_first) > max_payload {
            return Err(format!(
                "spawn record of {record_len} bytes does not fit into a {max_payload}-byte part"
            ));
        }
        current.push(*spawn);
        current_lens.push(record_len);
        current_count += 1;
        current_size += if current_count == 1 {
            add_first
        } else {
            add
        };
    }
    if !current.is_empty() {
        groups.push(current);
        record_lens.push(current_lens);
    }
    let part_count = groups.len();
    if part_count == 0 {
        return Err("no parts produced".to_owned());
    }
    if part_count > MAX_SNAPSHOT_PARTS as usize {
        return Err(format!(
            "{part_count} parts exceed the {MAX_SNAPSHOT_PARTS}-part cap (limit {max_payload})"
        ));
    }

    // Actual sizes with real per-part header widths and `total_bytes = 0` (1-byte varint);
    // the real `total_bytes` value only changes the length of its own varint.
    let mut base_sum = 0usize;
    for (index, lenses) in record_lens.iter().enumerate() {
        let records_sum: usize = lenses.iter().sum();
        let count_varint = varint_len_u32(lenses.len() as u32);
        let overhead = part_overhead(
            build_id,
            tick,
            index as u32,
            part_count as u32,
            0,
            total_spawns,
            checksum,
        );
        base_sum += overhead + records_sum + count_varint.saturating_sub(1);
    }
    // total_bytes = base_sum + part_count * (varint_len(total_bytes) - 1); converges in <= 2 steps.
    let mut total_bytes = base_sum;
    for _ in 0..8 {
        let width = varint_len_u32(total_bytes.min(u32::MAX as usize) as u32);
        let next = base_sum + part_count * width.saturating_sub(1);
        if next == total_bytes {
            break;
        }
        total_bytes = next;
    }
    if total_bytes > u32::MAX as usize || total_bytes > MAX_SNAPSHOT_TOTAL_BYTES {
        return Err(format!(
            "total snapshot bytes {total_bytes} exceed the {MAX_SNAPSHOT_TOTAL_BYTES}-byte cap"
        ));
    }

    let mut parts = Vec::with_capacity(part_count);
    let mut sum = 0usize;
    for (index, group) in groups.into_iter().enumerate() {
        let part = SnapshotPart {
            build_id,
            tick,
            part_index: index as u32,
            part_count: part_count as u32,
            total_bytes: total_bytes as u32,
            total_spawns,
            checksum,
            spawns: group,
        };
        let message = NetMessage::SnapshotPart(part);
        let size = message.encode_envelope().len();
        if size > max_payload {
            return Err(format!(
                "part {index} encodes to {size} bytes (limit {max_payload})"
            ));
        }
        sum += size;
        parts.push((message, size));
    }
    if sum != total_bytes {
        return Err(format!(
            "encoded part total {sum} differs from header total_bytes {total_bytes}"
        ));
    }
    Ok(parts)
}

// All inputs are sorted by unique object id. Each cursor advances at most once
// per entry across a client's entire interest set, including gaps in its ids.
fn take_ordered<T>(
    entries: &mut Peekable<impl Iterator<Item = (u32, T)>>,
    id: u32,
) -> Option<T> {
    while entries.next_if(|(key, _)| *key < id).is_some() {}
    entries.next_if(|(key, _)| *key == id).map(|(_, value)| value)
}

impl HostReplication {
    /// Publishes the world state at `tick` and returns the per-client messages to send.
    ///
    /// `objects` may be in any order; duplicates keep the last entry and new objects are
    /// registered in ascending `key` order (deterministic host-authoritative ids).
    ///
    /// Wave 23B policy: per-client interest set with hysteresis/sectors, near/far cadence
    /// tiers, priority-ordered budget selection and stale-delta coalescing (see the module
    /// docs and [`ReplicationConfig`]).
    ///
    /// Plan 53 N2: a full snapshot whose encoded envelope exceeds
    /// [`ReplicationConfig::max_payload_bytes`] is split into data-bearing
    /// [`SnapshotPart`] messages (`build_id`, part index/count, total bytes/spawns,
    /// checksum); a full snapshot that fits stays one `Delta`. Each emitted message is a
    /// separate [`Outgoing`] and must be reported back through
    /// [`HostReplication::note_send_result`].
    pub fn replicate(&mut self, tick: Tick, objects: &[ReplicatedObject]) -> Vec<Outgoing> {
        // `Tick::ZERO` is the full-snapshot sentinel of `DeltaHeader::base_tick`; snapshot ticks
        // are always >= 1.
        let tick = if tick.raw() == 0 { Tick::new(1) } else { tick };
        self.note_publish(Instant::now());
        self.publish_seq += 1;
        let seq = self.publish_seq;
        let config = self.config;
        let max_payload = config.max_payload_bytes.max(1);
        let mut incoming: BTreeMap<u64, ReplicatedObject> = BTreeMap::new();
        for object in objects {
            incoming.insert(object.key, *object);
        }
        self.registry.set_tick(tick.raw());
        for (&key, object) in &incoming {
            let entity = EntityId::new(key);
            if self.registry.object_id(entity).is_none() {
                match self.registry.register_dynamic(entity, object.kind) {
                    Ok(id) => {
                        self.kinds.insert(id.raw(), object.kind);
                    }
                    Err(error) => {
                        log::warn!("net: replication registry rejected key {key}: {error}");
                    }
                }
            }
        }
        let removed: Vec<EntityId> = self
            .registry
            .iter()
            .map(|entry| entry.entity)
            .filter(|entity| !incoming.contains_key(&entity.raw()))
            .collect();
        for entity in removed {
            self.registry.unregister(entity);
        }
        let mut current: BTreeMap<u32, ObjectState> = BTreeMap::new();
        let mut sectors: BTreeMap<u32, Option<u32>> = BTreeMap::new();
        for (&key, object) in &incoming {
            let Some(id) = self.registry.object_id(EntityId::new(key)) else {
                continue;
            };
            self.kinds.insert(id.raw(), object.kind);
            current.insert(id.raw(), object.state);
            sectors.insert(id.raw(), object.sector);
        }
        // Wave 23B: remember when each object last changed at wire precision.
        {
            let previous = &self.current;
            // A stationary NPC can finish turning several snapshots after leaving
            // cover. Keep the final facing and small foot adjustments out of idle LOD.
            let grace = u64::from(self.config.snapshot_hz.max(1)).div_ceil(2);
            self.last_cover.retain(|id, last| seq.saturating_sub(*last) <= grace && current.contains_key(id));
            let last_change = &mut self.last_change;
            last_change.retain(|id, _| current.contains_key(id));
            for (&id, state) in &current {
                if state.npc.is_some_and(|npc| npc.cover.is_some()) {
                    self.last_cover.insert(id, seq);
                }
                let changed = match previous.get(&id) {
                    Some(prev) => !diff_mask(prev, state).is_empty(),
                    None => true,
                };
                if changed {
                    last_change.insert(id, seq);
                }
            }
        }
        self.kinds.retain(|id, _| current.contains_key(id));
        let current = Arc::new(current);
        self.current = current.clone();
        self.snapshots.push_back((tick, current.clone(), std::time::Instant::now()));
        while self.snapshots.len() > self.config.history.max(1) {
            self.snapshots.pop_front();
        }
        let interest_objects: Vec<InterestObject> = current
            .iter()
            .map(|(object_id, state)| InterestObject {
                object_id: *object_id,
                position: state.position,
                sector: sectors.get(object_id).copied().flatten(),
            })
            .collect();

        let near_radius = config.near_radius();
        let near_sq = near_radius * near_radius;
        let far_divisor = u64::from(config.far_rate_divisor.max(1));
        let idle_divisor = u64::from(config.idle_rate_divisor.max(1));
        let recent_window = u64::from(config.recent_snapshots.max(1));
        let resend_window = u64::from(config.coalesce_resend_snapshots.max(1));
        let shot_window_ticks = (u64::from(self.world_hz) * 3).div_ceil(10);
        let death_window_ticks = u64::from(self.world_hz) * NPC_DEATH_CLOCK_SECONDS;
        let far_epsilon = config.far_position_epsilon_m.max(0.0);
        let budget_bytes = config.snapshot_budget_bytes().min(max_payload);

        let kinds = &self.kinds;
        let snapshots = &self.snapshots;
        let clients = &mut self.clients;
        let stats = &mut self.stats;
        let last_change = &self.last_change;
        // Share the viewer-independent lookups and classification between clients.
        let published: Vec<_> = current
            .iter()
            .map(|(&id, state)| {
                let kind = kinds.get(&id).copied().unwrap_or(0);
                let recent = seq.saturating_sub(last_change.get(&id).copied().unwrap_or(0))
                    <= recent_window;
                (id, (state, kind, is_moving(state), recent, self.last_cover.contains_key(&id)))
            })
            .collect();
        let snapshot_build_seq = &mut self.snapshot_build_seq;
        let max_active_bytes = config.max_active_build_bytes;
        let mut active_bytes_total: usize = clients
            .values()
            .filter_map(|client| client.active_full.as_ref().map(|active| active.bytes))
            .sum();
        // Charge and send the same bytes. This buffer holds at most MAX_SPAWNS
        // encoded states and is reused across peers, never retained for retry.
        let mut payloads = DeltaWriter::new();
        let mut scratch = DeltaWriter::new();
        let mut next_changes = Vec::new();
        let mut pending = Vec::<PendingRecord>::new();
        let mut order = Vec::<usize>::new();
        let mut selected = Vec::<bool>::new();
        let mut outgoing: Vec<Outgoing> = Vec::new();
        // Bound first-snapshot construction before interest traversal. Rotate
        // over all slots, so repeated resyncs cannot monopolize the CPU.
        const NEW_BUILDS_PER_PUBLISH: usize = 8;
        let peers: Vec<_> = clients.keys().copied().collect();
        let start = self.next_builder % peers.len().max(1);
        let mut builds = 0;
        for offset in 0..peers.len() {
            let index = (start + offset) % peers.len();
            let peer = peers[index];
            let client = clients.get_mut(&peer).expect("peer from current roster");
            let retry_only = client.active_full.as_ref().is_some_and(|active| {
                active.reported && !active.all_accepted() && !active.blocked
            });
            if !client.has_full && !retry_only && !client.closed {
                if builds == NEW_BUILDS_PER_PUBLISH {
                    stats.active_build_deferred += 1;
                    continue;
                }
                builds += 1;
                self.next_builder = index + 1;
            }
            if client.closed {
                continue;
            }
            let was_capped = client.interest.len() > MAX_SPAWNS;
            let changes = client
                .interest
                .update(client.viewer, &interest_objects, client.visible_sectors.as_deref());
            let visible: Vec<_> = client.interest.ids().take(MAX_SPAWNS).collect();
            if was_capped || changes.visible > MAX_SPAWNS {
                client.last_sent.retain(|id, _| visible.binary_search(id).is_ok());
            } else {
                for id in changes.left {
                    client.last_sent.remove(&id);
                }
            }
            // The confirmed state lives in client.states independently of the
            // ring. Idle scenes never need a periodic full rebuild. Expire only
            // unresolved sends which can no longer be reconstructed on ACK.
            if client.has_full && (client.sent.len() >= super::config::SENT_HISTORY
                || client.oldest_outstanding().is_some_and(|sent| {
                    snapshots.front().is_some_and(|(first, _, _)| sent < *first)
                }))
            {
                client.has_full = false;
                client.changes.clear();
                client.without_base_since.get_or_insert_with(Instant::now);
                client.sent.clear();
            }
            let baseline_available = client.has_full;
            // Plan 69 R1: a full build with unaccepted parts is held (one active build per
            // client) and only its refused/missing parts are re-emitted on the bounded timer;
            // accepted parts are never queued again and later parts wait for the refused one.
            // Deltas against a confirmed baseline keep flowing while such a build is pending.
            if let Some(active) = client.active_full.as_ref() {
                let superseded = active.tick <= client.acked_tick && client.has_full;
                let uncommitted = !active.reported;
                if baseline_available && (superseded || uncommitted) {
                    // Confirmed base at/after this build (or a build never reported by the
                    // transport): cancel the held build, deltas carry the world from now on.
                    if let Some(old) = client.active_full.take() {
                        active_bytes_total = active_bytes_total.saturating_sub(old.bytes);
                    }
                } else if baseline_available && active.blocked {
                    // A permanently oversized full build is cancelled once a confirmed base
                    // exists; deltas from that base carry the world from now on.
                    if let Some(old) = client.active_full.take() {
                        active_bytes_total = active_bytes_total.saturating_sub(old.bytes);
                    }
                } else if active.reported && !active.all_accepted() && !active.blocked {
                    // Incomplete build: hold it and retry the refused part(s) on the timer.
                    let delay = active.retry_delay(resend_window);
                    if seq >= active.last_emit_seq.saturating_add(delay) {
                        emit_active_round(&mut outgoing, stats, client, peer, seq);
                    } else {
                        stats.coalesced += 1;
                        client.traffic.coalesced += 1;
                    }
                    if !baseline_available {
                        continue;
                    }
                    // A confirmed older baseline exists: deltas from it continue below.
                }
            }
            if !baseline_available {
                // Without transport feedback yet the build is not committed: legacy behaviour
                // (callers that never report `note_send_result`) may supersede it.
                if client
                    .active_full
                    .as_ref()
                    .is_some_and(|active| !active.reported)
                {
                    if let Some(old) = client.active_full.take() {
                        active_bytes_total = active_bytes_total.saturating_sub(old.bytes);
                    }
                }
                // Full snapshot: every visible object with full state; client replaces its
                // replica. Split into parts when the encoded envelope exceeds the transport
                // payload limit (plan 53 N2). Full snapshots bypass the byte budget.
                let header = DeltaHeader::default();
                let mut delta = SnapshotDelta::new(tick, header);
                let mut counts = SendCounts::default();
                let mut high = 0usize;
                let mut normal = 0usize;
                let mut low = 0usize;
                let mut full_rate = 0usize;
                let mut far_rate = 0usize;
                let mut idle_rate = 0usize;
                for &id in &visible {
                    if let Some(state) = current.get(&id) {
                        let kind = kinds.get(&id).copied().unwrap_or(0);
                        let dist_sq = distance_sq(client.viewer, state.position);
                        let near = dist_sq <= near_sq;
                        let player_like = is_player_kind(kind);
                        let moving = is_moving(state);
                        let recent = seq.saturating_sub(last_change.get(&id).copied().unwrap_or(0))
                            <= recent_window;
                        let priority = if player_like || near || recent {
                            high += 1;
                            SendPriority::High
                        } else if moving {
                            normal += 1;
                            SendPriority::Normal
                        } else {
                            low += 1;
                            SendPriority::Low
                        };
                        if player_like || near {
                            full_rate += 1;
                        } else if moving {
                            far_rate += 1;
                        } else {
                            idle_rate += 1;
                        }
                        counts.add(priority);
                        delta.spawns.push(SpawnRecord::new(id, kind, *state));
                    }
                }
                let fingerprint = delta_fingerprint(&delta);
                // Plan 69 R1: a fully accepted build awaiting its ACK is repeated only as the
                // same immutable set on the bounded timer while the world is unchanged; a
                // changed world supersedes it with a new build. A permanently blocked build
                // suppresses identical content until the world changes.
                if let Some(active) = client.active_full.as_ref() {
                    if active.reported {
                        if active.blocked {
                            if fingerprint != 0 && active.fingerprint == fingerprint {
                                stats.sends_suppressed += 1;
                                client.traffic.sends_suppressed += 1;
                                continue;
                            }
                        } else if active.all_accepted() && active.fingerprint == fingerprint {
                            if active.rounds >= MAX_SEND_ATTEMPTS || active.repeats_exhausted {
                                if let Some(active) = client.active_full.as_mut() {
                                    active.repeats_exhausted = true;
                                }
                                stats.sends_suppressed += 1;
                                client.traffic.sends_suppressed += 1;
                                continue;
                            }
                            if seq < active.last_emit_seq.saturating_add(resend_window) {
                                stats.coalesced += 1;
                                client.traffic.coalesced += 1;
                                continue;
                            }
                            emit_active_round(&mut outgoing, stats, client, peer, seq);
                            continue;
                        }
                    }
                }
                if !client.sent.is_empty()
                    && client.last_delta_fingerprint == fingerprint
                    && seq.saturating_sub(client.last_delta_seq) < resend_window
                {
                    stats.coalesced += 1;
                    client.traffic.coalesced += 1;
                    continue;
                }
                if fingerprint != 0 && client.blocked_fingerprint == fingerprint {
                    stats.sends_suppressed += 1;
                    client.traffic.sends_suppressed += 1;
                    continue;
                }
                let spawned: Vec<u32> = delta.spawns.iter().map(|spawn| spawn.object_id).collect();
                let full_message = NetMessage::Delta(delta);
                let full_size = full_message.encode_envelope().len();
                let (messages, estimated_bytes, part_sizes) = if full_size <= max_payload {
                    (vec![full_message], full_size, vec![full_size])
                } else {
                    let spawns = match &full_message {
                        NetMessage::Delta(delta) => delta.spawns.clone(),
                        _ => unreachable!("full_message is a delta"),
                    };
                    let build_id = snapshot_build_seq.wrapping_add(1).max(1);
                    match split_full_snapshot(build_id, tick, &spawns, max_payload) {
                        Ok(parts) => {
                            *snapshot_build_seq = build_id;
                            let sizes: Vec<usize> =
                                parts.iter().map(|(_, size)| *size).collect();
                            let bytes: usize = sizes.iter().sum();
                            (
                                parts.into_iter().map(|(message, _)| message).collect(),
                                bytes,
                                sizes,
                            )
                        }
                        Err(error) => {
                            log::warn!(
                                "net: full snapshot at tick {} ({} spawns, {full_size} bytes) cannot be split for the {max_payload}-byte payload limit: {error}; sending unsplit (the transport refusal is counted)",
                                tick.raw(),
                                spawns.len()
                            );
                            (vec![full_message], full_size, vec![full_size])
                        }
                    }
                };
                // Plan 69 R1: bounded memory for active builds summed over all clients; the
                // check happens before a new build is recorded/emitted.
                let replacing_bytes = client
                    .active_full
                    .as_ref()
                    .filter(|active| active.reported)
                    .map_or(0, |active| active.bytes);
                if max_active_bytes > 0
                    && active_bytes_total
                        .saturating_sub(replacing_bytes)
                        .saturating_add(estimated_bytes)
                        > max_active_bytes
                {
                    stats.active_build_deferred += 1;
                    continue;
                }
                if replacing_bytes > 0 {
                    client.active_full = None;
                }
                active_bytes_total = active_bytes_total
                    .saturating_sub(replacing_bytes)
                    .saturating_add(estimated_bytes);
                let active_parts = messages.clone();
                let active_part_count = active_parts.len();
                let mut undo = Vec::with_capacity(spawned.len());
                for &id in &spawned {
                    undo.push((id, client.last_sent.insert(id, seq)));
                }
                let retried = !client.sent.is_empty();
                {
                    let traffic = &mut client.traffic;
                    traffic.visible_entities = visible.len();
                    traffic.high_entities = high;
                    traffic.normal_entities = normal;
                    traffic.low_entities = low;
                    traffic.full_rate_entities = full_rate;
                    traffic.far_rate_entities = far_rate;
                    traffic.idle_rate_entities = idle_rate;
                }
                record_send(
                    &mut outgoing,
                    stats,
                    client,
                    peer,
                    SnapshotSend {
                        tick,
                        full: true,
                        messages,
                        channel: Channel::ReliableUnordered,
                        estimated_bytes,
                        spawned,
                        updated: Vec::new(),
                        despawned: Vec::new(),
                        fingerprint,
                        last_sent_undo: undo,
                        retried,
                    },
                    counts,
                    seq,
                );
                client.active_full = Some(ActiveFullBuild {
                    tick,
                    fingerprint,
                    parts: active_parts,
                    part_bytes: part_sizes,
                    bytes: estimated_bytes,
                    accepted: vec![false; active_part_count],
                    accepted_count: 0,
                    pending: None,
                    reported: false,
                    rounds: 1,
                    failures: 0,
                    permanent_failures: 0,
                    transient_failures: 0,
                    round_refused: false,
                    blocked: false,
                    repeats_exhausted: false,
                    last_emit_seq: seq,
                });
                continue;
            };

            // Delta against the client's acknowledged baseline snapshot.
            let header = DeltaHeader {
                base_tick: client.acked_tick,
                acked_tick: Tick::ZERO,
                ack_bits: 0,
            };
            let fixed = delta_fixed_overhead(tick, &header);
            pending.clear();
            payloads.clear();
            // Despawns: lifecycle records, always eligible and selected first under a budget.
            let mut visible_ids = visible.iter().map(|&id| (id, ())).peekable();
            for &id in client.states.keys() {
                if take_ordered(&mut visible_ids, id).is_none() {
                    pending.push(PendingRecord {
                        kind: PendingKind::Despawn,
                        priority: SendPriority::High,
                        rank: DeliveryRank::Critical,
                        rotation: client.last_sent.get(&id).copied().unwrap_or(0),
                        distance_sq: 0.0,
                        object_id: id,
                        cost: varint_len_u32(id),
                    });
                }
            }
            let mut high_entities = 0usize;
            let mut normal_entities = 0usize;
            let mut low_entities = 0usize;
            let mut full_rate_entities = 0usize;
            let mut far_rate_entities = 0usize;
            let mut idle_rate_entities = 0usize;
            let mut active_cover = false;
            let mut active_shot = false;
            let mut active_air = false;
            let mut active_death = false;
            let mut objects = published.iter().copied().peekable();
            let mut baseline = client.states.iter().map(|(&id, state)| (id, state)).peekable();
            let mut sent = client.last_sent.iter().map(|(&id, &seq)| (id, seq)).peekable();
            let mut previous = client.changes.iter().copied().peekable();
            next_changes.clear();
            // The last eligible publication before the promotion deadline
            // matters for sparse tiers. A missed idle slot costs another four
            // publications by default. Keep the actual age and cadence intact.
            let promotion = (u64::from(config.snapshot_hz) * 3).div_ceil(10).max(1);
            let mut note_change = |id, tier, priority, critical, motion, last_sent, divisor: u64| {
                let start = take_ordered(&mut previous, id)
                    .unwrap_or(ChangeStart { tick, seq, tier });
                next_changes.push((id, start));
                let waiting_since = start.seq.max(last_sent);
                let cadence = match tier {
                    InterestTier::Near => 1,
                    InterestTier::FarMoving => far_divisor,
                    InterestTier::FarIdle => idle_divisor,
                };
                // Order by the cost of deferring this update once more,
                // bounded to avoid an arbitrarily distant deadline at large divisors.
                // After a crowded overflow, reserve the same one-publication
                // lead for near changes as for a moving NPC at half rate.
                // Keep sparse sessions and critical records unchanged.
                let lead = if client.stagger && matches!(tier, InterestTier::Near) {
                    1
                } else {
                    divisor.saturating_sub(1)
                };
                let gap = lead.min(promotion - 1);
                let deadline = waiting_since.saturating_add(promotion - gap);
                if critical {
                    (DeliveryRank::Critical, last_sent)
                } else if seq >= deadline {
                    (DeliveryRank::Waiting, deadline)
                } else if motion {
                    (DeliveryRank::MotionChange, last_sent)
                } else if seq.saturating_sub(start.seq) >= cadence {
                    // Join High rotation after one missed period. Keep this
                    // position when awaiting an ACK. Cadence still applies.
                    (DeliveryRank::Regular(SendPriority::High), last_sent)
                } else {
                    (DeliveryRank::Regular(priority), last_sent)
                }
            };
            for &id in &visible {
                let Some((state, kind, moving, recent, cover_motion)) = take_ordered(&mut objects, id) else {
                    continue;
                };
                active_cover |= state.npc.is_some_and(|npc| npc.cover.is_some());
                let shot_tick = state.npc.and_then(|npc| npc.last_shot_tick);
                let air_since_tick = state.npc.and_then(|npc| npc.air_since_tick);
                let death_tick = state.npc.and_then(|npc| npc.death_tick);
                active_air |= air_since_tick.is_some();
                active_death |= death_tick.is_some_and(|onset| {
                    client.acked_tick.raw() < onset.saturating_add(death_window_ticks)
                });
                active_shot |= state.flags & FLAG_ALIVE != 0 && shot_tick.is_some_and(|shot| {
                    // Send the first publication at or past the end of recoil,
                    // and recover if that publication was lost.
                    client.acked_tick.raw() < shot.saturating_add(shot_window_ticks)
                });
                let dist_sq = distance_sq(client.viewer, state.position);
                let near = dist_sq <= near_sq;
                let player_like = is_player_kind(kind);
                if player_like || near || recent {
                    high_entities += 1;
                } else if moving {
                    normal_entities += 1;
                } else {
                    low_entities += 1;
                }
                let (tier, tier_divisor) = if player_like || near {
                    full_rate_entities += 1;
                    (InterestTier::Near, 1u64)
                } else if moving {
                    far_rate_entities += 1;
                    (InterestTier::FarMoving, far_divisor)
                } else {
                    idle_rate_entities += 1;
                    (InterestTier::FarIdle, idle_divisor)
                };
                let Some(base_state) = take_ordered(&mut baseline, id) else {
                    // Spawn record (new object, entered the interest set, or missing baseline).
                    let record = SpawnRecord::new(id, kind, *state);
                    let cost = spawn_record_cost_with(&mut scratch, &record);
                    let active_motion = air_since_tick.is_some() || death_tick.is_some_and(|onset| {
                        tick.raw() < onset.saturating_add(death_window_ticks)
                    });
                    let priority = if player_like || near || active_motion {
                        SendPriority::High
                    } else if recent || moving {
                        SendPriority::Normal
                    } else {
                        SendPriority::Low
                    };
                    let last_sent = take_ordered(&mut sent, id).unwrap_or(0);
                    let (rank, rotation) =
                        note_change(id, tier, priority, player_like || active_motion, false, last_sent, 1);
                    pending.push(PendingRecord {
                        kind: PendingKind::Spawn(record),
                        priority,
                        rank,
                        rotation,
                        distance_sq: dist_sq,
                        object_id: id,
                        cost,
                    });
                    continue;
                };
                let mask = diff_mask(base_state, state);
                if mask.is_empty() {
                    continue;
                }
                let pose_changed = base_state.npc.and_then(|npc| npc.cover)
                    != state.npc.and_then(|npc| npc.cover);
                let settling = cover_motion && mask.intersects(NetFieldMask::POSITION.union(NetFieldMask::ROTATION));
                let shot_changed = base_state.npc.and_then(|npc| npc.last_shot_tick) != shot_tick;
                let onset_changed = base_state.npc.and_then(|npc| npc.air_since_tick) != air_since_tick
                    || base_state.npc.and_then(|npc| npc.death_tick) != death_tick;
                let hp_or_flags_changed = mask.intersects(NetFieldMask::HP.union(NetFieldMask::FLAGS));
                let full_rate = pose_changed || settling || hp_or_flags_changed || shot_changed
                    || onset_changed || air_since_tick.is_some();
                // Crossing the NPC speed threshold is a pose update. Keep its full
                // cadence and High class, but rotate with older poses instead of
                // taking the absolute priority of health, life and team changes.
                let motion_only_flag = kind == KIND_NPC
                    && (base_state.flags ^ state.flags) == FLAG_MOVING;
                // Preserve the first muzzle action during the transition out of cover.
                let critical = pose_changed || settling || onset_changed || (cover_motion && shot_changed)
                    || (hp_or_flags_changed && (!motion_only_flag || mask.intersects(NetFieldMask::HP)));
                let priority = if full_rate || player_like || near || recent {
                    SendPriority::High
                } else if moving {
                    SendPriority::Normal
                } else {
                    SendPriority::Low
                };
                let divisor = if full_rate || player_like { 1u64 } else { tier_divisor };
                // Distance-based skip below epsilon for far position-only changes: the change
                // accumulates against the acknowledged baseline until it exceeds the epsilon.
                if !critical
                    && air_since_tick.is_none()
                    && !player_like
                    && !near
                    && is_position_only(mask)
                    && far_epsilon > 0.0
                {
                    let moved = distance_sq(base_state.position, state.position).sqrt();
                    if moved.is_finite() && moved < far_epsilon {
                        stats.epsilon_skipped += 1;
                        client.traffic.epsilon_skipped += 1;
                        continue;
                    }
                }
                let last_sent = take_ordered(&mut sent, id).unwrap_or(0);
                let (rank, rotation) = note_change(
                    id, tier, priority, critical, motion_only_flag, last_sent, divisor,
                );
                let (rank, rotation) = if shot_changed && !critical {
                    (DeliveryRank::NpcShot, last_sent)
                } else {
                    (rank, rotation)
                };
                // Do not align a whole crowded tier on a single snapshot.
                // Keep the phase stable across interest churn, and leave at
                // least a divisor between regular sends when changing phase.
                if divisor > 1 {
                    let stagger = client.stagger && kind == KIND_NPC;
                    let phase = if stagger { u64::from(id) % divisor } else { 0 };
                    // After two extra promotion windows, allow an off-phase retry
                    // if a critical record took its slot. Still enforce the minimum
                    // interval between sends, including retries before an ACK.
                    let overdue = stagger && rank == DeliveryRank::Waiting
                        && seq.saturating_sub(rotation) >= promotion.saturating_mul(2);
                    if (!overdue && seq % divisor != phase)
                        || (stagger && seq.saturating_sub(last_sent) < divisor)
                    {
                        stats.rate_skipped += 1;
                        client.traffic.rate_skipped += 1;
                        continue;
                    }
                }
                let start = payloads.len();
                payloads.write(state, mask);
                let end = payloads.len();
                let payload_len = end - start;
                let cost = varint_len_u32(id)
                    + varint_len_u32(payload_len as u32)
                    + payload_len;
                pending.push(PendingRecord {
                    kind: PendingKind::Object(start..end),
                    priority,
                    rank,
                    rotation,
                    distance_sq: dist_sq,
                    object_id: id,
                    cost,
                });
            }
            std::mem::swap(&mut client.changes, &mut next_changes);
            {
                let traffic = &mut client.traffic;
                traffic.visible_entities = visible.len();
                traffic.high_entities = high_entities;
                traffic.normal_entities = normal_entities;
                traffic.low_entities = low_entities;
                traffic.full_rate_entities = full_rate_entities;
                traffic.far_rate_entities = far_rate_entities;
                traffic.idle_rate_entities = idle_rate_entities;
            }
            // If all changes reverted while an ACK was missing, probe the base
            // with an empty delta. A client that saw the update re-ACKs it and
            // one that missed it confirms the original state. Never probe idle peers.
            // Advance the animation clock even when no object update fits.
            let clock = active_cover || active_shot || active_air || active_death;
            let probe = fixed <= budget_bytes
                && (clock || (pending.is_empty() && !client.sent.is_empty()
                    && seq.saturating_sub(client.last_delta_seq) >= resend_window));
            if pending.is_empty() && !probe {
                stats.empty_skipped += 1;
                continue;
            }
            // Critical gameplay and lifecycle changes win. Rotate within
            // each class by deadline or last send, then distance and id.
            let available = budget_bytes.saturating_sub(fixed);
            let total = pending.iter().map(|record| record.cost).sum::<usize>();
            let mut used = total;
            let limited = total > available;
            if limited {
                // Do not change sparse sessions. Once a crowded snapshot has
                // overflowed, keep the same phase for this peer until rejoin.
                if visible.len() >= 64 {
                    client.stagger = true;
                }
                order.clear();
                order.extend(0..pending.len());
                order.sort_unstable_by_key(|&index| {
                    let record = &pending[index];
                    (
                        record.rank,
                        record.rotation,
                        record.distance_sq.to_bits(),
                        record.object_id,
                    )
                });
                selected.clear();
                selected.resize(pending.len(), false);
                used = 0;
                for &index in &order {
                    let record = &pending[index];
                    if used.saturating_add(record.cost) <= available {
                        used += record.cost;
                        selected[index] = true;
                    } else {
                        stats.dropped_records += 1;
                        client.traffic.dropped_records += 1;
                    }
                }
            }
            let mut delta = SnapshotDelta::new(tick, header);
            let mut counts = SendCounts::default();
            for (index, record) in pending.drain(..).enumerate() {
                if limited && !selected[index] {
                    continue;
                }
                counts.add(record.priority);
                match record.kind {
                    PendingKind::Spawn(spawn) => delta.spawns.push(spawn),
                    PendingKind::Despawn => delta.despawns.push(record.object_id),
                    PendingKind::Object(range) => {
                        delta.objects.push(ObjectDelta::new(
                            record.object_id,
                            payloads.as_slice()[range].to_vec(),
                        ));
                    }
                }
            }
            delta.spawns.sort_by_key(|spawn| spawn.object_id);
            delta.despawns.sort_unstable();
            delta.objects.sort_by_key(|object| object.object_id);
            if delta.objects.len() > MAX_SPAWNS {
                // Unreachable in practice: `objects` is a subset of `visible <= MAX_SPAWNS`.
                delta.objects.truncate(MAX_SPAWNS);
            }
            if delta.despawns.len() > MAX_DESPOWNS {
                delta.despawns.truncate(MAX_DESPOWNS);
            }
            if !probe && delta.spawns.is_empty() && delta.despawns.is_empty() && delta.objects.is_empty() {
                continue;
            }
            let bytes = fixed + used;
            let fingerprint = delta_fingerprint(&delta);
            // Plan 69 R3: retries of an identical unacknowledged delta use a bounded backoff
            // timer (doubled per refusal streak, capped) instead of a per-publish retry.
            let delta_delay = resend_window
                .saturating_mul(1u64 << client.consecutive_failures.min(4))
                .min(MAX_HOST_RETRY_WINDOW_SNAPSHOTS.max(resend_window));
            if !client.sent.is_empty()
                && client.last_delta_fingerprint == fingerprint
                && seq.saturating_sub(client.last_delta_seq) < delta_delay
            {
                stats.coalesced += 1;
                client.traffic.coalesced += 1;
                continue;
            }
            if fingerprint != 0 && client.blocked_fingerprint == fingerprint {
                stats.sends_suppressed += 1;
                client.traffic.sends_suppressed += 1;
                continue;
            }
            let mut undo = Vec::new();
            for spawn in &delta.spawns {
                undo.push((
                    spawn.object_id,
                    client.last_sent.insert(spawn.object_id, seq),
                ));
            }
            for object in &delta.objects {
                undo.push((
                    object.object_id,
                    client.last_sent.insert(object.object_id, seq),
                ));
            }
            for &id in &delta.despawns {
                undo.push((id, client.last_sent.remove(&id)));
            }
            let retried = !client.sent.is_empty();
            let spawned: Vec<u32> = delta.spawns.iter().map(|spawn| spawn.object_id).collect();
            let updated: Vec<u32> = delta.objects.iter().map(|object| object.object_id).collect();
            let despawned = delta.despawns.clone();
            record_send(
                &mut outgoing,
                stats,
                client,
                peer,
                SnapshotSend {
                    tick,
                    full: false,
                    messages: vec![NetMessage::Delta(delta)],
                    channel: Channel::Unreliable,
                    estimated_bytes: bytes,
                    spawned,
                    updated,
                    despawned,
                    fingerprint,
                    last_sent_undo: undo,
                    retried,
                },
                counts,
                seq,
            );
        }
        outgoing
    }
}
