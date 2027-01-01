use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use gwe_core::EntityId;
use gwe_net::{Channel, InterestSet, NetMessage, ObjectState, PeerId, Tick};
use gwe_world::ReplicationRegistry;

use super::config::{
    sanitize_coord, ReplicationConfig, MAX_HOST_RETRY_WINDOW_SNAPSHOTS, MAX_SEND_ATTEMPTS,
    SENT_HISTORY,
};
use super::policy::{
    ClientTrafficStats, Outgoing, RefusalKind, SendCounts, SendFeedback, SendOutcome,
};

/// One sent snapshot remembered per client until acknowledged (bounded by [`SENT_HISTORY`]).
///
/// With the wave 23B budget a snapshot delta may omit records (they stay pending against the
/// client's known state), so an acknowledgement updates the per-client known state only for
/// the records actually sent at that tick.
///
/// Plan 53 N1/N2: a snapshot is first **formatted** here, then each emitted message (a delta,
/// a single-message full snapshot or one part of a split full snapshot) is reported back with
/// [`HostReplication::note_send_result`]. Plan 69 R1: a refused message of a temporary kind
/// (no queue room) keeps the snapshot pending for a bounded resend and does not advance the
/// acknowledged base; only a permanently unsendable payload (above the transport limit) marks
/// the entry `rejected`, and identical content is suspended after [`MAX_SEND_ATTEMPTS`]
/// permanent refusals.
pub(super) struct SentSnapshot {
    shooter: Option<[f32; 3]>,
    tick: Tick,
    /// Publication sequence recorded in last_sent, independent of world ticks.
    seq: u64,
    full: bool,
    spawned: Vec<u32>,
    updated: Vec<u32>,
    despawned: Vec<u32>,
    /// `true` when the snapshot can never advance the acknowledged base (a part was refused
    /// permanently as oversized).
    rejected: bool,
    /// Number of messages (parts) of this logical snapshot and how many distinct parts were
    /// accepted by the transport.
    parts_total: u32,
    parts_accepted: u32,
    /// Per-part acceptance of this snapshot by the transport (plan 69 R1).
    parts_ok: Vec<bool>,
    /// Previous `last_sent` values of the object ids touched by this snapshot; restored when
    /// the send is permanently refused so deferred scheduling is not skewed.
    last_sent_undo: Vec<(u32, Option<u64>)>,
    /// Content fingerprint of this snapshot (for the retry guard).
    fingerprint: u64,
}

/// Active full snapshot publication of one client (plan 69 R1): immutable encoded parts,
/// per-part acceptance cursor and bounded retry bookkeeping.
///
/// Only one full publication is active per client at a time: while any part is not accepted
/// yet, later parts are not emitted until the refused part is accepted and the build is never
/// rebuilt from scratch. World changes during the transfer are collapsed into the next delta
/// against the held acknowledged baseline.
pub(super) struct ActiveFullBuild {
    pub(super) tick: Tick,
    pub(super) fingerprint: u64,
    pub(super) parts: Vec<NetMessage>,
    pub(super) part_bytes: Vec<usize>,
    pub(super) bytes: usize,
    /// Transport acceptance per immutable part.
    pub(super) accepted: Vec<bool>,
    pub(super) accepted_count: u32,
    /// Earliest part refused for lack of room and not accepted yet (`None` when clear).
    pub(super) pending: Option<u32>,
    /// `true` once any transport outcome was reported for this build.
    pub(super) reported: bool,
    /// Emission rounds started for this build (1 = initial build emission).
    pub(super) rounds: u32,
    /// Failed rounds (temporary or permanent).
    pub(super) failures: u32,
    /// Rounds with a permanent refusal (payload above the transport limit).
    pub(super) permanent_failures: u32,
    /// Failed rounds with a temporary refusal (no queue room).
    pub(super) transient_failures: u32,
    /// A refusal was already counted in the current emission round.
    pub(super) round_refused: bool,
    /// Permanently blocked: the same payload exceeded the transport limit
    /// [`MAX_SEND_ATTEMPTS`] times.
    pub(super) blocked: bool,
    /// Bounded repeats of a fully accepted set (lost ACK recovery) were exhausted.
    pub(super) repeats_exhausted: bool,
    /// Publish sequence of the last emission round.
    pub(super) last_emit_seq: u64,
}

