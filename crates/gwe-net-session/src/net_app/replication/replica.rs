use std::collections::{BTreeMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use gwe_net::{
    spawns_checksum, DeltaHeader, DeltaReplica, GameEvent, ObjectState, SnapshotDelta,
    SnapshotPart, SpawnRecord, Tick, MAX_SNAPSHOT_PARTS, MAX_SNAPSHOT_TOTAL_BYTES, MAX_SPAWNS,
};

use super::config::{
    ASSEMBLY_TIMEOUT_MS, MAX_SNAPSHOT_REQUEST_RETRY_MS, MAX_SNAPSHOT_REQUESTS,
    SNAPSHOT_REQUEST_REPLY_TIMEOUT_MS, SNAPSHOT_REQUEST_RESULT_TIMEOUT_MS,
    SNAPSHOT_REQUEST_RETRY_MS,
};
use super::policy::{RefusalKind, RequestFeedback, SendOutcome};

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
    /// `SnapshotRequest`s queued (first emissions and deferred retries).
    pub snapshot_requests: u64,
    /// `SnapshotRequest` emissions that were accepted by the transport (plan 69 R3: a request
    /// only counts as sent after transport acceptance).
    pub snapshot_requests_accepted: u64,
    /// `SnapshotRequest` deferred retries emitted (attempts after the first one).
    pub snapshot_request_retries: u64,
    /// `SnapshotRequest` attempts that failed or timed out (transport never accepted them or
    /// the host did not answer within the reply timeout).
    pub snapshot_request_failures: u64,
    /// Refusal reasons of `SnapshotRequest` attempts (plan 69 R3).
    pub snapshot_request_no_space: u64,
    pub snapshot_request_oversized: u64,
    pub snapshot_request_closed: u64,
    /// Further `SnapshotRequest` retries suppressed at the bounded attempt limit.
    pub snapshot_requests_suppressed: u64,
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

/// Terminal (non-retryable) reason of a `SnapshotRequest` (plan 69 R3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestTerminal {
    /// The transport reported the message above its payload limit.
    Oversized,
    /// The transport reported the session/peer closed.
    Closed,
}

/// Lifecycle of the client `SnapshotRequest` (plan 69 R3): a request is emitted, counted as
/// sent only once the transport accepted it, and retried on a bounded backoff timer while
/// the attempt budget ([`MAX_SNAPSHOT_REQUESTS`]) is not exhausted.
#[derive(Clone, Debug, Default)]
struct RequestState {
    /// Emissions of the request for the current resync episode.
    attempts: u32,
    /// `true` once the transport accepted the latest emission.
    accepted: bool,
    /// When the latest emission happened (result or reply deadline anchor).
    sent_at: Option<Instant>,
    /// When the deferred retry timer allows the next emission.
    retry_at: Option<Instant>,
    /// Non-retryable refusal (payload too large / session closed).
    terminal: Option<RequestTerminal>,
    /// Bounded attempt limit reached: no further automatic attempts until a full snapshot
    /// resets the request state.
    exhausted: bool,
}

/// Client-side replicated world view: [`DeltaReplica`] + object kinds + ack/resync bookkeeping.
#[derive(Clone, Debug, Default)]
pub struct ClientReplication {
    replica: DeltaReplica,
    // Last sparse write set. To accept a newer sibling, it must overwrite
    // every affected field and lifecycle record, including deletions.
    previous_base: Tick,
    previous_writes: BTreeMap<u32, u16>,
    kinds: BTreeMap<u32, u16>,
    stats: ClientReplicationStats,
    request: RequestState,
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
    ///
    /// Plan 69 R3: also drives the deferred `SnapshotRequest` retry timer, so a refused or
    /// unanswered request is retried with a bounded backoff instead of being lost.
    pub fn expire_assembly(&mut self) -> ClientApplyOutcome {
        self.poll_at(Instant::now())
    }

    /// [`ClientReplication::expire_assembly`] with an explicit clock (deterministic tests).
    pub fn poll_at(&mut self, now: Instant) -> ClientApplyOutcome {
        let mut outcome = ClientApplyOutcome::default();
        self.expire_assembly_at(now, &mut outcome);
        self.drive_request(now, &mut outcome);
        outcome
    }

