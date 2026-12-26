use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use gwe_core::EntityId;
use gwe_net::{Channel, InterestSet, NetMessage, ObjectState, PeerId, Tick};
use gwe_world::ReplicationRegistry;

use super::config::{sanitize_coord, ReplicationConfig, MAX_SEND_ATTEMPTS, SENT_HISTORY};
use super::policy::{ClientTrafficStats, Outgoing, SendCounts, SendFeedback, SendOutcome};

/// One sent snapshot remembered per client until acknowledged (bounded by [`SENT_HISTORY`]).
///
/// With the wave 23B budget a snapshot delta may omit records (they stay pending against the
/// client's known state), so an acknowledgement updates the per-client known state only for
/// the records actually sent at that tick.
///
/// Plan 53 N1/N2: a snapshot is first **formatted** here, then each emitted message (a delta,
/// a single-message full snapshot or one part of a split full snapshot) is reported back with
/// [`HostReplication::note_send_result`]. A refused message marks the entry `rejected`: it can
/// never advance the acknowledged base, its `last_sent` bookkeeping is rolled back and
/// identical content is only retried after the coalesce window (suspended after
/// [`MAX_SEND_ATTEMPTS`] consecutive refusals).
pub(super) struct SentSnapshot {
    tick: Tick,
    full: bool,
    spawned: Vec<u32>,
    updated: Vec<u32>,
    despawned: Vec<u32>,
    /// `true` once a transport send of this snapshot was refused (oversized or other).
    rejected: bool,
    /// Number of messages (parts) of this logical snapshot and how many were accepted.
    parts_total: u32,
    parts_accepted: u32,
    /// Previous `last_sent` values of the object ids touched by this snapshot; restored when
    /// the send is refused so deferred scheduling is not skewed by an undelivered snapshot.
    last_sent_undo: Vec<(u32, Option<u64>)>,
    /// Content fingerprint of this snapshot (for the retry guard).
    fingerprint: u64,
}

/// One logical snapshot prepared by the producer for sending.
pub(super) struct SnapshotSend {
    pub(super) tick: Tick,
    pub(super) full: bool,
    /// Messages to send: one `Delta` or one or more `SnapshotPart`s.
    pub(super) messages: Vec<NetMessage>,
    pub(super) channel: Channel,
    /// Estimated wire bytes (formatted accounting).
    pub(super) estimated_bytes: usize,
    pub(super) spawned: Vec<u32>,
    pub(super) updated: Vec<u32>,
    pub(super) despawned: Vec<u32>,
    pub(super) fingerprint: u64,
    pub(super) last_sent_undo: Vec<(u32, Option<u64>)>,
    /// `true` when this emission repeats an unacknowledged snapshot (retry).
    pub(super) retried: bool,
}

/// Records one formatted snapshot in the per-client stats/history and queues its outgoing
/// messages. A refused message is later reported with
/// [`HostReplication::note_send_result`].
#[allow(clippy::too_many_arguments)]
pub(super) fn record_send(
    outgoing: &mut Vec<Outgoing>,
    stats: &mut HostReplicationStats,
    client: &mut HostClient,
    peer: PeerId,
    send: SnapshotSend,
    counts: SendCounts,
    seq: u64,
) {
    let spawns = send.spawned.len() as u64;
    let despawns = send.despawned.len() as u64;
    let objects = send.updated.len() as u64;
    let full = send.full;
    let parts_total = send.messages.len().max(1) as u32;
    let bytes = send.estimated_bytes;
    // A new attempt supersedes previously rejected entries of the same client.
    client.sent.retain(|entry| !entry.rejected);
    while client.sent.len() >= SENT_HISTORY {
        client.sent.pop_front();
        stats.history_evictions += 1;
        client.traffic.history_evictions += 1;
    }
    client.sent.push_back(SentSnapshot {
        tick: send.tick,
        full,
        spawned: send.spawned,
        updated: send.updated,
        despawned: send.despawned,
        rejected: false,
        parts_total,
        parts_accepted: 0,
        last_sent_undo: send.last_sent_undo,
        fingerprint: send.fingerprint,
    });
    for (index, message) in send.messages.into_iter().enumerate() {
        outgoing.push(Outgoing {
            peer,
            channel: send.channel,
            message,
            tick: send.tick,
            part_index: index as u32,
            part_count: parts_total,
        });
    }
    client.last_delta_fingerprint = send.fingerprint;
    client.last_delta_seq = seq;
    stats.snapshots_sent += 1;
    stats.formatted_snapshots += 1;
    stats.formatted_parts += u64::from(parts_total);
    if full {
        stats.full_snapshots_sent += 1;
    } else {
        stats.deltas_sent += 1;
    }
    stats.spawns_sent += spawns;
    stats.despawns_sent += despawns;
    stats.objects_sent += objects;
    stats.bytes_sent += bytes as u64;
    stats.high_records += counts.high;
    stats.normal_records += counts.normal;
    stats.low_records += counts.low;
    if send.retried {
        stats.retries += 1;
    }
    let traffic = &mut client.traffic;
    traffic.snapshots_sent += 1;
    traffic.formatted_snapshots += 1;
    traffic.formatted_parts += u64::from(parts_total);
    if full {
        traffic.full_snapshots_sent += 1;
    }
    traffic.bytes_sent += bytes as u64;
    traffic.spawns_sent += spawns;
    traffic.despawns_sent += despawns;
    traffic.objects_sent += objects;
    traffic.high_records += counts.high;
    traffic.normal_records += counts.normal;
    traffic.low_records += counts.low;
    if send.retried {
        traffic.retries += 1;
    }
}

