use std::collections::{BTreeMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use gwe_net::{
    spawns_checksum, DeltaHeader, DeltaReplica, GameEvent, ObjectState, SnapshotDelta,
    SnapshotPart, SpawnRecord, Tick, MAX_SNAPSHOT_PARTS, MAX_SNAPSHOT_TOTAL_BYTES, MAX_SPAWNS,
};

use super::config::ASSEMBLY_TIMEOUT_MS;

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
    // ---- plan 53 N2 split full-snapshot assembly ----------------------------------------
    /// `SnapshotPart` messages received (any part, including duplicates/stale).
    pub snapshot_parts_received: u64,
    /// Parts of an already received index (ignored, bytes/spawns not counted twice).
    pub duplicate_parts: u64,
    /// Parts of an older build/tick (or older than the applied replica) ignored.
    pub stale_parts: u64,
    /// Parts arriving ahead of the next expected contiguous index.
    pub reordered_parts: u64,
    /// Assemblies discarded because the time limit expired (resync requested).
    pub assembly_timeouts: u64,
    /// Assemblies discarded for inconsistent metadata/totals/checksum/order (resync requested).
    pub assembly_invalid: u64,
    /// Assemblies started.
    pub assemblies_started: u64,
    /// Assemblies completed and applied atomically as full snapshots.
    pub assemblies_completed: u64,
    /// Incomplete assemblies superseded by a newer build or a complete full delta.
    pub assemblies_abandoned: u64,
    /// Incremental deltas ignored while a full snapshot assembly was in progress.
    pub deltas_during_assembly: u64,
    /// Peak wire bytes buffered by an in-progress assembly.
    pub assembly_bytes_peak: u64,
    /// Peak spawn records buffered by an in-progress assembly.
    pub assembly_spawns_peak: u64,
}

/// Outcome of [`ClientReplication::apply`] / [`ClientReplication::apply_part`].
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

/// In-progress split full snapshot assembly (plan 53 N2), kept **away** from the live
/// [`DeltaReplica`]: nothing changes in the replica until every part arrived and the totals
/// and checksum verify, so a partial/lost/duplicated/foreign part can never install a partial
/// state or advance the acknowledged base.
#[derive(Clone, Debug)]
struct SnapshotAssembly {
    build_id: u64,
    tick: Tick,
    part_count: u32,
    total_bytes: u32,
    total_spawns: u32,
    checksum: u64,
    parts: Vec<Option<Vec<SpawnRecord>>>,
    received_parts: u32,
    received_spawns: u32,
    received_bytes: u64,
    next_expected: u32,
    started: Instant,
}

impl SnapshotAssembly {
    fn new(part: &SnapshotPart, now: Instant) -> Self {
        Self {
            build_id: part.build_id,
            tick: part.tick,
            part_count: part.part_count,
            total_bytes: part.total_bytes,
            total_spawns: part.total_spawns,
            checksum: part.checksum,
            parts: vec![None; part.part_count as usize],
            received_parts: 0,
            received_spawns: 0,
            received_bytes: 0,
            next_expected: 0,
            started: now,
        }
    }

    fn matches(&self, part: &SnapshotPart) -> bool {
        self.build_id == part.build_id
            && self.tick == part.tick
            && self.part_count == part.part_count
            && self.total_bytes == part.total_bytes
            && self.total_spawns == part.total_spawns
            && self.checksum == part.checksum
    }
}

/// Number of recently applied `GameEvent`s remembered for one-shot effect dedupe
/// (plan 66 G1). Bounded so a long session never grows the ledger without limit.
const EVENT_LEDGER_CAPACITY: usize = 512;

/// Outcome of [`ClientReplication::note_event`] for one authoritative `GameEvent`
/// (plan 66 G1): effects (sound, reaction, HUD indication, Lua named events) are applied
/// once; stale packets of an older event-stream tick are dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventDisposition {
    /// The event is new: apply its one-shot effects.
    Apply,
    /// The same event (same packet tick, position and payload) was already applied.
    Duplicate,
    /// The packet is older than the event-stream tick already applied (stale epoch/tick).
    Stale,
}