    fn expire_assembly_at(&mut self, now: Instant, outcome: &mut ClientApplyOutcome) {
        let expired = self.assembly.as_ref().map_or(false, |assembly| {
            now.duration_since(assembly.started) >= Duration::from_millis(ASSEMBLY_TIMEOUT_MS)
        });
        if expired {
            self.assembly = None;
            self.stats.assembly_timeouts += 1;
            self.request_resync(outcome, now);
        }
    }

    /// Reports the transport outcome of the latest emitted `SnapshotRequest` (plan 69 R3).
    ///
    /// A request counts as sent only after the transport accepted it
    /// ([`RequestFeedback::Accepted`]); a temporary refusal (no queue room) schedules a
    /// deferred retry with the bounded backoff timer, an oversized payload or a closed
    /// session is terminal (no retry) and the attempt upper bound ends automatic retries
    /// until a full snapshot resets the request state.
    pub fn note_request_result(&mut self, outcome: SendOutcome) -> RequestFeedback {
        self.note_request_result_at(outcome, Instant::now())
    }

    /// [`ClientReplication::note_request_result`] with an explicit clock.
    pub fn note_request_result_at(
        &mut self,
        outcome: SendOutcome,
        now: Instant,
    ) -> RequestFeedback {
        if self.request.terminal.is_some() || self.request.exhausted {
            return match self.request.terminal {
                Some(RequestTerminal::Closed) => RequestFeedback::Closed,
                Some(RequestTerminal::Oversized) => RequestFeedback::Failed,
                None => RequestFeedback::Exhausted,
            };
        }
        if self.request.attempts == 0 {
            // No request is outstanding: only counters are meaningful.
            if outcome.is_delivered() {
                return RequestFeedback::Accepted;
            }
            return match outcome.refusal_kind() {
                Some(RefusalKind::Closed) => RequestFeedback::Closed,
                Some(RefusalKind::Oversized) => RequestFeedback::Failed,
                _ => RequestFeedback::Deferred,
            };
        }
        match outcome.refusal_kind() {
            None => {
                self.request.accepted = true;
                self.request.sent_at = Some(now);
                self.request.retry_at = None;
                self.stats.snapshot_requests_accepted += 1;
                RequestFeedback::Accepted
            }
            Some(RefusalKind::NoSpace) => {
                self.stats.snapshot_request_failures += 1;
                self.stats.snapshot_request_no_space += 1;
                self.request.accepted = false;
                self.request.sent_at = None;
                self.schedule_request_retry(now)
            }
            Some(RefusalKind::Oversized) => {
                self.stats.snapshot_request_failures += 1;
                self.stats.snapshot_request_oversized += 1;
                self.request.terminal = Some(RequestTerminal::Oversized);
                self.request.accepted = false;
                self.request.retry_at = None;
                log::warn!(
                    "net: snapshot request rejected: message is above the transport payload limit ({} bytes); not retrying",
                    outcome.envelope_bytes()
                );
                RequestFeedback::Failed
            }
            Some(RefusalKind::Closed) => {
                self.stats.snapshot_request_failures += 1;
                self.stats.snapshot_request_closed += 1;
                self.request.terminal = Some(RequestTerminal::Closed);
                self.request.accepted = false;
                self.request.retry_at = None;
                log::debug!("net: snapshot request rejected: session closed; not retrying");
                RequestFeedback::Closed
            }
        }
    }

    /// Backoff of the next deferred `SnapshotRequest` retry in milliseconds: base doubled per
    /// attempt, capped at [`MAX_SNAPSHOT_REQUEST_RETRY_MS`] (bounded timer).
    fn request_backoff_ms(&self) -> u64 {
        let exponent = self.request.attempts.saturating_sub(1).min(4);
        SNAPSHOT_REQUEST_RETRY_MS
            .saturating_mul(1u64 << exponent)
            .min(MAX_SNAPSHOT_REQUEST_RETRY_MS)
    }

    /// Schedules the next deferred retry or marks the bounded attempt budget exhausted.
    fn schedule_request_retry(&mut self, now: Instant) -> RequestFeedback {
        if self.request.attempts >= MAX_SNAPSHOT_REQUESTS {
            self.request.exhausted = true;
            self.request.retry_at = None;
            self.stats.snapshot_requests_suppressed += 1;
            log::warn!(
                "net: snapshot request retries suspended after {} attempts; waiting for a full snapshot",
                self.request.attempts
            );
            return RequestFeedback::Exhausted;
        }
        let delay = Duration::from_millis(self.request_backoff_ms());
        self.request.retry_at = Some(now + delay);
        RequestFeedback::Deferred
    }

