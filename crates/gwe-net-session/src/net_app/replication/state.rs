use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::Instant;

use gwe_core::EntityId;
use gwe_net::{
    Channel, InterestSet, NetMessage, ObjectState, PeerId, SnapshotDelta, Tick,
};
use gwe_world::ReplicationRegistry;

use super::config::{sanitize_coord, ReplicationConfig, SENT_HISTORY};
use super::policy::{ClientTrafficStats, Outgoing, SendCounts};

/// One sent snapshot remembered per client until acknowledged (bounded by [`SENT_HISTORY`]).
///
/// With the wave 23B budget a snapshot delta may omit records (they stay pending against the
/// client's known state), so an acknowledgement updates the per-client known state only for
/// the records actually sent at that tick.
pub(super) struct SentSnapshot {
    tick: Tick,
    full: bool,
    spawned: Vec<u32>,
    updated: Vec<u32>,
    despawned: Vec<u32>,
}

/// Records one emitted snapshot in the per-client stats/history and queues the outgoing message.
#[allow(clippy::too_many_arguments)]
pub(super) fn record_send(
    outgoing: &mut Vec<Outgoing>,
    stats: &mut HostReplicationStats,
    client: &mut HostClient,
    peer: PeerId,
    tick: Tick,
    delta: SnapshotDelta,
    channel: Channel,
    bytes: usize,
    counts: SendCounts,
    fingerprint: u64,
    seq: u64,
) {
    let spawns = delta.spawns.len() as u64;
    let despawns = delta.despawns.len() as u64;
    let objects = delta.objects.len() as u64;
    let full = delta.header.is_full();
    let sent = SentSnapshot {
        tick,
        full,
        spawned: delta.spawns.iter().map(|spawn| spawn.object_id).collect(),
        updated: delta.objects.iter().map(|object| object.object_id).collect(),
        despawned: delta.despawns.clone(),
    };
    outgoing.push(Outgoing {
        peer,
        channel,
        message: NetMessage::Delta(delta),
    });
    while client.sent.len() >= SENT_HISTORY {
        client.sent.pop_front();
        stats.history_evictions += 1;
        client.traffic.history_evictions += 1;
    }
    client.sent.push_back(sent);
    client.last_delta_fingerprint = fingerprint;
    client.last_delta_seq = seq;
    stats.snapshots_sent += 1;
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
    let traffic = &mut client.traffic;
    traffic.snapshots_sent += 1;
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
}

/// Host-side counters (diagnostics, tests and benchmarks).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostReplicationStats {
    /// Snapshot deltas emitted (full + incremental).
    pub snapshots_sent: u64,
    /// Full snapshots emitted (join/resync/ring eviction).
    pub full_snapshots_sent: u64,
    /// Incremental deltas emitted.
    pub deltas_sent: u64,
    /// Spawn records sent.
    pub spawns_sent: u64,
    /// Despawn records sent.
    pub despawns_sent: u64,
    /// Changed-object records sent.
    pub objects_sent: u64,
    /// Publish passes skipped because the client had no changes.
    pub empty_skipped: u64,
    /// Estimated wire bytes emitted (envelope + header + records).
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
            last_change: BTreeMap::new(),
        }
    }

    /// Effective configuration.
    pub fn config(&self) -> ReplicationConfig {
        self.config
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

    /// Host replication counters.
    pub fn stats(&self) -> HostReplicationStats {
        self.stats
    }

    /// Wave 23B: per-client traffic/scheduling counters (`None` when the peer is unknown).
    pub fn client_traffic(&self, peer: PeerId) -> Option<ClientTrafficStats> {
        self.clients.get(&peer).map(|client| client.traffic)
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

    /// Processes a `SnapshotAck` from `peer`: updates the client's known object states with the
    /// records actually sent at `tick` (state taken from the snapshot ring) when that snapshot
    /// was sent and is still in the ring. Budget-deferred records are not in that list and stay
    /// pending. Returns `true` when the acknowledged baseline moved.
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
                }
                return false;
            }
        };
        let Some(client) = self.clients.get_mut(&peer) else {
            return false;
        };
        if client.has_full && tick <= client.acked_tick {
            return false;
        }
        let Some(index) = client.sent.iter().rposition(|entry| entry.tick == tick) else {
            return false;
        };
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
        true
    }

    /// Forces a full snapshot for `peer` on the next publish (client resync request).
    pub fn request_full(&mut self, peer: PeerId) -> bool {
        match self.clients.get_mut(&peer) {
            Some(client) => {
                client.has_full = false;
                client.acked_tick = Tick::ZERO;
                client.states.clear();
                client.sent.clear();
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
