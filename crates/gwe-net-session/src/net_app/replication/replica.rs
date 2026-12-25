use std::collections::BTreeMap;

use gwe_net::{DeltaReplica, ObjectState, SnapshotDelta, Tick};

use super::config::FLAG_ALIVE;

// ---------------------------------------------------------------------------------------------
// Client replica
// ---------------------------------------------------------------------------------------------

/// Client-side counters (diagnostics, tests and benchmarks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientReplicationStats {
    /// Full snapshots applied.
    pub full_snapshots: u64,
    /// Incremental deltas applied.
    pub deltas_applied: u64,
    /// Snapshots ignored as stale (`tick <= replica.tick`).
    pub stale_ignored: u64,
    /// Deltas whose `base_tick` did not match the replica tick.
    pub missing_base: u64,
    /// `SnapshotRequest`s queued.
    pub snapshot_requests: u64,
    /// Spawn records applied.
    pub spawns_applied: u64,
    /// Despawn records applied.
    pub despawns_applied: u64,
    /// Object records applied.
    pub objects_applied: u64,
}

/// Outcome of [`ClientReplication::apply`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientApplyOutcome {
    /// `true` when the replica changed.
    pub applied: bool,
    /// `true` when a full snapshot replaced the replica.
    pub full: bool,
    /// `SnapshotAck` tick to send to the host, if any.
    pub ack: Option<Tick>,
    /// `true` when the caller should send `SnapshotRequest` (reliable).
    pub request_snapshot: bool,
    /// Object records merged (spawns + updates).
    pub updated_objects: usize,
    /// Spawn records in the applied snapshot.
    pub spawns: usize,
    /// Despawn records in the applied snapshot.
    pub despawns: usize,
}

/// Client-side replicated world view: [`DeltaReplica`] + object kinds + ack/resync bookkeeping.
#[derive(Clone, Debug, Default)]
pub struct ClientReplication {
    replica: DeltaReplica,
    kinds: BTreeMap<u32, u16>,
    stats: ClientReplicationStats,
    requested: bool,
}

impl ClientReplication {
    /// Empty replica (`tick == 0`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Tick of the last applied snapshot.
    pub fn tick(&self) -> Tick {
        self.replica.tick()
    }

    /// Number of replicated objects.
    pub fn len(&self) -> usize {
        self.replica.len()
    }
    /// `true` when no object is replicated yet.
    pub fn is_empty(&self) -> bool {
        self.replica.is_empty()
    }

    /// Replicated state of `object_id`.
    pub fn object(&self, object_id: u32) -> Option<&ObjectState> {
        self.replica.object(object_id)
    }

    /// Kind of `object_id`, if replicated.
    pub fn kind(&self, object_id: u32) -> Option<u16> {
        self.kinds.get(&object_id).copied()
    }
    /// Replicated object ids ascending.

    /// Wave 22C: applies an authoritative `Damage` event to the replicated object's HP.
    /// Returns the new HP, or `None` when the object is not replicated.
    pub fn apply_event_damage(&mut self, object_id: u32, amount: f32) -> Option<f32> {
        self.replica.apply_damage(object_id, amount)
    }

    /// Wave 22C: applies an authoritative `Death` event (HP 0, alive flag cleared).
    pub fn apply_event_death(&mut self, object_id: u32) -> bool {
        self.replica.mark_dead(object_id, FLAG_ALIVE)
    }