    /// Emits the next `SnapshotRequest` attempt (counted as queued, not yet sent).
    fn emit_request(&mut self, outcome: &mut ClientApplyOutcome, now: Instant) {
        self.request.attempts = self.request.attempts.saturating_add(1);
        self.request.accepted = false;
        self.request.sent_at = Some(now);
        self.request.retry_at = None;
        self.stats.snapshot_requests += 1;
        if self.request.attempts > 1 {
            self.stats.snapshot_request_retries += 1;
        }
        outcome.request_snapshot = true;
    }

    /// Drives the deferred request timer from the session poll loop: retries a failed
    /// request when its bounded timer elapsed and treats an unreported transport result or
    /// missing host reply after the timeouts as a failed attempt (plan 69 R3).
    fn drive_request(&mut self, now: Instant, outcome: &mut ClientApplyOutcome) {
        if self.request.terminal.is_some() || self.request.exhausted {
            return;
        }
        if self.request.attempts == 0 {
            return;
        }
        if let Some(due) = self.request.retry_at {
            if now >= due {
                if self.request.attempts >= MAX_SNAPSHOT_REQUESTS {
                    self.request.exhausted = true;
                    self.request.retry_at = None;
                    self.stats.snapshot_requests_suppressed += 1;
                    log::warn!(
                        "net: snapshot request retries suspended after {} attempts; waiting for a full snapshot",
                        self.request.attempts
                    );
                } else {
                    self.emit_request(outcome, now);
                }
            }
            return;
        }
        let Some(sent_at) = self.request.sent_at else {
            return;
        };
        let timeout_ms = if self.request.accepted {
            SNAPSHOT_REQUEST_REPLY_TIMEOUT_MS
        } else {
            SNAPSHOT_REQUEST_RESULT_TIMEOUT_MS
        };
        if now.duration_since(sent_at) < Duration::from_millis(timeout_ms) {
            return;
        }
        // No transport result or no host reply in time: count the attempt as failed and
        // schedule the deferred retry with the bounded backoff.
        self.request.accepted = false;
        self.request.sent_at = None;
        self.stats.snapshot_request_failures += 1;
        self.schedule_request_retry(now);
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
            self.request_resync(&mut outcome, now);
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
                self.request_resync(&mut outcome, now);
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
                self.request_resync(&mut outcome, now);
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
            self.request_resync(&mut outcome, now);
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
            self.request_resync(&mut outcome, now);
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
        let mut applied = self.apply_at(&delta, now);
        applied.request_snapshot |= outcome.request_snapshot;
        applied
    }

    /// Applies one `NetMessage::Delta` payload (full snapshot or delta) to the replica.
    ///
    /// Plan 69 R1: an incomplete split full-snapshot assembly never stops deltas of the world
    /// already loaded — deltas valid against the current replica are applied while the
    /// assembly is pending, and a later complete snapshot is applied only when it is newer
    /// than the replica (otherwise it is discarded as stale and the current tick is
    /// acknowledged, so a late build cannot roll the state back).
    pub fn apply(&mut self, delta: &SnapshotDelta) -> ClientApplyOutcome {
        self.apply_at(delta, Instant::now())
    }