/// Host-side counters (diagnostics, tests and benchmarks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostReplicationStats {
    /// Snapshot deltas emitted (full + incremental); formatted stage.
    pub snapshots_sent: u64,
    /// Full snapshots emitted (join/resync/ring eviction); formatted stage.
    pub full_snapshots_sent: u64,
    /// Incremental deltas emitted; formatted stage.
    pub deltas_sent: u64,
    /// Spawn records sent.
    pub spawns_sent: u64,
    /// Despawn records sent.
    pub despawns_sent: u64,
    /// Changed-object records sent.
    pub objects_sent: u64,
    /// Publish passes skipped because the client had no changes.
    pub empty_skipped: u64,
    /// Estimated wire bytes emitted (envelope + header + records); formatted stage.
    pub bytes_sent: u64,
    /// Records deferred by the per-client per-snapshot budget.
    pub dropped_records: u64,
    /// Far entity records skipped by the cadence divisors.
    pub rate_skipped: u64,
    /// Far position-only changes skipped below the epsilon.
    pub epsilon_skipped: u64,
    /// Identical unacknowledged deltas coalesced.
    pub coalesced: u64,
    /// Sent-history entries evicted at the bounded per-client cap.
    pub history_evictions: u64,
    /// Sent records per priority class.
    pub high_records: u64,
    pub normal_records: u64,
    pub low_records: u64,
    // ---- plan 53 N1/N2 stage separation ------------------------------------------------
    /// Logical snapshots formatted (parts of a split full snapshot count once, as a logical
    /// snapshot, while `formatted_parts` counts every emitted message).
    pub formatted_snapshots: u64,
    /// Snapshot messages (deltas, single-message full snapshots and split parts) formatted.
    pub formatted_parts: u64,
    /// Snapshot messages accepted by the transport.
    pub messages_accepted: u64,
    /// Real encoded envelope bytes (`PROTOCOL_VERSION` + tag + payload) accepted by the
    /// transport, summed over every accepted snapshot message.
    pub envelope_bytes_accepted: u64,
    /// Logical snapshots fully accepted by the transport (all parts accepted).
    pub snapshots_accepted: u64,
    /// Snapshots whose acknowledgement advanced a client's base.
    pub snapshots_confirmed: u64,
    /// Transport refusals of snapshot messages (oversized, closed, disconnected, queue full).
    pub send_failures: u64,
    /// Transport refusals caused by the payload limit (message longer than the transport
    /// accepts, e.g. above `32 * 1170 = 37 440` bytes).
    pub oversized_failures: u64,
    /// Snapshot emissions repeating content that was still unacknowledged.
    pub retries: u64,
    /// Emissions suppressed because the same content failed [`MAX_SEND_ATTEMPTS`] times.
    pub sends_suppressed: u64,
    /// Total time clients spent without a confirmed base snapshot (completed waits + live
    /// waits of clients currently without a base), in milliseconds.
    pub time_without_base_ms: u64,
    /// Longest wait without a confirmed base snapshot of any client, in milliseconds.
    pub max_without_base_ms: u64,
}