impl ActiveFullBuild {
    /// `true` when every part was accepted by the transport.
    pub(super) fn all_accepted(&self) -> bool {
        self.accepted_count as usize == self.parts.len()
    }

    /// Indices of the parts the next emission round has to send: the refused part awaiting
    /// resend alone while it is unaccepted, otherwise every part not accepted yet, or all
    /// parts for a bounded repeat of a fully accepted set.
    pub(super) fn parts_to_emit(&self) -> Vec<u32> {
        if let Some(pending) = self.pending {
            if !self.accepted.get(pending as usize).copied().unwrap_or(true) {
                return vec![pending];
            }
        }
        if self.all_accepted() {
            (0..self.parts.len() as u32).collect()
        } else {
            (0..self.parts.len() as u32)
                .filter(|&index| !self.accepted[index as usize])
                .collect()
        }
    }

    /// Retry delay in publish steps: the coalesce window, doubled per temporary refusal and
    /// capped at [`MAX_HOST_RETRY_WINDOW_SNAPSHOTS`] (bounded timer, plan 69 R3).
    pub(super) fn retry_delay(&self, base_window: u64) -> u64 {
        let base = base_window.max(1);
        if self.transient_failures == 0 {
            return base;
        }
        let factor = 1u64 << self.transient_failures.min(4);
        base.saturating_mul(factor)
            .min(MAX_HOST_RETRY_WINDOW_SNAPSHOTS.max(base))
    }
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
        shooter: None,
        tick: send.tick,
        seq,
        full,
        spawned: send.spawned,
        updated: send.updated,
        despawned: send.despawned,
        rejected: false,
        parts_total,
        parts_accepted: 0,
        parts_ok: vec![false; parts_total as usize],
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
    /// Temporary refusals because the transport queue had no room (retry later; plan 69 R3).
    pub no_space_failures: u64,
    /// Refusals because the peer/session is closed (no retry; plan 69 R3).
    pub closed_failures: u64,
    /// New full builds deferred because the total active-build byte cap was reached.
    pub active_build_deferred: u64,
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

/// Distance and movement class when a change first became observable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InterestTier {
    Near,
    FarMoving,
    FarIdle,
}

/// One marker per dirty visible id, never a copy of the deferred payload.
#[derive(Clone, Copy)]
pub(super) struct ChangeStart {
    pub(super) tick: Tick,
    pub(super) seq: u64,
    pub(super) tier: InterestTier,
}

/// Per-client host state: interest set, viewer, acknowledged baseline tick, the client's known
/// object states (updated on acknowledgements only for the records actually sent at that tick,
/// so budget-deferred records stay pending), bounded sent history and wave 23B scheduling state.
pub(super) struct HostClient {
    acked_shooter: Option<[f32; 3]>,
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
    /// Ordered by id, bounded by the current visible set. Reset on ACK or reversion.
    pub(super) changes: Vec<(u32, ChangeStart)>,
    /// Keep a stable phase for far NPCs after the first crowded budget miss.
    pub(super) stagger: bool,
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
    /// Plan 69 R1: the single active full snapshot publication of this client (immutable
    /// parts + acceptance cursor). `None` when no full build is held.
    pub(super) active_full: Option<ActiveFullBuild>,
    /// Plan 69 R3: the transport reported the session/peer closed; emissions stop until the
    /// client rejoins or resyncs.
    pub(super) closed: bool,
}

impl HostClient {
    pub(super) fn oldest_outstanding(&self) -> Option<Tick> {
        self.sent.iter().find(|s| !s.rejected).map(|s| s.tick)
    }