    /// [`ClientReplication::apply`] with an explicit clock (deterministic retry tests).
    pub fn apply_at(&mut self, delta: &SnapshotDelta, now: Instant) -> ClientApplyOutcome {
        let mut outcome = ClientApplyOutcome::default();
        self.expire_assembly_at(now, &mut outcome);
        if delta.header.is_full() {
            if let Some(assembly) = self.assembly.as_ref() {
                if delta.tick >= assembly.tick {
                    if self.assembly.take().is_some() {
                        self.stats.assemblies_abandoned += 1;
                    }
                } else {
                    // Older full snapshot while a newer build is assembling: ignore it and
                    // keep the assembly; repeat the current ack when there is a base.
                    self.stats.stale_ignored += 1;
                    if self.replica.tick() != Tick::ZERO {
                        outcome.ack = Some(self.replica.tick());
                    }
                    return outcome;
                }
            }
            if self.replica.tick() != Tick::ZERO && delta.tick <= self.replica.tick() {
                self.stats.stale_ignored += 1;
                outcome.ack = Some(self.replica.tick());
                return outcome;
            }
            match self.replica.apply(delta) {
                Ok(applied) => {
                    self.previous_base = delta.tick;
                    self.previous_writes.clear();
                    self.kinds.clear();
                    for spawn in &delta.spawns {
                        self.kinds.insert(spawn.object_id, spawn.kind);
                    }
                    self.stats.full_snapshots += 1;
                    self.stats.spawns_applied += delta.spawns.len() as u64;
                    self.stats.despawns_applied += delta.despawns.len() as u64;
                    self.stats.objects_applied += delta.objects.len() as u64;
                    // A full snapshot satisfies the pending resync request.
                    self.request = RequestState::default();
                    outcome.applied = true;
                    outcome.full = true;
                    outcome.ack = Some(applied.tick);
                    outcome.updated_objects = applied.applied;
                    outcome.spawns = delta.spawns.len();
                    outcome.despawns = delta.despawns.len();
                }
                Err(error) => {
                    log::debug!("net: invalid full snapshot: {error}");
                    self.request_resync(&mut outcome, now);
                }
            }
            return outcome;
        }
        if self.assembly.is_some() {
            // Counted for diagnostics only: the delta still applies below when it is valid
            // against the loaded replica (plan 69 R1).
            self.stats.deltas_during_assembly += 1;
        }
        if self.replica.tick() == Tick::ZERO {
            self.stats.missing_base += 1;
            self.request_resync(&mut outcome, now);
            return outcome;
        }
        if delta.tick <= self.replica.tick() {
            self.stats.stale_ignored += 1;
            outcome.ack = Some(self.replica.tick());
            return outcome;
        }
        let mut writes = BTreeMap::new();
        for object in &delta.objects {
            if let Ok(reader) = gwe_net::DeltaReader::new(&object.payload) {
                writes.insert(object.object_id, reader.mask().bits());
            }
        }
        for id in delta.spawns.iter().map(|spawn| spawn.object_id).chain(delta.despawns.iter().copied()) {
            writes.insert(id, u16::MAX);
        }
        // Sparse deltas contain absolute values. A sibling that covers all
        // writes since its base gives exactly the same result on this replica
        // and on the server when either ACK arrives first. Budget omissions
        // or a field reverting to its base fall back to repeating the ACK.
        let direct = delta.header.base_tick == self.replica.tick();
        let covers = !direct && delta.header.base_tick < self.replica.tick()
            && delta.header.base_tick >= self.previous_base
            && self.previous_writes.iter().all(|(id, mask)| {
                writes.get(id).is_some_and(|new| new & mask == *mask)
            });
        if direct || covers {
            let mut rebased;
            let source = if covers {
                rebased = delta.clone();
                rebased.header.base_tick = self.replica.tick();
                &rebased
            } else {
                delta
            };
            match self.replica.apply(source) {
                Ok(applied) => {
                    self.previous_base = delta.header.base_tick;
                    self.previous_writes = writes;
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
                    // Plan 69 R1: a delta that moved the replica at/after the pending build
                    // tick makes the incomplete assembly stale — drop it instead of buffering
                    // parts that can never be applied or rolling the state back.
                    if self
                        .assembly
                        .as_ref()
                        .is_some_and(|assembly| assembly.tick <= applied.tick)
                    {
                        self.assembly = None;
                        self.stats.assemblies_abandoned += 1;
                    }
                }
                Err(error) => {
                    log::debug!("net: snapshot delta rejected: {error}");
                    self.request_resync(&mut outcome, now);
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
            self.request_resync(&mut outcome, now);
        }
        outcome
    }

    /// Marks that the replica needs a full snapshot (plan 69 R3): the first emission is
    /// immediate, later emissions are driven by the deferred bounded retry timer.
    fn request_resync(&mut self, outcome: &mut ClientApplyOutcome, now: Instant) {
        if self.request.terminal.is_some() || self.request.exhausted {
            return;
        }
        if self.request.attempts == 0 {
            self.emit_request(outcome, now);
            return;
        }
        // A request is already in flight, accepted or waiting for its deferred retry slot:
        // the timer in `poll_at`/`drive_request` resumes it, never this event.
        if self.request.retry_at.is_none()
            && !self.request.accepted
            && self.request.sent_at.is_none()
        {
            self.emit_request(outcome, now);
        }
    }
}