/// Per-client host state: interest set, viewer, acknowledged baseline tick, the client's known
/// object states (updated on acknowledgements only for the records actually sent at that tick,
/// so budget-deferred records stay pending), bounded sent history and wave 23B scheduling state.
pub(super) struct HostClient {
    pub(super) interest: InterestSet,
    pub(super) viewer: [f32; 3],
    pub(super) visible_sectors: Option<Vec<u32>>,
    pub(super) acked_tick: Tick,
    /// Object states the client is known to hold (`object_id -> state`). Updated only when a
    /// snapshot acknowledgement arrives: records omitted by the budget keep their old state
    /// (or absence) and are therefore re-diffed against the current snapshot next publish.
    pub(super) states: BTreeMap<u32, ObjectState>,
    pub(super) has_full: bool,
    /// Snapshots sent but not yet acknowledged (bounded by [`SENT_HISTORY`]).
    pub(super) sent: VecDeque<SentSnapshot>,
    /// Publish sequence at which each object was last included in a sent snapshot
    /// (fairness rotation under a tight budget and cadence tracking).
    pub(super) last_sent: BTreeMap<u32, u64>,
    /// Wave 23B per-client traffic counters.
    pub(super) traffic: ClientTrafficStats,
    /// Fingerprint and publish sequence of the last sent delta (coalescing).
    pub(super) last_delta_fingerprint: u64,
    pub(super) last_delta_seq: u64,
    /// Plan 53 N1: start of the current "no confirmed base" wait and its completed total.
    pub(super) without_base_since: Option<Instant>,
    pub(super) without_base_ms: u64,
    /// Plan 53 N1 retry guard: consecutive refusals of the same unconfirmed fingerprint and
    /// the fingerprint whose retries are currently suspended (0 = none).
    pub(super) failed_fingerprint: u64,
    pub(super) consecutive_failures: u32,
    pub(super) blocked_fingerprint: u64,
}

impl HostClient {
    fn new(config: &ReplicationConfig, viewer: [f32; 3]) -> Self {
        Self {
            interest: InterestSet::new(config.interest),
            viewer,
            visible_sectors: None,
            acked_tick: Tick::ZERO,
            states: BTreeMap::new(),
            has_full: false,
            sent: VecDeque::new(),
            last_sent: BTreeMap::new(),
            traffic: ClientTrafficStats::default(),
            last_delta_fingerprint: 0,
            last_delta_seq: 0,
            without_base_since: Some(Instant::now()),
            without_base_ms: 0,
            failed_fingerprint: 0,
            consecutive_failures: 0,
            blocked_fingerprint: 0,
        }
    }
}

/// Host-side snapshot producer (see the [module docs](self)).
pub struct HostReplication {
    pub(super) config: ReplicationConfig,
    pub(super) registry: ReplicationRegistry,
    pub(super) kinds: BTreeMap<u32, u16>,
    pub(super) current: Arc<BTreeMap<u32, ObjectState>>,
    pub(super) snapshots: VecDeque<(Tick, Arc<BTreeMap<u32, ObjectState>>)>,
    pub(super) clients: BTreeMap<PeerId, HostClient>,
    pub(super) last_publish: Option<Instant>,
    pub(super) stats: HostReplicationStats,
    /// Monotonic publish counter (rate tiers and recently-changed tracking).
    pub(super) publish_seq: u64,
    /// Monotonic build id of a split full snapshot (plan 53 N2).
    pub(super) snapshot_build_seq: u64,
    /// `object_id -> publish_seq` of the last publish where its state changed at wire precision.
    pub(super) last_change: BTreeMap<u32, u64>,
}

impl HostReplication {
    /// Creates a host replication state with `config`.
    pub fn new(config: ReplicationConfig) -> Self {
        Self {
            config,
            registry: ReplicationRegistry::new(),
            kinds: BTreeMap::new(),
            current: Arc::new(BTreeMap::new()),
            snapshots: VecDeque::new(),
            clients: BTreeMap::new(),
            last_publish: None,
            stats: HostReplicationStats::default(),
            publish_seq: 0,
            snapshot_build_seq: 0,
            last_change: BTreeMap::new(),
        }
    }

    /// Effective configuration.
    pub fn config(&self) -> ReplicationConfig {
        self.config
    }

    /// Sets the transport payload limit used to split full snapshots (bytes, `>= 1`).
    pub fn set_max_payload(&mut self, bytes: usize) {
        self.config.max_payload_bytes = bytes.max(1);
    }

    /// Current transport payload limit used for snapshot splitting, in bytes.
    pub fn max_payload(&self) -> usize {
        self.config.max_payload_bytes
    }