/// Identity of one event inside a `GameEvents` packet. Protocol v5 carries no per-event
/// sequence, so identity is the packet tick, the event position in the packet, its kind,
/// target and a payload fingerprint: redelivery of the same packet maps to the same key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct AppliedEventKey {
    tick: u64,
    index: u16,
    kind: u8,
    target: u32,
    detail: u64,
}

impl AppliedEventKey {
    fn new(packet_tick: Tick, index: u16, event: &GameEvent) -> Self {
        let (kind, target, detail) = match event {
            GameEvent::Damage {
                target,
                amount,
                source,
            } => (
                1u8,
                *target,
                fnv_u64(u64::from(source.raw()), &amount.to_bits().to_le_bytes()),
            ),
            GameEvent::Death {
                target,
                killer,
                killer_object,
            } => (
                2u8,
                *target,
                (u64::from(killer.raw()) << 32) | u64::from(*killer_object),
            ),
            GameEvent::ItemPicked { item, peer, section } => (
                3u8,
                *item,
                fnv_u64(u64::from(peer.raw()), section.as_bytes()),
            ),
            GameEvent::Sound {
                source,
                kind,
                position,
                radius,
            } => {
                let mut detail = fnv_u64(u64::from(*kind), &radius.to_bits().to_le_bytes());
                for component in position {
                    detail = fnv_u64(detail, &component.to_bits().to_le_bytes());
                }
                (4u8, *source, detail)
            }
            GameEvent::AnimEvent {
                object,
                clip,
                phase,
            } => (
                5u8,
                *object,
                (u64::from(*clip) << 32) | u64::from(phase.to_bits()),
            ),
        };
        Self {
            tick: packet_tick.raw(),
            index,
            kind,
            target,
            detail,
        }
    }
}