    fn new(config: &ReplicationConfig, viewer: [f32; 3]) -> Self {
        Self {
            interest: InterestSet::new(config.interest),
            viewer,
            visible_sectors: None,
            acked_shooter: None,
            acked_tick: Tick::ZERO,
            states: BTreeMap::new(),
            has_full: false,
            sent: VecDeque::new(),
            last_sent: BTreeMap::new(),
            changes: Vec::new(),
            stagger: false,
            traffic: ClientTrafficStats::default(),
            last_delta_fingerprint: 0,
            last_delta_seq: 0,
            without_base_since: Some(Instant::now()),
            without_base_ms: 0,
            failed_fingerprint: 0,
            consecutive_failures: 0,
            blocked_fingerprint: 0,
            active_full: None,
            closed: false,
        }
    }
}

/// Host-side snapshot producer (see the [module docs](self)).
pub struct HostReplication {
    pub(super) config: ReplicationConfig,
    pub(super) registry: ReplicationRegistry,
    pub(super) kinds: BTreeMap<u32, u16>,
    pub(super) current: Arc<BTreeMap<u32, ObjectState>>,
    pub(super) snapshots: VecDeque<(Tick, Arc<BTreeMap<u32, ObjectState>>, Instant)>,
    pub(super) clients: BTreeMap<PeerId, HostClient>,
    pub(super) last_publish: Option<Instant>,
    last_world_slot: Option<u128>,
    pub(super) world_hz: u32,
    pub(super) next_builder: usize,
    pub(super) stats: HostReplicationStats,
    /// Monotonic publish counter (rate tiers and recently-changed tracking).
    pub(super) publish_seq: u64,
    /// Monotonic build id of a split full snapshot (plan 53 N2).
    pub(super) snapshot_build_seq: u64,
    /// `object_id -> publish_seq` of the last publish where its state changed at wire precision.
    pub(super) last_change: BTreeMap<u32, u64>,
    pub(super) last_cover: BTreeMap<u32, u64>,
}

impl HostReplication {
    // A spectator's interest-set viewer is not an authoritative firing origin.
    pub(crate) fn record_shooter(&mut self, peer: PeerId, tick: Tick, position: [f32; 3]) {
        if let Some(sent) = self.clients.get_mut(&peer).and_then(|c| c.sent.back_mut()) {
            if sent.tick == tick && sent.shooter.is_none() {
                sent.shooter = Some(position);
            }
        }
    }

    pub(crate) fn observed_shot(&self, peer: PeerId, tick: Tick, id: u32) -> Option<([f32; 3], [f32; 3])> {
        let target = self.observed_position(peer, tick, id)?;
        Some((self.clients.get(&peer)?.acked_shooter?, target))
    }

    // Only the most recent acknowledged view belongs to this shooter. The
    // ring time is server-owned; delaying an ACK cannot extend its lifetime.
    pub(crate) fn observed_position(&self, peer: PeerId, tick: Tick, id: u32) -> Option<[f32; 3]> {
        let client = self.clients.get(&peer)?;
        if !client.has_full || tick == Tick::ZERO || tick != client.acked_tick {
            return None;
        }
        let (_, states, published) = self.snapshots.iter().rev().find(|(t, _, _)| *t == tick)?;
        if published.elapsed() > std::time::Duration::from_millis(200) {
            return None;
        }
        let position = client.states.get(&id)?.position;
        // A budget-deferred update may have left this client with a much
        // older pose than the snapshot tick. Do not rewind to that pose.
        (states.get(&id)?.position == position).then_some(position)
    }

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
            last_world_slot: None,
            world_hz: super::super::PLAYER_TICK_HZ,
            next_builder: 0,
            stats: HostReplicationStats::default(),
            publish_seq: 0,
            snapshot_build_seq: 0,
            last_change: BTreeMap::new(),
            last_cover: BTreeMap::new(),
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