    /// Number of joined clients tracked.
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Wave 22C: host object id (`ObjectId::raw`) currently assigned to replication key `key`.
    pub fn object_id_of_key(&self, key: u64) -> Option<u32> {
        self.registry
            .object_id(EntityId::new(key))
            .map(|id| id.raw())
    }

    /// Wave 22C: replication key bound to object id `object_id` (`None` when unknown).
    pub fn key_of_object_id(&self, object_id: u32) -> Option<u64> {
        self.registry
            .entity(gwe_core::ObjectId::new(object_id))
            .map(|entity| entity.raw())
    }

    /// Wave 22C: entity kind of object id `object_id` (`KIND_NPC`, `KIND_ITEM`, ...).
    pub fn kind_of_object_id(&self, object_id: u32) -> Option<u16> {
        self.kinds.get(&object_id).copied()
    }

    /// Wave 22C: registered object ids with their replication keys and kinds (tests).
    pub fn object_table(&self) -> Vec<(u32, u64, u16)> {
        self.registry
            .iter()
            .map(|entry| {
                (
                    entry.object_id.raw(),
                    entry.entity.raw(),
                    self.kinds.get(&entry.object_id.raw()).copied().unwrap_or(entry.kind),
                )
            })
            .collect()
    }
    #[allow(dead_code)] // public diagnostic accessor (status line/flags use `current_objects`)
    /// Number of registered (live) replicated objects.
    pub fn tracked_objects(&self) -> usize {
        self.registry.len()
    }

    /// Number of objects in the last published snapshot.
    pub fn current_objects(&self) -> usize {
        self.current.len()
    }

    /// Host replication counters (live "without base" waits are added to the stored totals).
    pub fn stats(&self) -> HostReplicationStats {
        let mut stats = self.stats;
        let now = Instant::now();
        for client in self.clients.values() {
            if let Some(started) = client.without_base_since {
                let elapsed = now.duration_since(started).as_millis() as u64;
                let total = client.without_base_ms.saturating_add(elapsed);
                stats.time_without_base_ms = stats.time_without_base_ms.saturating_add(elapsed);
                stats.max_without_base_ms = stats.max_without_base_ms.max(total);
            }
        }
        stats
    }

    /// Wave 23B: per-client traffic/scheduling counters (`None` when the peer is unknown).
    pub fn client_traffic(&self, peer: PeerId) -> Option<ClientTrafficStats> {
        self.clients.get(&peer).map(|client| {
            let mut traffic = client.traffic;
            traffic.time_without_base_ms = client_without_base_ms(client, Instant::now());
            traffic
        })
    }

    /// Plan 53 N1: time `peer` has spent without a confirmed base snapshot, in milliseconds
    /// (live wait included; `None` when the peer is unknown).
    pub fn client_without_base_ms(&self, peer: PeerId) -> Option<u64> {
        self.clients
            .get(&peer)
            .map(|client| client_without_base_ms(client, Instant::now()))
    }

    /// Current interest-set viewer position of `peer` (`None` when the peer is unknown).
    pub fn client_viewer(&self, peer: PeerId) -> Option<[f32; 3]> {
        self.clients.get(&peer).map(|client| client.viewer)
    }

    /// Number of publishes executed so far (`>= 1` after the first `replicate`).
    pub fn publish_seq(&self) -> u64 {
        self.publish_seq
    }

    /// Registers a newly joined client (default viewer `[0, 0, 0]`, full snapshot on the next
    /// publish).
    pub fn client_joined(&mut self, peer: PeerId) {
        self.clients
            .insert(peer, HostClient::new(&self.config, [0.0; 3]));
    }

    /// Drops the state of a client that left.
    pub fn client_left(&mut self, peer: PeerId) {
        self.clients.remove(&peer);
    }

    /// Sets the viewer position of `peer` (interest set centre). Returns `true` when the peer
    /// exists.
    pub fn set_client_viewer(&mut self, peer: PeerId, position: [f32; 3]) -> bool {
        let position = [
            sanitize_coord(position[0]),
            sanitize_coord(position[1]),
            sanitize_coord(position[2]),
        ];
        match self.clients.get_mut(&peer) {
            Some(client) => {
                client.viewer = position;
                true
            }
            None => false,
        }
    }

    /// Sets the visible sectors of `peer` for the optional sector filter (`None` = radius only;
    /// requires [`ReplicationConfig::with_sectors(true)]`).
    pub fn set_client_visible_sectors(&mut self, peer: PeerId, sectors: Option<Vec<u32>>) -> bool {
        match self.clients.get_mut(&peer) {
            Some(client) => {
                client.visible_sectors = sectors;
                true
            }
            None => false,
        }
    }

