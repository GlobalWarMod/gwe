use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Instant;

use gwe_core::EntityId;
use gwe_net::{
    diff_mask, Channel, DeltaHeader, DeltaWriter, InterestObject, NetFieldMask, ObjectDelta,
    ObjectState, SnapshotDelta, SpawnRecord, Tick, MAX_DESPOWNS, MAX_SPAWNS,
};

use super::config::ReplicatedObject;
use super::policy::{
    delta_fingerprint, delta_fixed_overhead, distance_sq, is_moving, is_player_kind,
    is_position_only, spawn_record_cost_with, varint_len_u32, Outgoing, PendingKind,
    PendingRecord, SendCounts, SendPriority,
};
use super::state::{record_send, HostReplication};

impl HostReplication {
    /// Publishes the world state at `tick` and returns the per-client messages to send.
    ///
    /// `objects` may be in any order; duplicates keep the last entry and new objects are
    /// registered in ascending `key` order (deterministic host-authoritative ids).
    ///
    /// Wave 23B policy: per-client interest set with hysteresis/sectors, near/far cadence
    /// tiers, priority-ordered budget selection and stale-delta coalescing (see the module
    /// docs and [`ReplicationConfig`]).
    pub fn replicate(&mut self, tick: Tick, objects: &[ReplicatedObject]) -> Vec<Outgoing> {
        // `Tick::ZERO` is the full-snapshot sentinel of `DeltaHeader::base_tick`; snapshot ticks
        // are always >= 1.
        let tick = if tick.raw() == 0 { Tick::new(1) } else { tick };
        self.last_publish = Some(Instant::now());
        self.publish_seq += 1;
        let seq = self.publish_seq;
        let config = self.config;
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
            let last_change = &mut self.last_change;
            last_change.retain(|id, _| current.contains_key(id));
            for (&id, state) in &current {
                let changed = match previous.get(&id) {
                    Some(prev) => !diff_mask(prev, state).is_empty(),
                    None => true,
                };
                if changed {
                    last_change.insert(id, seq);
                }
            }
        }
        let current = Arc::new(current);
        self.current = current.clone();
        self.snapshots.push_back((tick, current.clone()));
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
        let far_epsilon = config.far_position_epsilon_m.max(0.0);
        let budget_bytes = config.snapshot_budget_bytes();