    pub(crate) fn pending_changes(
        &self,
        peer: PeerId,
        observed: Tick,
    ) -> impl Iterator<Item = (Tick, InterestTier, bool)> + '_ {
        self.clients.get(&peer).into_iter().flat_map(move |client| {
            let snapshot = client.sent.iter().find(|sent| sent.tick == observed && !sent.rejected);
            client.changes.iter().map(move |(id, start)| {
                let included = snapshot.is_some_and(|sent| {
                    sent.tick >= start.tick && (sent.updated.binary_search(id).is_ok()
                        || sent.spawned.binary_search(id).is_ok())
                });
                (start.tick, start.tier, included)
            })
        })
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

    /// Reports the transport outcome of one emitted snapshot message (plan 53 N1, plan 69
    /// R1/R3).
    ///
    /// * delivered — counts the message and its envelope bytes; the logical snapshot is
    ///   accepted once every distinct part was accepted (parts already accepted are never
    ///   counted twice and are never re-emitted);
    /// * temporary refusal (no queue room) — the refused part stays pending for a bounded
    ///   resend ([`SendFeedback::Deferred`]); accepted parts of the same build are kept and
    ///   the snapshot never advances the base until every part is accepted;
    /// * payload above the transport limit — the build is permanently unusable: its entry is
    ///   marked `rejected`, the `last_sent` bookkeeping captured at format time is restored
    ///   and identical content is suspended after [`MAX_SEND_ATTEMPTS`] refusals
    ///   ([`SendFeedback::Blocked`]);
    /// * closed session — emissions to the peer stop until rejoin/resync
    ///   ([`SendFeedback::Rejected`]).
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
        let bytes = outcome.envelope_bytes();
        let delivered = outcome.is_delivered();
        let kind = outcome.refusal_kind();
        let limit = outcome.limit();
        let Some(client) = clients.get_mut(&peer) else {
            // Peer left between formatting and sending: global counters only.
            if delivered {
                stats.messages_accepted += 1;
                stats.envelope_bytes_accepted += bytes as u64;
                return SendFeedback::Accepted;
            }
            stats.send_failures += 1;
            match kind {
                Some(RefusalKind::Oversized) => stats.oversized_failures += 1,
                Some(RefusalKind::Closed) => stats.closed_failures += 1,
                _ => stats.no_space_failures += 1,
            }
            return SendFeedback::Rejected;
        };
        if delivered {
            stats.messages_accepted += 1;
            stats.envelope_bytes_accepted += bytes as u64;
            client.traffic.accepted_messages += 1;
            client.traffic.accepted_bytes += bytes as u64;
            if let Some(active) = client.active_full.as_mut() {
                if active.tick == tick && (part_index as usize) < active.accepted.len() {
                    active.reported = true;
                    if !active.accepted[part_index as usize] {
                        active.accepted[part_index as usize] = true;
                        active.accepted_count = active.accepted_count.saturating_add(1);
                    }
                    if active.pending == Some(part_index)
                        && active.accepted[part_index as usize]
                    {
                        active.pending = None;
                    }
                }
            }
            if let Some(index) = client.sent.iter().rposition(|entry| entry.tick == tick) {
                if !client.sent[index].rejected {
                    let total = client.sent[index].parts_total;
                    let slot = &mut client.sent[index];
                    let mut newly_accepted = false;
                    match slot.parts_ok.get_mut(part_index as usize) {
                        Some(flag) => {
                            if !*flag {
                                *flag = true;
                                slot.parts_accepted = slot.parts_accepted.saturating_add(1);
                                newly_accepted = true;
                            }
                        }
                        None => {
                            if slot.parts_accepted < total {
                                slot.parts_accepted = slot.parts_accepted.saturating_add(1);
                                newly_accepted = true;
                            }
                        }
                    }
                    if newly_accepted && slot.parts_accepted >= total {
                        stats.snapshots_accepted += 1;
                        client.traffic.accepted_snapshots += 1;
                        client.failed_fingerprint = 0;
                        client.consecutive_failures = 0;
                        client.blocked_fingerprint = 0;
                        if let Some(active) = client.active_full.as_mut() {
                            if active.tick == tick {
                                active.failures = 0;
                                active.transient_failures = 0;
                            }
                        }
                    }
                }
            }
            return SendFeedback::Accepted;
        }
        stats.send_failures += 1;
        client.traffic.send_failures += 1;
        match kind {
            Some(RefusalKind::Oversized) => {
                stats.oversized_failures += 1;
                client.traffic.oversized_failures += 1;
            }
            Some(RefusalKind::Closed) => {
                stats.closed_failures += 1;
                client.traffic.closed_failures += 1;
            }
            _ => {
                stats.no_space_failures += 1;
                client.traffic.no_space_failures += 1;
            }
        }
        if kind == Some(RefusalKind::Closed) {
            log::debug!(
                "net: snapshot send to peer {} refused: session closed (tick {}, part {}, {} bytes)",
                peer.raw(),
                tick.raw(),
                part_index,
                bytes
            );
            client.closed = true;
            if let Some(index) = client.sent.iter().rposition(|entry| entry.tick == tick) {
                client.sent[index].rejected = true;
            }
            client.active_full = None;
            return SendFeedback::Rejected;
        }
        let active_matches = client
            .active_full
            .as_ref()
            .is_some_and(|active| active.tick == tick && (part_index as usize) < active.parts.len());
        let Some(index) = client.sent.iter().rposition(|entry| entry.tick == tick) else {
            return SendFeedback::Rejected;
        };
        let fingerprint = client.sent[index].fingerprint;
        let parts_total = client.sent[index].parts_total;
        if kind == Some(RefusalKind::Oversized) {
            // The payload can never be delivered as is: the whole build is unusable.
            if !client.sent[index].rejected {
                let seq = client.sent[index].seq;
                let mut undo = std::mem::take(&mut client.sent[index].last_sent_undo);
                if index + 1 < client.sent.len() {
                    // A later rejection must not restore this failed send either.
                    // Patch the bounded undo chain only for out-of-order feedback.
                    undo.sort_unstable_by_key(|&(id, _)| id);
                    for later in client.sent.iter_mut().skip(index + 1) {
                        for (id, prior) in &mut later.last_sent_undo {
                            if *prior == Some(seq) {
                                if let Ok(at) = undo.binary_search_by_key(&*id, |&(id, _)| id) {
                                    *prior = undo[at].1;
                                }
                            }
                        }
                    }
                }
                for (id, previous) in undo {
                    // An exit or a newer send supersedes this scheduling entry.
                    if client.last_sent.get(&id) != Some(&seq) {
                        continue;
                    }
                    match previous {
                        Some(seq) if client.interest.contains(id) => {
                            client.last_sent.insert(id, seq);
                        }
                        _ => {
                            client.last_sent.remove(&id);
                        }
                    }
                }
                client.sent[index].rejected = true;
            }
            if let Some(active) = client.active_full.as_mut() {
                if active.tick == tick {
                    active.reported = true;
                    if !active.round_refused {
                        active.round_refused = true;
                        active.failures = active.failures.saturating_add(1);
                        active.permanent_failures =
                            active.permanent_failures.saturating_add(1);
                    }
                }
            }
            if fingerprint != 0 && client.failed_fingerprint == fingerprint {
                client.consecutive_failures = client.consecutive_failures.saturating_add(1);
            } else {
                client.failed_fingerprint = fingerprint;
                client.consecutive_failures = 1;
            }
            if client.consecutive_failures == 1 {
                log::warn!(
                    "net: snapshot send to peer {} refused (tick {}, part {}/{}, {} bytes, limit {}, oversized true); retrying after the coalesce window",
                    peer.raw(),
                    tick.raw(),
                    part_index,
                    parts_total,
                    bytes,
                    limit
                );
            }
            let mut feedback = SendFeedback::Rejected;
            if client.consecutive_failures >= MAX_SEND_ATTEMPTS {
                if client.blocked_fingerprint != fingerprint {
                    log::error!(
                        "net: suspending retries to peer {} after {} oversized snapshot sends (tick {}, part {}/{}, {} bytes, limit {}); waiting for new content or resync",
                        peer.raw(),
                        client.consecutive_failures,
                        tick.raw(),
                        part_index,
                        parts_total,
                        bytes,
                        limit
                    );
                }
                client.blocked_fingerprint = fingerprint;
                if let Some(active) = client.active_full.as_mut() {
                    if active.tick == tick {
                        active.blocked = true;
                    }
                }
                feedback = SendFeedback::Blocked;
            }
            return feedback;
        }
        if !client.sent[index].full {
            // Deltas are never retried in place. A refused datagram cannot
            // become an ACK baseline even if a stale client names its tick.
            client.sent[index].rejected = true;
        }
        // Temporary lack of queue room: keep the refused part pending, keep the accepted
        // parts, do not roll back `last_sent` and never count towards the permanent suspension.
        if let Some(active) = client.active_full.as_mut() {
            if active.tick == tick {
                active.reported = true;
                if !active
                    .accepted
                    .get(part_index as usize)
                    .copied()
                    .unwrap_or(false)
                {
                    active.pending =
                        Some(active.pending.map_or(part_index, |p| p.min(part_index)));
                }
                if !active.round_refused {
                    active.round_refused = true;
                    active.failures = active.failures.saturating_add(1);
                    active.transient_failures = active.transient_failures.saturating_add(1);
                }
            }
        }
        if fingerprint != 0 && client.failed_fingerprint == fingerprint {
            // Diagnostic streak only, capped: temporary refusals never suspend retries.
            client.consecutive_failures = client
                .consecutive_failures
                .saturating_add(1)
                .min(MAX_SEND_ATTEMPTS);
        } else {
            client.failed_fingerprint = fingerprint;
            client.consecutive_failures = 1;
        }
        if active_matches && client.consecutive_failures == 1 {
            log::debug!(
                "net: snapshot send to peer {} deferred (no room; tick {}, part {}/{}, {} bytes, limit {}); retrying with the bounded timer",
                peer.raw(),
                tick.raw(),
                part_index,
                parts_total,
                bytes,
                limit
            );
        }
        SendFeedback::Deferred
    }

    /// Processes a `SnapshotAck` from `peer`: updates the client's known object states with the
    /// records actually sent at `tick` (state taken from the snapshot ring) when that snapshot
    /// was sent and is still in the ring. Budget-deferred records are not in that list and stay
    /// pending. A snapshot whose send was refused is never confirmed and never moves the base.
    /// Returns `true` when the acknowledged baseline moved.
    pub fn ack_client(&mut self, peer: PeerId, tick: Tick) -> bool {
        // An ACK from an old epoch, an expired packet or an invented future tick
        // cannot invalidate a newer base. Only an outstanding publication can.
        let Some(client) = self.clients.get(&peer) else { return false };
        if tick <= client.acked_tick
            || !client.sent.iter().any(|entry| entry.tick == tick && !entry.rejected)
        {
            return false;
        }
        let snapshot = match self.snapshots.iter().find(|(snapshot_tick, _, _)| *snapshot_tick == tick)
        {
            Some((_, snapshot, _)) => snapshot.clone(),
            None => {
                // Acknowledged snapshot evicted from the ring: force a full snapshot next publish.
                if let Some(client) = self.clients.get_mut(&peer) {
                    client.has_full = false;
                    client.acked_tick = Tick::ZERO;
                    client.states.clear();
                    client.changes.clear();
                    client.sent.clear();
                    client.active_full = None;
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
        // A full build whose parts are still being accepted by the transport cannot have
        // been assembled by the client yet: its acknowledgement never advances the base.
        if client
            .active_full
            .as_ref()
            .is_some_and(|active| active.tick == tick && active.reported && !active.all_accepted())
        {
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
            client.changes.clear();
        } else {
            client.changes.retain(|(id, start)| {
                start.tick > tick || (entry.updated.binary_search(id).is_err()
                    && entry.spawned.binary_search(id).is_err())
            });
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
        client.acked_shooter = entry.shooter;
        client.acked_tick = tick;
        client.has_full = true;
        client.failed_fingerprint = 0;
        client.consecutive_failures = 0;
        client.blocked_fingerprint = 0;
        // A confirmed base supersedes any held full build at or before it; a newer held build
        // stays active (the baseline below it is held until the build is confirmed or cancelled).
        if client
            .active_full
            .as_ref()
            .is_some_and(|active| active.tick <= tick)
        {
            client.active_full = None;
        }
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
                client.changes.clear();
                client.sent.clear();
                client.active_full = None;
                client.closed = false;
                client.failed_fingerprint = 0;
                client.consecutive_failures = 0;
                client.blocked_fingerprint = 0;
                true
            }
            None => false,
        }
    }

    /// The world clock is authoritative. Never publish two poses for a
    /// frozen tick, or send a burst to catch up after a long pause.
    pub(crate) fn publish_world_tick(&mut self, tick: Tick, hz: u32) -> bool {
        if tick == Tick::ZERO { return false; }
        let slot = u128::from(tick.raw() - 1) * u128::from(self.config.snapshot_hz.max(1))
            / u128::from(hz.max(1));
        if self.last_world_slot.is_some_and(|last| slot <= last) {
            return false;
        }
        self.last_world_slot = Some(slot);
        self.world_hz = hz.max(1);
        true
    }

    /// Keep publication aligned with the original phase, skipping missed slots.
    pub(super) fn note_publish(&mut self, now: Instant) {
        let period = self.config.snapshot_interval().as_nanos().max(1);
        let remainder = self.last_publish.map_or(0, |last| {
            now.saturating_duration_since(last).as_nanos() % period
        });
        self.last_publish = Some(now - std::time::Duration::from_nanos(remainder as u64));
    }

    /// `true` when enough wall-clock time has passed since the last publish.
    pub fn publish_due(&self, now: Instant) -> bool {
        match self.last_publish {
            None => true,
            Some(last) => now.duration_since(last) >= self.config.snapshot_interval(),
        }
    }
}

/// Emits one retry/repeat round of the client's active full build (plan 69 R1): the parts
/// selected by [`ActiveFullBuild::parts_to_emit`] are cloned into [`Outgoing`], the build's
/// round bookkeeping is advanced and the formatted/retry counters are updated. Parts already
/// accepted by the transport are never selected again. Returns the number of emitted parts.
pub(super) fn emit_active_round(
    outgoing: &mut Vec<Outgoing>,
    stats: &mut HostReplicationStats,
    client: &mut HostClient,
    peer: PeerId,
    seq: u64,
) -> usize {
    let HostClient {
        active_full, traffic, ..
    } = client;
    let Some(active) = active_full.as_mut() else {
        return 0;
    };
    let indices = active.parts_to_emit();
    if indices.is_empty() {
        return 0;
    }
    let tick = active.tick;
    let parts_total = active.parts.len() as u32;
    let retried = active.rounds > 0;
    let mut bytes = 0usize;
    for &part_index in &indices {
        let index = part_index as usize;
        if index >= active.parts.len() {
            continue;
        }
        bytes = bytes.saturating_add(active.part_bytes[index]);
        outgoing.push(Outgoing {
            peer,
            channel: Channel::ReliableUnordered,
            message: active.parts[index].clone(),
            tick,
            part_index,
            part_count: parts_total,
        });
    }
    active.rounds = active.rounds.saturating_add(1);
    active.round_refused = false;
    active.last_emit_seq = seq;
    let emitted = indices.len() as u64;
    stats.snapshots_sent += 1;
    stats.formatted_snapshots += 1;
    stats.formatted_parts += emitted;
    stats.bytes_sent += bytes as u64;
    traffic.snapshots_sent += 1;
    traffic.formatted_snapshots += 1;
    traffic.formatted_parts += emitted;
    traffic.bytes_sent += bytes as u64;
    if retried {
        stats.retries += 1;
        traffic.retries += 1;
    }
    indices.len()
}

fn client_without_base_ms(client: &HostClient, now: Instant) -> u64 {
    match client.without_base_since {
        Some(started) => client
            .without_base_ms
            .saturating_add(now.duration_since(started).as_millis() as u64),
        None => client.without_base_ms,
    }
}