    /// Reports the transport outcome of one emitted snapshot message (plan 53 N1).
    ///
    /// * delivered — counts the message and its real envelope bytes; the logical snapshot is
    ///   accepted once every part was accepted;
    /// * refused — marks the snapshot entry `rejected` (an acknowledgement of that tick can
    ///   never advance the base), restores the `last_sent` bookkeeping captured when the
    ///   snapshot was formatted, and counts a failure; identical content then retries only
    ///   after the coalesce window and is suspended after [`MAX_SEND_ATTEMPTS`] refusals
    ///   ([`SendFeedback::Blocked`]) until the content changes or a resync resets it.
    pub fn note_send_result(
        &mut self,
        peer: PeerId,
        tick: Tick,
        part_index: u32,
        outcome: SendOutcome,
    ) -> SendFeedback {
        let HostReplication {
            stats, clients, ..
        } = self;
        let (bytes, delivered, oversized, limit) = match outcome {
            SendOutcome::Delivered { envelope_bytes } => (envelope_bytes, true, false, 0usize),
            SendOutcome::Refused {
                envelope_bytes,
                limit,
                oversized,
            } => (envelope_bytes, false, oversized, limit),
        };
        let Some(client) = clients.get_mut(&peer) else {
            // Peer left between formatting and sending: global counters only.
            if delivered {
                stats.messages_accepted += 1;
                stats.envelope_bytes_accepted += bytes as u64;
                return SendFeedback::Accepted;
            }
            stats.send_failures += 1;
            if oversized {
                stats.oversized_failures += 1;
            }
            return SendFeedback::Rejected;
        };
        if delivered {
            stats.messages_accepted += 1;
            stats.envelope_bytes_accepted += bytes as u64;
            client.traffic.accepted_messages += 1;
            client.traffic.accepted_bytes += bytes as u64;
            if let Some(index) = client.sent.iter().rposition(|entry| entry.tick == tick) {
                if !client.sent[index].rejected {
                    let total = client.sent[index].parts_total;
                    let accepted = &mut client.sent[index].parts_accepted;
                    if *accepted < total {
                        *accepted += 1;
                        if *accepted == total {
                            stats.snapshots_accepted += 1;
                            client.traffic.accepted_snapshots += 1;
                            client.failed_fingerprint = 0;
                            client.consecutive_failures = 0;
                            client.blocked_fingerprint = 0;
                        }
                    }
                }
            }
            return SendFeedback::Accepted;
        }
        stats.send_failures += 1;
        client.traffic.send_failures += 1;
        if oversized {
            stats.oversized_failures += 1;
            client.traffic.oversized_failures += 1;
        }
        let mut feedback = SendFeedback::Rejected;
        let Some(index) = client.sent.iter().rposition(|entry| entry.tick == tick) else {
            return feedback;
        };
        if client.sent[index].rejected {
            // Another part of the same already-refused build: count the refusal, do not
            // restart the undo or attempt accounting.
            return feedback;
        }
        let undo = std::mem::take(&mut client.sent[index].last_sent_undo);
        for (id, previous) in undo {
            match previous {
                Some(seq) => {
                    client.last_sent.insert(id, seq);
                }
                None => {
                    client.last_sent.remove(&id);
                }
            }
        }
        client.sent[index].rejected = true;
        client.sent[index].parts_accepted = 0;
        let fingerprint = client.sent[index].fingerprint;
        let parts_total = client.sent[index].parts_total;
        if fingerprint != 0 && client.failed_fingerprint == fingerprint {
            client.consecutive_failures = client.consecutive_failures.saturating_add(1);
        } else {
            client.failed_fingerprint = fingerprint;
            client.consecutive_failures = 1;
        }
        if client.consecutive_failures == 1 {
            log::warn!(
                "net: snapshot send to peer {} refused (tick {}, part {}/{}, {} bytes, limit {}, oversized {}); retrying after the coalesce window",
                peer.raw(),
                tick.raw(),
                part_index,
                parts_total,
                bytes,
                limit,
                oversized
            );
        }
        if client.consecutive_failures >= MAX_SEND_ATTEMPTS {
            if client.blocked_fingerprint != fingerprint {
                log::error!(
                    "net: suspending retries to peer {} after {} refused sends of the same snapshot content (tick {}, part {}/{}, {} bytes, limit {}, oversized {}); waiting for new content or resync",
                    peer.raw(),
                    client.consecutive_failures,
                    tick.raw(),
                    part_index,
                    parts_total,
                    bytes,
                    limit,
                    oversized
                );
            }
            client.blocked_fingerprint = fingerprint;
            feedback = SendFeedback::Blocked;
        }
        feedback
    }