/// FNV-1a 64-bit mixing used for event payload fingerprints (`seed == 0` starts from the
/// FNV offset basis).
fn fnv_u64(seed: u64, bytes: &[u8]) -> u64 {
    let mut hash = if seed == 0 {
        0xcbf2_9ce4_8422_2325
    } else {
        seed
    };
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Client-side replicated world view: [`DeltaReplica`] + object kinds + ack/resync bookkeeping.
#[derive(Clone, Debug, Default)]
pub struct ClientReplication {
    replica: DeltaReplica,
    kinds: BTreeMap<u32, u16>,
    stats: ClientReplicationStats,
    requested: bool,
    assembly: Option<SnapshotAssembly>,
    /// Plan 66 G1: identity ledger of applied gameplay events (effects once).
    applied_events: VecDeque<AppliedEventKey>,
    applied_event_set: HashSet<AppliedEventKey>,
    /// Plan 66 G1: newest `GameEvents` packet tick applied (stale ones are dropped).
    last_event_tick: Option<Tick>,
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

    /// `true` while parts of a split full snapshot are being assembled.
    pub fn assembly_pending(&self) -> bool {
        self.assembly.is_some()
    }

    /// Number of parts received for the in-progress assembly (`0` when none).
    pub fn assembly_received_parts(&self) -> u32 {
        self.assembly
            .as_ref()
            .map_or(0, |assembly| assembly.received_parts)
    }

    /// Number of parts expected by the in-progress assembly (`0` when none).
    pub fn assembly_part_count(&self) -> u32 {
        self.assembly
            .as_ref()
            .map_or(0, |assembly| assembly.part_count)
    }

    /// Wire bytes buffered by the in-progress assembly (`0` when none).
    pub fn assembly_bytes_received(&self) -> u64 {
        self.assembly
            .as_ref()
            .map_or(0, |assembly| assembly.received_bytes)
    }

    /// Tick the in-progress assembly will apply (`Tick::ZERO` when none).
    pub fn assembly_tick(&self) -> Tick {
        self.assembly
            .as_ref()
            .map_or(Tick::ZERO, |assembly| assembly.tick)
    }

    /// Replicated state of `object_id`.
    pub fn object(&self, object_id: u32) -> Option<&ObjectState> {
        self.replica.object(object_id)
    }

    /// Kind of `object_id`, if replicated.
    pub fn kind(&self, object_id: u32) -> Option<u16> {
        self.kinds.get(&object_id).copied()
    }
    /// Tick of the newest `GameEvents` packet applied (`None` before the first one).
    pub fn event_stream_tick(&self) -> Option<Tick> {
        self.last_event_tick
    }

    /// `true` when a `GameEvents` packet stamped `packet_tick` is older than the event
    /// stream already applied (stale epoch/tick, plan 66 G1).
    pub fn is_stale_event_tick(&self, packet_tick: Tick) -> bool {
        self.last_event_tick
            .map_or(false, |last| packet_tick < last)
    }

    /// Registers one event of a `GameEvents` packet and tells the caller whether its
    /// one-shot effects must be applied (plan 66 G1).
    ///
    /// Protocol v5 carries no per-event sequence, so identity is the packet tick, the event
    /// position inside the packet, its kind/target and a payload fingerprint: redelivery of
    /// the same packet maps to the same key ([`EventDisposition::Duplicate`]). A packet tick
    /// older than the newest applied event tick is [`EventDisposition::Stale`].
    pub fn note_event(
        &mut self,
        packet_tick: Tick,
        index: u16,
        event: &GameEvent,
    ) -> EventDisposition {
        if self.is_stale_event_tick(packet_tick) {
            return EventDisposition::Stale;
        }
        self.last_event_tick = Some(packet_tick);
        let key = AppliedEventKey::new(packet_tick, index, event);
        if self.applied_event_set.contains(&key) {
            return EventDisposition::Duplicate;
        }
        self.applied_event_set.insert(key);
        self.applied_events.push_back(key);
        while self.applied_events.len() > EVENT_LEDGER_CAPACITY {
            if let Some(oldest) = self.applied_events.pop_front() {
                self.applied_event_set.remove(&oldest);
            }
        }
        EventDisposition::Apply
    }

    /// Replicated object ids ascending.
    pub fn object_ids(&self) -> impl Iterator<Item = u32> + '_ {
        self.replica.object_ids()
    }

    /// Wave 66A (plan 62 Q4 / plan 66 G1): applies an authoritative `Damage` event to the
    /// replicated object for **effects only**. Replicated HP is owned by the snapshot stream
    /// ([`ClientReplication::apply`]); the event never subtracts HP again, so a delayed
    /// event after a snapshot delta cannot double-apply the damage (100 -> 80 -> 60).
    ///
    /// Returns the authoritative replica HP (`None` when the object is not replicated or
    /// `amount` is not a finite non-negative number). Client-side prediction of NPC damage
    /// does not exist in this wave; any future prediction must be stored separately from
    /// the replica and cleared when a snapshot (authoritative state) arrives.
    pub fn apply_event_damage(&mut self, object_id: u32, amount: f32) -> Option<f32> {
        if !amount.is_finite() || amount < 0.0 {
            return None;
        }
        self.replica.object(object_id).map(|state| state.hp)
    }

    /// Wave 66A (plan 66 G1): applies an authoritative `Death` event for **effects only**.
    /// HP, the alive flag and existence are owned by the snapshot stream: the event never
    /// rewrites them, so it cannot resurrect a newer dead state or be undone by a stale
    /// snapshot. Returns `true` when the target is a replicated object.
    pub fn apply_event_death(&mut self, object_id: u32) -> bool {
        self.replica.object(object_id).is_some()
    }

    /// Wave 66A (plan 66 G1): applies an authoritative `ItemPicked` event for **effects
    /// only**. The item disappears from the replica when the authoritative despawn arrives
    /// in a snapshot delta; the event never removes the object itself. Returns `true` when
    /// the item is currently replicated.
    pub fn apply_event_pickup(&mut self, object_id: u32) -> bool {
        self.replica.object(object_id).is_some()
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

    /// Drops the in-progress assembly after the timeout and requests a resync (plan 53 N2).
    /// Called from the session poll loop; also checked on every applied message.
    pub fn expire_assembly(&mut self) -> ClientApplyOutcome {
        let mut outcome = ClientApplyOutcome::default();
        self.expire_assembly_at(Instant::now(), &mut outcome);
        outcome
    }

    fn expire_assembly_at(&mut self, now: Instant, outcome: &mut ClientApplyOutcome) {
        let expired = self.assembly.as_ref().map_or(false, |assembly| {
            now.duration_since(assembly.started) >= Duration::from_millis(ASSEMBLY_TIMEOUT_MS)
        });
        if expired {
            self.assembly = None;
            self.stats.assembly_timeouts += 1;
            self.request_resync(outcome);
        }
    }

    /// Applies one `NetMessage::SnapshotPart` (split full snapshot part, plan 53 N2).
    ///
    /// `envelope_bytes` is the exact wire size of the received message. Parts are assembled
    /// away from the live replica; only when every part arrived, byte/spawn totals match and
    /// the checksum verifies is the complete snapshot applied atomically and acknowledged.
    /// Duplicate, stale, reordered and inconsistent parts are counted and handled as
    /// documented on [`ClientReplicationStats`].
    pub fn apply_part(&mut self, part: &SnapshotPart, envelope_bytes: usize) -> ClientApplyOutcome {
        self.apply_part_at(part, envelope_bytes, Instant::now())
    }

    /// [`ClientReplication::apply_part`] with an explicit clock (deterministic timeout tests).
    pub fn apply_part_at(
        &mut self,
        part: &SnapshotPart,
        envelope_bytes: usize,
        now: Instant,
    ) -> ClientApplyOutcome {
        let mut outcome = ClientApplyOutcome::default();
        self.stats.snapshot_parts_received += 1;
        self.expire_assembly_at(now, &mut outcome);
        if part.tick == Tick::ZERO || part.part_count == 0 || part.part_index >= part.part_count {
            self.stats.assembly_invalid += 1;
            self.request_resync(&mut outcome);
            return outcome;
        }
        if self.replica.tick() != Tick::ZERO && part.tick <= self.replica.tick() {
            self.stats.stale_parts += 1;
            self.stats.stale_ignored += 1;
            outcome.ack = Some(self.replica.tick());
            return outcome;
        }
        enum Existing {
            None,
            Same,
            Replace,
            Stale,
            Corrupt,
        }
        let existing = match &self.assembly {
            None => Existing::None,
            Some(assembly) => {
                if part.tick < assembly.tick
                    || (part.tick == assembly.tick && part.build_id < assembly.build_id)
                {
                    Existing::Stale
                } else if assembly.matches(part) {
                    Existing::Same
                } else if part.tick == assembly.tick && part.build_id == assembly.build_id {
                    Existing::Corrupt
                } else {
                    Existing::Replace
                }
            }
        };
        match existing {
            Existing::Stale => {
                self.stats.stale_parts += 1;
                return outcome;
            }
            Existing::Corrupt => {
                self.assembly = None;
                self.stats.assembly_invalid += 1;
                self.request_resync(&mut outcome);
                return outcome;
            }
            Existing::Replace => {
                self.assembly = None;
                self.stats.assemblies_abandoned += 1;
            }
            Existing::None | Existing::Same => {}
        }
        if self.assembly.is_none() {
            if part.part_count > MAX_SNAPSHOT_PARTS
                || part.spawns.len() > MAX_SPAWNS
                || part.total_spawns as usize > MAX_SPAWNS
                || part.total_bytes as usize > MAX_SNAPSHOT_TOTAL_BYTES
                || envelope_bytes > MAX_SNAPSHOT_TOTAL_BYTES
            {
                self.stats.assembly_invalid += 1;
                self.request_resync(&mut outcome);
                return outcome;
            }
            self.assembly = Some(SnapshotAssembly::new(part, now));
            self.stats.assemblies_started += 1;
        }
        let mut duplicate = false;
        let mut invalid = false;
        let mut reordered = false;
        let mut complete = false;
        let mut peak_bytes = 0u64;
        let mut peak_spawns = 0u64;
        {
            let Some(assembly) = self.assembly.as_mut() else {
                return outcome;
            };
            let index = part.part_index as usize;
            if index >= assembly.parts.len() {
                invalid = true;
            } else if assembly.parts[index].is_some() {
                duplicate = true;
            } else {
                let new_bytes = assembly.received_bytes.saturating_add(envelope_bytes as u64);
                let new_spawns = assembly
                    .received_spawns
                    .saturating_add(part.spawns.len() as u32);
                if new_bytes > u64::from(assembly.total_bytes)
                    || new_spawns > assembly.total_spawns
                    || part.spawns.len() > MAX_SPAWNS
                {
                    invalid = true;
                } else {
                    assembly.parts[index] = Some(part.spawns.clone());
                    assembly.received_bytes = new_bytes;
                    assembly.received_spawns = new_spawns;
                    assembly.received_parts += 1;
                    if part.part_index == assembly.next_expected {
                        while assembly.next_expected < assembly.part_count
                            && assembly.parts[assembly.next_expected as usize].is_some()
                        {
                            assembly.next_expected += 1;
                        }
                    } else if part.part_index > assembly.next_expected {
                        reordered = true;
                    }
                    peak_bytes = new_bytes;
                    peak_spawns = u64::from(new_spawns);
                    complete = assembly.received_parts == assembly.part_count;
                }
            }
        }
        if duplicate {
            self.stats.duplicate_parts += 1;
            return outcome;
        }
        if reordered {
            self.stats.reordered_parts += 1;
        }
        if invalid {
            self.assembly = None;
            self.stats.assembly_invalid += 1;
            self.request_resync(&mut outcome);
            return outcome;
        }
        self.stats.assembly_bytes_peak = self.stats.assembly_bytes_peak.max(peak_bytes);
        self.stats.assembly_spawns_peak = self.stats.assembly_spawns_peak.max(peak_spawns);
        if !complete {
            return outcome;
        }
        // Every part arrived: verify totals and checksum before touching the live replica.
        let Some(assembly) = self.assembly.take() else {
            return outcome;
        };
        let complete = assembly.received_bytes == u64::from(assembly.total_bytes)
            && assembly.received_spawns == assembly.total_spawns
            && assembly.parts.iter().all(|part| part.is_some());
        let mut spawns: Vec<SpawnRecord> = Vec::with_capacity(assembly.total_spawns as usize);
        if complete {
            for part in assembly.parts {
                if let Some(records) = part {
                    spawns.extend(records);
                }
            }
        }
        let valid = complete
            && spawns.len() == assembly.total_spawns as usize
            && spawns_checksum(&spawns) == assembly.checksum
            && spawns.windows(2).all(|pair| pair[0].object_id < pair[1].object_id);
        if !valid {
            self.stats.assembly_invalid += 1;
            self.request_resync(&mut outcome);
            return outcome;
        }
        let delta = SnapshotDelta {
            tick: assembly.tick,
            header: DeltaHeader::default(),
            objects: Vec::new(),
            spawns,
            despawns: Vec::new(),
        };
        self.stats.assemblies_completed += 1;
        let mut applied = self.apply(&delta);
        applied.request_snapshot |= outcome.request_snapshot;
        applied
    }

    /// Applies one `NetMessage::Delta` payload (full snapshot or delta) to the replica.
    ///
    /// While a split full snapshot assembly is in progress incremental deltas are ignored
    /// (counted in `deltas_during_assembly`): the pending full snapshot supersedes them and
    /// must replace the replica atomically; a complete full delta supersedes the assembly.
    pub fn apply(&mut self, delta: &SnapshotDelta) -> ClientApplyOutcome {
        let mut outcome = ClientApplyOutcome::default();
        self.expire_assembly_at(Instant::now(), &mut outcome);
        if self.assembly.is_some() && !delta.header.is_full() {
            self.stats.deltas_during_assembly += 1;
            return outcome;
        }
        if delta.header.is_full() {
            if self.assembly.take().is_some() {
                self.stats.assemblies_abandoned += 1;
            }
        }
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