    /// Wave 22C: applies an authoritative `ItemPicked` event (item removed immediately; the
    /// next snapshot delta would despawn it anyway).
    pub fn apply_event_pickup(&mut self, object_id: u32) -> bool {
        let removed = self.replica.remove_object(object_id);
        if removed {
            self.kinds.remove(&object_id);
            self.stats.despawns_applied += 1;
        }
        removed
    }
    pub fn object_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.replica.object_ids()
    }

    /// Replicated `(object_id, kind, state)` in ascending id order.
    pub fn objects(&self) -> impl Iterator<Item = (u32, u16, &ObjectState)> + '_ {
        self.replica.object_ids().map(|object_id| {
            let kind = self.kinds.get(&object_id).copied().unwrap_or(0);
            let state = self
                .replica
                .object(object_id)
                .expect("replica id iterator yields live objects");
            (object_id, kind, state)
        })
    }

    /// Client replication counters.
    pub fn stats(&self) -> ClientReplicationStats {
        self.stats
    }

    /// Applies one `NetMessage::Delta` payload (full snapshot or delta) to the replica.
    pub fn apply(&mut self, delta: &SnapshotDelta) -> ClientApplyOutcome {
        let mut outcome = ClientApplyOutcome::default();
        if delta.header.is_full() {
            if self.replica.tick() != Tick::ZERO && delta.tick <= self.replica.tick() {
                self.stats.stale_ignored += 1;
                outcome.ack = Some(self.replica.tick());
                return outcome;
            }
            match self.replica.apply(delta) {
                Ok(applied) => {
                    self.kinds.clear();
                    for spawn in &delta.spawns {
                        self.kinds.insert(spawn.object_id, spawn.kind);
                    }
                    self.stats.full_snapshots += 1;
                    self.stats.spawns_applied += delta.spawns.len() as u64;
                    self.stats.despawns_applied += delta.despawns.len() as u64;
                    self.stats.objects_applied += delta.objects.len() as u64;
                    self.requested = false;
                    outcome.applied = true;
                    outcome.full = true;
                    outcome.ack = Some(applied.tick);
                    outcome.updated_objects = applied.applied;
                    outcome.spawns = delta.spawns.len();
                    outcome.despawns = delta.despawns.len();
                }
                Err(error) => {
                    log::debug!("net: invalid full snapshot: {error}");
                    self.request_resync(&mut outcome);
                }
            }
            return outcome;
        }
        if self.replica.tick() == Tick::ZERO {
            self.stats.missing_base += 1;
            self.request_resync(&mut outcome);
            return outcome;
        }
        if delta.header.base_tick == self.replica.tick() {
            if delta.tick <= self.replica.tick() {
                self.stats.stale_ignored += 1;
                outcome.ack = Some(self.replica.tick());
                return outcome;
            }
            match self.replica.apply(delta) {
                Ok(applied) => {
                    for spawn in &delta.spawns {
                        self.kinds.insert(spawn.object_id, spawn.kind);
                    }
                    for &object_id in &delta.despawns {
                        self.kinds.remove(&object_id);
                    }
                    self.stats.deltas_applied += 1;
                    self.stats.spawns_applied += delta.spawns.len() as u64;
                    self.stats.despawns_applied += delta.despawns.len() as u64;
                    self.stats.objects_applied += delta.objects.len() as u64;
                    outcome.applied = true;
                    outcome.ack = Some(applied.tick);
                    outcome.updated_objects = applied.applied;
                    outcome.spawns = delta.spawns.len();
                    outcome.despawns = delta.despawns.len();
                }
                Err(error) => {
                    log::debug!("net: snapshot delta rejected: {error}");
                    self.request_resync(&mut outcome);
                }
            }
            return outcome;
        }
        // Base mismatch. A lower base means the host has not seen our ack yet: repeat the ack
        // of the replica tick so the host rebases. A higher base cannot be satisfied: ask for a
        // full snapshot.
        self.stats.missing_base += 1;
        outcome.ack = Some(self.replica.tick());
        if delta.header.base_tick > self.replica.tick() {
            self.request_resync(&mut outcome);
        }
        outcome
    }

    fn request_resync(&mut self, outcome: &mut ClientApplyOutcome) {
        if !self.requested {
            self.requested = true;
            self.stats.snapshot_requests += 1;
            outcome.request_snapshot = true;
        }
    }
}