    /// Processes a `SnapshotAck` from `peer`: updates the client's known object states with the
    /// records actually sent at `tick` (state taken from the snapshot ring) when that snapshot
    /// was sent and is still in the ring. Budget-deferred records are not in that list and stay
    /// pending. A snapshot whose send was refused is never confirmed and never moves the base.
    /// Returns `true` when the acknowledged baseline moved.
    pub fn ack_client(&mut self, peer: PeerId, tick: Tick) -> bool {
        let snapshot = match self.snapshots.iter().find(|(snapshot_tick, _)| *snapshot_tick == tick)
        {
            Some((_, snapshot)) => snapshot.clone(),
            None => {
                // Acknowledged snapshot evicted from the ring: force a full snapshot next publish.
                if let Some(client) = self.clients.get_mut(&peer) {
                    client.has_full = false;
                    client.acked_tick = Tick::ZERO;
                    client.states.clear();
                    client.sent.clear();
                    client.without_base_since.get_or_insert_with(Instant::now);
                }
                return false;
            }
        };
        let HostReplication {
            stats, clients, ..
        } = self;
        let Some(client) = clients.get_mut(&peer) else {
            return false;
        };
        if client.has_full && tick <= client.acked_tick {
            return false;
        }
        let Some(index) = client.sent.iter().rposition(|entry| entry.tick == tick) else {
            return false;
        };
        if client.sent[index].rejected {
            // Never advance the base from a snapshot the transport refused. Keep the entry
            // so the coalesce window still throttles retries of the same content; the next
            // emission supersedes it.
            return false;
        }
        let Some(entry) = client.sent.remove(index) else {
            return false;
        };
        while client
            .sent
            .front()
            .map_or(false, |entry| entry.tick <= tick)
        {
            client.sent.pop_front();
        }
        if entry.full {
            client.states.clear();
        }
        for &id in &entry.spawned {
            if let Some(state) = snapshot.get(&id) {
                client.states.insert(id, *state);
            }
        }
        for &id in &entry.updated {
            if let Some(state) = snapshot.get(&id) {
                client.states.insert(id, *state);
            }
        }
        for &id in &entry.despawned {
            client.states.remove(&id);
        }
        client.acked_tick = tick;
        client.has_full = true;
        client.failed_fingerprint = 0;
        client.consecutive_failures = 0;
        client.blocked_fingerprint = 0;
        stats.snapshots_confirmed += 1;
        client.traffic.confirmed_snapshots += 1;
        if let Some(started) = client.without_base_since.take() {
            let elapsed = Instant::now().duration_since(started).as_millis() as u64;
            client.without_base_ms = client.without_base_ms.saturating_add(elapsed);
            stats.time_without_base_ms = stats.time_without_base_ms.saturating_add(elapsed);
            stats.max_without_base_ms = stats.max_without_base_ms.max(client.without_base_ms);
        }
        client.traffic.time_without_base_ms = client.without_base_ms;
        true
    }

    /// Forces a full snapshot for `peer` on the next publish (client resync request).
    pub fn request_full(&mut self, peer: PeerId) -> bool {
        match self.clients.get_mut(&peer) {
            Some(client) => {
                if client.has_full || client.acked_tick != Tick::ZERO {
                    client.without_base_since = Some(Instant::now());
                }
                client.has_full = false;
                client.acked_tick = Tick::ZERO;
                client.states.clear();
                client.sent.clear();
                client.failed_fingerprint = 0;
                client.consecutive_failures = 0;
                client.blocked_fingerprint = 0;
                true
            }
            None => false,
        }
    }

    /// `true` when enough wall-clock time has passed since the last publish.
    pub fn publish_due(&self, now: Instant) -> bool {
        match self.last_publish {
            None => true,
            Some(last) => now.duration_since(last) >= self.config.snapshot_interval(),
        }
    }
}

fn client_without_base_ms(client: &HostClient, now: Instant) -> u64 {
    match client.without_base_since {
        Some(started) => client
            .without_base_ms
            .saturating_add(now.duration_since(started).as_millis() as u64),
        None => client.without_base_ms,
    }
}