        let kinds = &self.kinds;
        let snapshots = &self.snapshots;
        let clients = &mut self.clients;
        let stats = &mut self.stats;
        let last_change = &self.last_change;
        let mut scratch = DeltaWriter::new();
        let mut outgoing: Vec<Outgoing> = Vec::new();
        for (&peer, client) in clients.iter_mut() {
            client
                .interest
                .update(client.viewer, &interest_objects, client.visible_sectors.as_deref());
            let mut visible: BTreeSet<u32> = client.interest.set().clone();
            if visible.len() > MAX_SPAWNS {
                visible = visible.into_iter().take(MAX_SPAWNS).collect();
            }
            client.last_sent.retain(|id, _| visible.contains(id));
            let baseline_available = client.has_full
                && snapshots
                    .iter()
                    .any(|(snapshot_tick, _)| *snapshot_tick == client.acked_tick);
            if !baseline_available {
                // Full snapshot: every visible object with full state; client replaces its
                // replica. Full snapshots are a one-time burst and bypass the budget.
                let header = DeltaHeader::default();
                let mut delta = SnapshotDelta::new(tick, header);
                let mut counts = SendCounts::default();
                let mut bytes = delta_fixed_overhead(tick, &header);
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
                        let record = SpawnRecord::new(id, kind, *state);
                        bytes += spawn_record_cost_with(&mut scratch, &record);
                        delta.spawns.push(record);
                    }
                }
                let fingerprint = delta_fingerprint(&delta);
                if !client.sent.is_empty()
                    && client.last_delta_fingerprint == fingerprint
                    && seq.saturating_sub(client.last_delta_seq) < resend_window
                {
                    stats.coalesced += 1;
                    client.traffic.coalesced += 1;
                    continue;
                }
                for spawn in &delta.spawns {
                    client.last_sent.insert(spawn.object_id, seq);
                }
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
                    tick,
                    delta,
                    Channel::ReliableUnordered,
                    bytes,
                    counts,
                    fingerprint,
                    seq,
                );
                continue;
            };

            // Delta against the client's acknowledged baseline snapshot.
            let header = DeltaHeader {
                base_tick: client.acked_tick,
                acked_tick: Tick::ZERO,
                ack_bits: 0,
            };
            let fixed = delta_fixed_overhead(tick, &header);
            let mut pending: Vec<PendingRecord> = Vec::new();
            // Despawns: lifecycle records, always eligible and selected first under a budget.
            for &id in client.states.keys() {
                if !visible.contains(&id) {
                    pending.push(PendingRecord {
                        kind: PendingKind::Despawn,
                        priority: SendPriority::High,
                        critical: true,
                        last_sent: client.last_sent.get(&id).copied().unwrap_or(0),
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
            for &id in &visible {
                let Some(state) = current.get(&id) else {
                    continue;
                };
                let kind = kinds.get(&id).copied().unwrap_or(0);
                let dist_sq = distance_sq(client.viewer, state.position);
                let near = dist_sq <= near_sq;
                let player_like = is_player_kind(kind);
                let moving = is_moving(state);
                let recent = seq.saturating_sub(last_change.get(&id).copied().unwrap_or(0))
                    <= recent_window;
                if player_like || near || recent {
                    high_entities += 1;
                } else if moving {
                    normal_entities += 1;
                } else {
                    low_entities += 1;
                }
                let tier_divisor = if player_like || near {
                    full_rate_entities += 1;
                    1u64
                } else if moving {
                    far_rate_entities += 1;
                    far_divisor
                } else {
                    idle_rate_entities += 1;
                    idle_divisor
                };
                let base_state = client.states.get(&id).copied();
                let Some(base_state) = base_state else {
                    // Spawn record (new object, entered the interest set, or missing baseline).
                    let record = SpawnRecord::new(id, kind, *state);
                    let cost = spawn_record_cost_with(&mut scratch, &record);
                    let priority = if player_like || near {
                        SendPriority::High
                    } else if recent || moving {
                        SendPriority::Normal
                    } else {
                        SendPriority::Low
                    };
                    pending.push(PendingRecord {
                        kind: PendingKind::Spawn(record),
                        priority,
                        critical: player_like,
                        last_sent: client.last_sent.get(&id).copied().unwrap_or(0),
                        distance_sq: dist_sq,
                        object_id: id,
                        cost,
                    });
                    continue;
                };
                let mask = diff_mask(&base_state, state);
                if mask.is_empty() {
                    continue;
                }
                let critical = mask.intersects(NetFieldMask::HP.union(NetFieldMask::FLAGS));
                let priority = if critical || player_like || near || recent {
                    SendPriority::High
                } else if moving {
                    SendPriority::Normal
                } else {
                    SendPriority::Low
                };
                let divisor = if critical || player_like { 1u64 } else { tier_divisor };
                // Distance-based skip below epsilon for far position-only changes: the change
                // accumulates against the acknowledged baseline until it exceeds the epsilon.
                if !critical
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
                if divisor > 1 && seq % divisor != 0 {
                    stats.rate_skipped += 1;
                    client.traffic.rate_skipped += 1;
                    continue;
                }
                scratch.clear();
                scratch.write(state, mask);
                let payload_len = scratch.len();
                let cost = varint_len_u32(id)
                    + varint_len_u32(payload_len as u32)
                    + payload_len;
                pending.push(PendingRecord {
                    kind: PendingKind::Object(mask),
                    priority,
                    critical,
                    last_sent: client.last_sent.get(&id).copied().unwrap_or(0),
                    distance_sq: dist_sq,
                    object_id: id,
                    cost,
                });
            }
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
            if pending.is_empty() {
                stats.empty_skipped += 1;
                continue;
            }
            // Budget selection: priority class first (High -> Normal -> Low), then critical
            // records, oldest `last_sent` (fair rotation of deferred records), distance and id.
            let order: Vec<usize> = if budget_bytes == usize::MAX {
                (0..pending.len()).collect()
            } else {
                let mut order: Vec<usize> = (0..pending.len()).collect();
                order.sort_unstable_by_key(|&index| {
                    let record = &pending[index];
                    (
                        record.priority as u8,
                        u8::from(!record.critical),
                        record.last_sent,
                        record.distance_sq.to_bits(),
                        record.object_id,
                    )
                });
                order
            };
            let available = if budget_bytes == usize::MAX {
                usize::MAX
            } else {
                budget_bytes.saturating_sub(fixed)
            };
            let mut selected: Vec<bool> = vec![false; pending.len()];
            let mut used = 0usize;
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
            let mut delta = SnapshotDelta::new(tick, header);
            let mut counts = SendCounts::default();
            for (index, record) in pending.into_iter().enumerate() {
                if !selected[index] {
                    continue;
                }
                counts.add(record.priority);
                match record.kind {
                    PendingKind::Spawn(spawn) => delta.spawns.push(spawn),
                    PendingKind::Despawn => delta.despawns.push(record.object_id),
                    PendingKind::Object(mask) => {
                        let Some(state) = current.get(&record.object_id) else {
                            continue;
                        };
                        scratch.clear();
                        scratch.write(state, mask);
                        delta.objects.push(ObjectDelta::new(
                            record.object_id,
                            scratch.as_slice().to_vec(),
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
            if delta.spawns.is_empty() && delta.despawns.is_empty() && delta.objects.is_empty() {
                continue;
            }
            let bytes = fixed + used;
            let fingerprint = delta_fingerprint(&delta);
            if !client.sent.is_empty()
                && client.last_delta_fingerprint == fingerprint
                && seq.saturating_sub(client.last_delta_seq) < resend_window
            {
                stats.coalesced += 1;
                client.traffic.coalesced += 1;
                continue;
            }
            for spawn in &delta.spawns {
                client.last_sent.insert(spawn.object_id, seq);
            }
            for object in &delta.objects {
                client.last_sent.insert(object.object_id, seq);
            }
            for &id in &delta.despawns {
                client.last_sent.remove(&id);
            }
            record_send(
                &mut outgoing,
                stats,
                client,
                peer,
                tick,
                delta,
                Channel::Unreliable,
                bytes,
                counts,
                fingerprint,
                seq,
            );
        }
        outgoing
    }
}
