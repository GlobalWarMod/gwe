//! Entity replication layer of the network session (wave 22A, D26/D27): host snapshot
//! production (spawn/despawn lifecycle + field-mask deltas + per-client ack baselines + interest
//! set) and the client replica that applies [`SnapshotDelta`]s to the local view state.
//!
//! # Model
//!
//! * **Host** ([`HostReplication`]): every publish (default 20 Hz, [`ReplicationConfig`]) it
//!   observes the world object list ([`ReplicatedObject`], or [`objects_from_sim`] for the
//!   `--headless`/simulation world), syncs the [`ReplicationRegistry`] (stable `ObjectId`,
//!   host-authoritative assignment, deterministic ascending ordering), stores the snapshot in a
//!   bounded ring and emits one [`SnapshotDelta`] per joined client:
//!   * **full snapshot** (`header.base_tick == 0`): every object in the client's interest set as
//!     a [`SpawnRecord`] with full state — sent on join, after a resync request, or when the
//!     client's acknowledged baseline left the snapshot ring;
//!   * **delta** (`header.base_tick == client.acked_tick`): `despawns` (left interest / removed),
//!     `spawns` (entered interest / new objects) and `objects` field-mask records whose mask is
//!     computed by [`diff_mask`] at the wire precision of the codec (so unchanged objects and
//!     sub-quantum noise are never sent).
//!   Each delta is computed against the client's **acknowledged** baseline snapshot, not against
//!   the previous sent packet: a lost packet is simply covered by the next delta (cumulative),
//!   a reordered or duplicated packet is ignored by the client's tick check, and a lost ack is
//!   recovered by the client repeating `SnapshotAck` (see below). A snapshot with nothing to say
//!   is not sent.
//! * **Client** ([`ClientReplication`]): owns a [`DeltaReplica`] and the object kinds. Full
//!   snapshots replace the replica, deltas merge on top when `header.base_tick == replica.tick`.
//!   Replies with `SnapshotAck { tick }` after every applied snapshot; when a delta does not fit
//!   its replica tick it acknowledges the replica tick again (server rebases), or sends
//!   `SnapshotRequest` (reliable) when it has no usable baseline.
//! * **Interest set** ([`gwe_net::InterestSet`]): per client, radius + hysteresis around the
//!   client viewer position ([`HostReplication::set_client_viewer`]) with an optional sector
//!   filter ([`HostReplication::set_client_visible_sectors`] + [`ReplicatedObject::sector`],
//!   filled from `SectorGraph::sector_at` / the portal culler). Objects outside the set are
//!   despawned on the client and re-spawned when they re-enter.
//!
//! # Wire budget of one object delta
//!
//! | field | mask | bytes | precision |
//! |---|---|---|---|
//! | object id | — | 3–4 (varint) | `ObjectId` (dynamic ids) |
//! | record length | — | 1–2 | varint |
//! | mask | — | 1 | [`gwe_net::NetFieldMask`] |
//! | position | `POSITION` | ≤ 9 | 1/128 m, error ≤ 3.9 mm |
//! | yaw + pitch | `ROTATION` | 4 | `u16`/turn, error ≤ 4.79e-5 rad |
//! | velocity | `VELOCITY` | 12 | raw f32 bits |
//! | animation clip + phase | `ANIMATION` | 4 | `u16` clip, `u16` phase (error ≤ 1.5e-5) |
//! | hp | `HP` | 1–3 | 0.1 HP |
//! | flags | `FLAGS` | 1–5 | raw `u32` |
//!
//! A typical moving NPC sends `POSITION | ANIMATION` (≈ 17–19 bytes per snapshot); stationary
//! objects send nothing.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gwe_core::EntityId;
use gwe_headless::sim::WorldSim;
use gwe_net::{
    diff_mask, Channel, DeltaHeader, DeltaReplica, DeltaWriter, InterestConfig, InterestObject,
    InterestSet, NetMessage, ObjectDelta, ObjectState, PeerId, SnapshotDelta, SpawnRecord, Tick,
    MAX_DESPOWNS, MAX_SPAWNS,
};
use gwe_world::ReplicationRegistry;

/// Default snapshot broadcast rate of the host, in Hz.
pub const DEFAULT_SNAPSHOT_HZ: u32 = 20;
/// Number of published snapshots kept in the host ring for client baselines/acks.
pub const DEFAULT_SNAPSHOT_HISTORY: usize = 64;
/// Maximum number of unacknowledged sent snapshots remembered per client.
pub const SENT_HISTORY: usize = 32;

/// Entity kind of a simulation NPC ([`objects_from_sim`]).
pub const KIND_NPC: u16 = 1;
/// Replicated object flags: object is alive (`agent_alive`).
pub const FLAG_ALIVE: u32 = 1 << 0;
/// Replicated object flags: object is moving (speed > 0.05 m/s).
pub const FLAG_MOVING: u32 = 1 << 1;
/// Shift of the team/group bits inside [`ObjectState::flags`].
pub const FLAG_TEAM_SHIFT: u32 = 8;
/// Entity kind of a replicated world item (wave 22C; `key = ITEM_KEY_BASE + spawn_id`).
pub const KIND_ITEM: u16 = 2;

/// Tuning of the replication layer (per [`NetSession`](super::NetSession)).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplicationConfig {
    /// Host snapshot broadcast rate in Hz (`0`/`1` = every wall-clock check, default 20).
    pub snapshot_hz: u32,
    /// Number of published snapshots kept for client baselines (default 64 ≈ 3.2 s at 20 Hz).
    pub history: usize,
    /// Per-client interest set radius, hysteresis and optional sector filter.
    pub interest: InterestConfig,
}

impl Default for ReplicationConfig {
    fn default() -> Self {
        Self {
            snapshot_hz: DEFAULT_SNAPSHOT_HZ,
            history: DEFAULT_SNAPSHOT_HISTORY,
            interest: InterestConfig::default(),
        }
    }
}

impl ReplicationConfig {
    /// Sets the snapshot rate in Hz (`0` is clamped to `1`).
    pub fn with_snapshot_hz(mut self, hz: u32) -> Self {
        self.snapshot_hz = hz.max(1);
        self
    }

    /// Sets the snapshot ring length (clamped to `1..`).
    pub fn with_history(mut self, history: usize) -> Self {
        self.history = history.max(1);
        self
    }

    /// Sets the interest radius and hysteresis in meters.
    pub fn with_interest(mut self, radius: f32, hysteresis: f32) -> Self {
        self.interest = InterestConfig::new(radius, hysteresis).with_sectors(self.interest.use_sectors);
        self
    }

    /// Enables or disables the optional sector filter of the interest set.
    pub fn with_sectors(mut self, use_sectors: bool) -> Self {
        self.interest = self.interest.with_sectors(use_sectors);
        self
    }

    /// Wall-clock interval between host snapshots.
    pub fn snapshot_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.snapshot_hz.max(1) as f64)
    }
}

/// One replicated world object seen by the host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplicatedObject {
    /// Host-local stable key (for [`objects_from_sim`] the agent index); new keys are registered
    /// in ascending key order so dynamic [`gwe_core::ObjectId`] assignment is deterministic.
    pub key: u64,
    /// Entity kind passed to clients in the spawn record ([`KIND_NPC`], player, item, ...).
    pub kind: u16,
    /// Replicated state.
    pub state: ObjectState,
    /// Optional sector (`SectorGraph::sector_at`), used by the sector interest filter.
    pub sector: Option<u32>,
}

/// Builds the replicated object list of the simulation world ([`WorldSim`]): one
/// [`KIND_NPC`] object per agent (`key` = agent index), position/velocity from ECS components,
/// hp/alive/team from the combat state, yaw from the horizontal velocity, animation clip from
/// the horizontal speed (`0` idle, `1` walk, `2` run) and a position-derived phase.
///
/// Keys are ascending and unique, so host ids are deterministic for a given agent count.
pub fn objects_from_sim(sim: &WorldSim) -> Vec<ReplicatedObject> {
    let count = sim.agent_count();
    let mut out = Vec::with_capacity(count);
    for index in 0..count {
        let Some(pos) = sim.agent_position(index) else {
            continue;
        };
        let vel = sim.agent_velocity(index).unwrap_or(gwe_core::Vec3::ZERO);
        let x = sanitize_coord(pos.x);
        let y = sanitize_coord(pos.y);
        let z = sanitize_coord(pos.z);
        let vx = sanitize_coord(vel.x);
        let vy = sanitize_coord(vel.y);
        let vz = sanitize_coord(vel.z);
        let speed = (vx * vx + vz * vz).sqrt();
        let moving = speed > 0.05;
        let yaw = if moving {
            let yaw = vx.atan2(vz);
            if yaw.is_finite() {
                yaw
            } else {
                0.0
            }
        } else {
            0.0
        };
        let anim_clip = if !moving {
            0
        } else if speed < 4.0 {
            1
        } else {
            2
        };
        let anim_phase = ((x + z) * 0.125).rem_euclid(1.0);
        let hp = sim.agent_hp(index);
        let mut flags = u32::from(sim.agent_team(index)) << FLAG_TEAM_SHIFT;
        if sim.agent_alive(index) {
            flags |= FLAG_ALIVE;
        }
        if moving {
            flags |= FLAG_MOVING;
        }
        out.push(ReplicatedObject {
            key: index as u64,
            kind: KIND_NPC,
            state: ObjectState {
                position: [x, y, z],
                yaw,
                pitch: 0.0,
                velocity: [vx, vy, vz],
                anim_clip,
                anim_phase,
                hp: if hp.is_finite() { hp } else { 0.0 },
                flags,
            },
            sector: None,
        });
    }
    out
}

fn sanitize_coord(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

/// One message the host has to send to a peer.
#[derive(Clone, Debug, PartialEq)]
pub struct Outgoing {
    /// Target peer.
    pub peer: PeerId,
    /// Transport channel (`ReliableUnordered` for full snapshots, `Unreliable` for deltas).
    pub channel: Channel,
    /// Protocol message (`NetMessage::Delta`).
    pub message: NetMessage,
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
}

/// Per-client host state: interest set, viewer, baseline acknowledgement and sent snapshots.
struct HostClient {
    interest: InterestSet,
    viewer: [f32; 3],
    visible_sectors: Option<Vec<u32>>,
    acked_tick: Tick,
    acked_ids: Arc<BTreeSet<u32>>,
    has_full: bool,
    /// `(tick, visible ids)` of snapshots sent but not yet acknowledged.
    sent: VecDeque<(Tick, Arc<BTreeSet<u32>>)>,
}

impl HostClient {
    fn new(config: &ReplicationConfig, viewer: [f32; 3]) -> Self {
        Self {
            interest: InterestSet::new(config.interest),
            viewer,
            visible_sectors: None,
            acked_tick: Tick::ZERO,
            acked_ids: Arc::new(BTreeSet::new()),
            has_full: false,
            sent: VecDeque::new(),
        }
    }
}

/// Host-side snapshot producer (see the [module docs](self)).
pub struct HostReplication {
    config: ReplicationConfig,
    registry: ReplicationRegistry,
    kinds: BTreeMap<u32, u16>,
    current: Arc<BTreeMap<u32, ObjectState>>,
    snapshots: VecDeque<(Tick, Arc<BTreeMap<u32, ObjectState>>)>,
    clients: BTreeMap<PeerId, HostClient>,
    last_publish: Option<Instant>,
    stats: HostReplicationStats,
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

    /// Processes a `SnapshotAck` from `peer`: promotes the baseline to snapshot `tick` when that
    /// snapshot was sent and is still in the ring. Returns `true` when the baseline moved.
    pub fn ack_client(&mut self, peer: PeerId, tick: Tick) -> bool {
        let Some(client) = self.clients.get_mut(&peer) else {
            return false;
        };
        if client.has_full && tick <= client.acked_tick {
            return false;
        }
        let Some(index) = client.sent.iter().position(|(sent_tick, _)| *sent_tick == tick) else {
            return false;
        };
        let Some((_, ids)) = client.sent.remove(index) else {
            return false;
        };
        while client
            .sent
            .front()
            .map_or(false, |(sent_tick, _)| *sent_tick <= tick)
        {
            client.sent.pop_front();
        }
        client.acked_tick = tick;
        client.acked_ids = ids;
        client.has_full = true;
        true
    }

    /// Forces a full snapshot for `peer` on the next publish (client resync request).
    pub fn request_full(&mut self, peer: PeerId) -> bool {
        match self.clients.get_mut(&peer) {
            Some(client) => {
                client.has_full = false;
                client.acked_tick = Tick::ZERO;
                client.acked_ids = Arc::new(BTreeSet::new());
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

    /// Publishes the world state at `tick` and returns the per-client messages to send.
    ///
    /// `objects` may be in any order; duplicates keep the last entry and new objects are
    /// registered in ascending `key` order (deterministic host-authoritative ids).
    pub fn replicate(&mut self, tick: Tick, objects: &[ReplicatedObject]) -> Vec<Outgoing> {
        // `Tick::ZERO` is the full-snapshot sentinel of `DeltaHeader::base_tick`; snapshot ticks
        // are always >= 1.
        let tick = if tick.raw() == 0 { Tick::new(1) } else { tick };
        self.last_publish = Some(Instant::now());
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
        let current = Arc::new(current);
        self.current = current.clone();
        self.snapshots.push_back((tick, current.clone()));
        while self.snapshots.len() > self.config.history.max(1) {
            self.snapshots.pop_front();
        }
        let interest_objects: Vec<InterestObject> = self
            .current
            .iter()
            .map(|(object_id, state)| InterestObject {
                object_id: *object_id,
                position: state.position,
                sector: sectors.get(object_id).copied().flatten(),
            })
            .collect();

        let Self {
            kinds,
            current,
            snapshots,
            clients,
            stats,
            ..
        } = self;
        let mut outgoing: Vec<Outgoing> = Vec::new();
        for (&peer, client) in clients.iter_mut() {
            client
                .interest
                .update(client.viewer, &interest_objects, client.visible_sectors.as_deref());
            let mut visible: BTreeSet<u32> = client.interest.set().clone();
            if visible.len() > MAX_SPAWNS {
                visible = visible.into_iter().take(MAX_SPAWNS).collect();
            }
            let visible_arc = Arc::new(visible.clone());
            let baseline = if client.has_full {
                snapshots
                    .iter()
                    .find(|(snapshot_tick, _)| *snapshot_tick == client.acked_tick)
                    .map(|(_, snapshot)| snapshot.clone())
            } else {
                None
            };
            let mut log_send = |stats: &mut HostReplicationStats,
                                client: &mut HostClient,
                                delta: SnapshotDelta,
                                channel: Channel| {
                let spawns = delta.spawns.len() as u64;
                let despawns = delta.despawns.len() as u64;
                let objects = delta.objects.len() as u64;
                let full = delta.header.is_full();
                outgoing.push(Outgoing {
                    peer,
                    channel,
                    message: NetMessage::Delta(delta),
                });
                while client.sent.len() >= SENT_HISTORY {
                    client.sent.pop_front();
                }
                client.sent.push_back((tick, visible_arc.clone()));
                stats.snapshots_sent += 1;
                if full {
                    stats.full_snapshots_sent += 1;
                } else {
                    stats.deltas_sent += 1;
                }
                stats.spawns_sent += spawns;
                stats.despawns_sent += despawns;
                stats.objects_sent += objects;
            };
            let Some(baseline) = baseline else {
                // Full snapshot: every visible object with full state; client replaces its replica.
                let mut delta = SnapshotDelta::new(tick, DeltaHeader::default());
                for &id in &visible {
                    if let Some(state) = current.get(&id) {
                        let kind = kinds.get(&id).copied().unwrap_or(0);
                        delta.spawns.push(SpawnRecord::new(id, kind, *state));
                    }
                }
                log_send(stats, client, delta, Channel::ReliableUnordered);
                continue;
            };
            // Delta against the client's acknowledged baseline snapshot.
            let mut delta = SnapshotDelta::new(
                tick,
                DeltaHeader {
                    base_tick: client.acked_tick,
                    acked_tick: Tick::ZERO,
                    ack_bits: 0,
                },
            );
            for &id in client.acked_ids.iter() {
                if !visible.contains(&id) {
                    delta.despawns.push(id);
                }
            }
            for &id in &visible {
                if !client.acked_ids.contains(&id) {
                    if let Some(state) = current.get(&id) {
                        let kind = kinds.get(&id).copied().unwrap_or(0);
                        delta.spawns.push(SpawnRecord::new(id, kind, *state));
                    }
                }
            }
            for &id in &visible {
                if !client.acked_ids.contains(&id) {
                    continue;
                }
                let Some(state) = current.get(&id) else {
                    continue;
                };
                let Some(base_state) = baseline.get(&id) else {
                    let kind = kinds.get(&id).copied().unwrap_or(0);
                    delta.spawns.push(SpawnRecord::new(id, kind, *state));
                    continue;
                };
                let mask = diff_mask(base_state, state);
                if !mask.is_empty() {
                    let mut writer = DeltaWriter::new();
                    writer.write(state, mask);
                    delta.objects.push(ObjectDelta::new(id, writer.into_bytes()));
                }
            }
            if delta.objects.len() > MAX_SPAWNS {
                // Unreachable in practice: `objects` is a subset of `visible <= MAX_SPAWNS`.
                delta.objects.truncate(MAX_SPAWNS);
            }
            if delta.despawns.len() > MAX_DESPOWNS {
                delta.despawns.truncate(MAX_DESPOWNS);
            }
            if delta.spawns.is_empty() && delta.despawns.is_empty() && delta.objects.is_empty() {
                stats.empty_skipped += 1;
                continue;
            }
            log_send(stats, client, delta, Channel::Unreliable);
        }
        outgoing
    }
}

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

#[cfg(test)]
mod tests {
    use super::super::{LevelIdentity, NetSession};
    use super::*;
    use std::time::{Duration, Instant};

    fn identity() -> LevelIdentity {
        LevelIdentity {
            name: "factory".to_owned(),
            configs_hash: 0x1111_2222_3333_4444,
            geom_hash: 0x5555_6666_7777_8888,
            cform_hash: 0x9999_aaaa_bbbb_cccc,
        }
    }

    fn state(x: f32, hp: f32) -> ObjectState {
        ObjectState {
            position: [x, 0.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            velocity: [1.0, 0.0, 0.0],
            anim_clip: 1,
            anim_phase: 0.25,
            hp,
            flags: FLAG_ALIVE,
        }
    }

    fn object(key: u64, x: f32, hp: f32) -> ReplicatedObject {
        ReplicatedObject {
            key,
            kind: KIND_NPC,
            state: state(x, hp),
            sector: None,
        }
    }

    fn peer1() -> PeerId {
        PeerId::new(1)
    }

    fn apply_all(client: &mut ClientReplication, outgoing: &[Outgoing]) -> Vec<ClientApplyOutcome> {
        let mut outcomes = Vec::new();
        for message in outgoing {
            if let NetMessage::Delta(delta) = &message.message {
                outcomes.push(client.apply(delta));
            }
        }
        outcomes
    }

    fn network_objects(count: usize) -> Vec<ReplicatedObject> {
        (0..count)
            .map(|i| {
                let x = (i % 20) as f32 * 4.0 - 40.0;
                let z = (i / 20) as f32 * 4.0 - 20.0;
                ReplicatedObject {
                    key: i as u64,
                    kind: KIND_NPC,
                    state: ObjectState {
                        position: [x, 0.0, z],
                        yaw: 0.0,
                        pitch: 0.0,
                        velocity: [1.5, 0.0, 0.0],
                        anim_clip: 1,
                        anim_phase: 0.25,
                        hp: 100.0,
                        flags: FLAG_ALIVE | FLAG_MOVING,
                    },
                    sector: None,
                }
            })
            .collect()
    }

    #[test]
    fn full_snapshot_then_ack_baseline_delta_and_idle_skip() {
        let config = ReplicationConfig::default();
        let mut host = HostReplication::new(config);
        let mut client = ClientReplication::new();
        host.client_joined(peer1());

        // Join: full snapshot with every object, base_tick 0.
        let objects = vec![object(10, 1.0, 100.0), object(20, 2.0, 90.0)];
        let out = host.replicate(Tick::new(1), &objects);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].peer, peer1());
        assert_eq!(out[0].channel, Channel::ReliableUnordered);
        let NetMessage::Delta(full) = &out[0].message else {
            panic!("expected delta");
        };
        assert!(full.is_full());
        assert_eq!(full.spawns.len(), 2);
        assert_eq!(full.spawns[0].kind, KIND_NPC);
        // Deterministic ids: keys ascending -> 0x1_0000, 0x1_0001.
        assert_eq!(full.spawns[0].object_id, 0x1_0000);
        assert_eq!(full.spawns[1].object_id, 0x1_0001);

        let outcome = client.apply(full);
        assert!(outcome.applied && outcome.full);
        assert_eq!(outcome.ack, Some(Tick::new(1)));
        assert_eq!(client.len(), 2);
        assert_eq!(client.kind(0x1_0000), Some(KIND_NPC));
        assert!(host.ack_client(peer1(), Tick::new(1)));

        // Nothing moved: no snapshot is sent.
        let out = host.replicate(Tick::new(3), &objects);
        assert!(out.is_empty(), "idle world must not emit deltas");
        assert_eq!(host.stats().empty_skipped, 1);

        // One object moves: delta with base tick 0 and a single POSITION record.
        let mut moved = objects.clone();
        moved[0].state.position[0] += 2.0;
        let out = host.replicate(Tick::new(3), &moved);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].channel, Channel::Unreliable);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert!(!delta.is_full());
        assert_eq!(delta.header.base_tick, Tick::new(1));
        assert_eq!(delta.spawns.len(), 0);
        assert_eq!(delta.despawns.len(), 0);
        assert_eq!(delta.objects.len(), 1);
        assert_eq!(delta.objects[0].object_id, 0x1_0000);
        let outcome = client.apply(delta);
        assert!(outcome.applied);
        assert_eq!(outcome.ack, Some(Tick::new(3)));
        let replicated = client.object(0x1_0000).unwrap();
        assert!((replicated.position[0] - 3.0).abs() <= gwe_net::POS_MAX_ERROR_METERS + 1e-6);
        // Untouched fields and the other object keep their state.
        assert!((replicated.hp - 100.0).abs() < 1e-3);
        assert!((client.object(0x1_0001).unwrap().position[0] - 2.0).abs() <= 1e-4);
        assert!(host.ack_client(peer1(), Tick::new(3)));
    }

    #[test]
    fn lost_delta_is_covered_by_the_next_cumulative_delta() {
        let mut host = HostReplication::new(ReplicationConfig::default());
        let mut client = ClientReplication::new();
        host.client_joined(peer1());
        let objects = vec![object(1, 0.0, 100.0)];
        let out = host.replicate(Tick::new(1), &objects);
        apply_all(&mut client, &out);
        host.ack_client(peer1(), Tick::new(1));

        // Snapshot at tick 3 is lost (never delivered, never acked).
        let mut moved = objects.clone();
        moved[0].state.position[0] = 5.0;
        let lost = host.replicate(Tick::new(3), &moved);
        assert_eq!(lost.len(), 1);
        assert_eq!(client.tick(), Tick::new(1));

        // Snapshot at tick 6 is computed from the same acknowledged baseline (tick 0) and thus
        // carries the cumulative difference 0 -> 6.
        moved[0].state.position[0] = 9.0;
        moved[0].state.hp = 50.0;
        let out = host.replicate(Tick::new(6), &moved);
        assert_eq!(out.len(), 1);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(delta.header.base_tick, Tick::new(1));
        let outcome = client.apply(delta);
        assert!(outcome.applied);
        assert_eq!(client.tick(), Tick::new(6));
        let replicated = client.object(0x1_0000).unwrap();
        assert!((replicated.position[0] - 9.0).abs() <= gwe_net::POS_MAX_ERROR_METERS + 1e-6);
        assert!((replicated.hp - 50.0).abs() < 1e-3);
        assert!(host.ack_client(peer1(), Tick::new(6)));
    }

    #[test]
    fn lost_ack_is_recovered_by_repeated_client_ack() {
        let mut host = HostReplication::new(ReplicationConfig::default());
        let mut client = ClientReplication::new();
        host.client_joined(peer1());
        let objects = vec![object(1, 0.0, 100.0)];
        apply_all(&mut client, &host.replicate(Tick::new(1), &objects));
        host.ack_client(peer1(), Tick::new(1));

        // Snapshot 3 reaches the client but its ack is lost.
        let mut moved = objects.clone();
        moved[0].state.position[0] = 4.0;
        let out = host.replicate(Tick::new(3), &moved);
        let outcomes = apply_all(&mut client, &out);
        assert_eq!(outcomes[0].ack, Some(Tick::new(3)));
        assert_eq!(client.tick(), Tick::new(3));
        // Host still believes the client is at tick 0.

        // Snapshot 6 has base 0; the client rejects it (replica tick 3), repeats ack 3 and does
        // not ask for a resync (the host is only behind).
        moved[0].state.position[0] = 8.0;
        let out = host.replicate(Tick::new(6), &moved);
        let deltas: Vec<&SnapshotDelta> = out
            .iter()
            .filter_map(|o| match &o.message {
                NetMessage::Delta(delta) => Some(delta),
                _ => None,
            })
            .collect();
        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].header.base_tick, Tick::new(1));
        let outcome = client.apply(deltas[0]);
        assert!(!outcome.applied);
        assert_eq!(outcome.ack, Some(Tick::new(3)));
        assert!(!outcome.request_snapshot);
        assert_eq!(client.stats().missing_base, 1);

        // The repeated ack reaches the host -> baseline moves to 3 -> next delta has base 3.
        assert!(host.ack_client(peer1(), Tick::new(3)));
        moved[0].state.position[0] = 12.0;
        let out = host.replicate(Tick::new(9), &moved);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(delta.header.base_tick, Tick::new(3));
        let outcome = client.apply(delta);
        assert!(outcome.applied);
        assert_eq!(client.tick(), Tick::new(9));
        assert!((client.object(0x1_0000).unwrap().position[0] - 12.0).abs() <= 0.01);
    }

    #[test]
    fn resync_request_and_baseline_eviction_send_full_snapshots() {
        let config = ReplicationConfig::default().with_history(2);
        let mut host = HostReplication::new(config);
        let mut client = ClientReplication::new();
        host.client_joined(peer1());
        let objects = vec![object(1, 0.0, 100.0)];
        apply_all(&mut client, &host.replicate(Tick::new(1), &objects));
        host.ack_client(peer1(), Tick::new(1));

        // A delta with no replica at all (fresh client state) asks for a full snapshot.
        let mut fresh = ClientReplication::new();
        let mut moved = objects.clone();
        moved[0].state.position[0] = 3.0;
        let out = host.replicate(Tick::new(3), &moved);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert!(!delta.is_full());
        let outcome = fresh.apply(delta);
        assert!(outcome.request_snapshot);
        // Request again is rate limited until a full snapshot is applied.
        assert!(!fresh.apply(delta).request_snapshot);
        assert_eq!(fresh.stats().snapshot_requests, 1);

        // The host remembers the SnapshotRequest and answers with a full snapshot (base 0).
        assert!(host.request_full(peer1()));
        let out = host.replicate(Tick::new(6), &moved);
        let NetMessage::Delta(full) = &out[0].message else {
            panic!("expected delta");
        };
        assert!(full.is_full());
        assert_eq!(full.spawns.len(), 1);
        let outcome = fresh.apply(full);
        assert!(outcome.applied && outcome.full);
        assert_eq!(fresh.tick(), Tick::new(6));
        assert_eq!(fresh.len(), 1);
        assert!(host.ack_client(peer1(), Tick::new(6)));

        // Baseline snapshot eviction: the ring keeps 2 snapshots, so a client that does not
        // ack for a while loses its acknowledged baseline and gets a full snapshot again.
        let out = host.replicate(Tick::new(9), &moved);
        assert!(out.is_empty(), "unchanged world after ack sends nothing");
        moved[0].state.position[0] = 7.0;
        let out = host.replicate(Tick::new(12), &moved);
        assert_eq!(out.len(), 1);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert!(
            delta.is_full(),
            "evicted acknowledged baseline must produce a full snapshot"
        );
        assert_eq!(delta.spawns.len(), 1);
    }

    #[test]
    fn interest_set_culls_spawns_despawns_with_hysteresis() {
        let config = ReplicationConfig::default().with_interest(100.0, 20.0);
        let mut host = HostReplication::new(config);
        let mut client = ClientReplication::new();
        host.client_joined(peer1());
        assert!(host.set_client_viewer(peer1(), [0.0, 0.0, 0.0]));

        // Object at 90 m is inside (radius 100), object at 130 m is outside.
        let mut objects = vec![object(1, 90.0, 100.0), object(2, 130.0, 100.0)];
        let out = host.replicate(Tick::new(1), &objects);
        let NetMessage::Delta(full) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(full.spawns.len(), 1);
        assert_eq!(full.spawns[0].object_id, 0x1_0000);
        apply_all(&mut client, &out);
        host.ack_client(peer1(), Tick::new(1));
        assert_eq!(client.len(), 1);

        // Move inside the hysteresis band (115 m <= 120): stays, and with only a position change
        // a regular delta is sent instead of despawn+spawn.
        objects[0].state.position[0] = 115.0;
        let out = host.replicate(Tick::new(3), &objects);
        assert_eq!(out.len(), 1);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert!(delta.despawns.is_empty() && delta.spawns.is_empty());
        assert_eq!(delta.objects.len(), 1);
        apply_all(&mut client, &out);
        host.ack_client(peer1(), Tick::new(3));

        // Beyond radius + hysteresis (125 m > 120): despawn.
        objects[0].state.position[0] = 125.0;
        let out = host.replicate(Tick::new(6), &objects);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(delta.despawns, vec![0x1_0000]);
        assert!(delta.objects.is_empty());
        apply_all(&mut client, &out);
        host.ack_client(peer1(), Tick::new(6));
        assert!(client.is_empty());

        // Back within the enter radius (95 m <= 100): spawn again with full state.
        objects[0].state.position[0] = 95.0;
        let out = host.replicate(Tick::new(9), &objects);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(delta.spawns.len(), 1);
        assert_eq!(delta.spawns[0].object_id, 0x1_0000);
        apply_all(&mut client, &out);
        assert_eq!(client.len(), 1);
        assert!((client.object(0x1_0000).unwrap().position[0] - 95.0).abs() <= 0.01);
    }

    #[test]
    fn interest_sector_filter_is_optional_per_client() {
        let config = ReplicationConfig::default()
            .with_interest(1000.0, 0.0)
            .with_sectors(true);
        let mut host = HostReplication::new(config);
        let mut client = ClientReplication::new();
        host.client_joined(peer1());
        let mut in_sector = object(1, 10.0, 100.0);
        in_sector.sector = Some(2);
        let mut outside = object(2, 10.0, 100.0);
        outside.sector = Some(5);
        let mut sectorless = object(3, 10.0, 100.0);
        sectorless.sector = None;
        let objects = vec![in_sector, outside, sectorless];

        // Client sees sectors [2] -> sector 2 object and sectorless (conservative) enter.
        assert!(host.set_client_visible_sectors(peer1(), Some(vec![2])));
        let out = host.replicate(Tick::new(1), &objects);
        let NetMessage::Delta(full) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(full.spawns.len(), 2);
        apply_all(&mut client, &out);
        host.ack_client(peer1(), Tick::new(1));

        // Sector 2 closes -> its object despawns; sectorless stays.
        assert!(host.set_client_visible_sectors(peer1(), Some(vec![5])));
        let out = host.replicate(Tick::new(3), &objects);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(delta.despawns, vec![0x1_0000]);
        assert_eq!(delta.spawns.len(), 1);
        assert_eq!(delta.spawns[0].object_id, 0x1_0001);
        assert_eq!(delta.spawns[0].kind, KIND_NPC);
        apply_all(&mut client, &out);
        assert_eq!(client.len(), 2);
        assert!(client.object(0x1_0000).is_none());
        assert!(client.object(0x1_0001).is_some());
        assert!(client.object(0x1_0002).is_some());
    }

    #[test]
    fn interest_off_by_default_ignores_visible_sectors() {
        let config = ReplicationConfig::default().with_interest(1000.0, 0.0);
        assert!(!config.interest.use_sectors);
        let mut host = HostReplication::new(config);
        host.client_joined(peer1());
        assert!(host.set_client_visible_sectors(peer1(), Some(Vec::new())));
        let mut object = object(1, 10.0, 100.0);
        object.sector = Some(7);
        let out = host.replicate(Tick::new(1), &[object]);
        let NetMessage::Delta(full) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(full.spawns.len(), 1);
    }

    #[test]
    fn quantization_errors_are_bounded_and_wire_roundtrip_is_bit_exact() {
        let raw = ReplicatedObject {
            key: 1,
            kind: KIND_NPC,
            state: ObjectState {
                position: [12.345_678, -3.25, 40.987_65],
                yaw: 1.234_5,
                pitch: -0.432_1,
                velocity: [1.5, 0.25, -3.25],
                anim_clip: 7,
                anim_phase: 0.371_23,
                hp: 123.47,
                flags: 0x00AB_CDEF,
            },
            sector: None,
        };
        let mut host = HostReplication::new(ReplicationConfig::default());
        host.client_joined(peer1());
        let out = host.replicate(Tick::new(1), &[raw]);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        // Encode -> decode -> re-encode is bit-exact at wire precision.
        let envelope = out[0].message.encode_envelope();
        let decoded = NetMessage::decode_envelope(&envelope).unwrap();
        assert_eq!(decoded.encode_envelope(), envelope);
        let NetMessage::Delta(decoded_delta) = decoded else {
            panic!("expected delta");
        };

        let mut client = ClientReplication::new();
        let outcome = client.apply(&decoded_delta);
        assert!(outcome.applied);
        let back = client.object(0x1_0000).unwrap();
        for (a, b) in back.position.iter().zip(raw.state.position.iter()) {
            assert!((a - b).abs() <= gwe_net::POS_MAX_ERROR_METERS + 1e-6);
        }
        assert!((back.yaw - raw.state.yaw).abs() <= gwe_net::ANGLE_MAX_ERROR_RADIANS + 1e-6);
        assert!((back.pitch - raw.state.pitch).abs() <= gwe_net::ANGLE_MAX_ERROR_RADIANS + 1e-6);
        assert_eq!(back.velocity, raw.state.velocity);
        assert_eq!(back.anim_clip, raw.state.anim_clip);
        assert!((back.anim_phase - raw.state.anim_phase).abs() <= 1.0 / 65_535.0 + 1e-6);
        assert!((back.hp - raw.state.hp).abs() <= 0.05 + 1e-4);
        assert_eq!(back.flags, raw.state.flags);
    }

    #[test]
    fn host_ids_are_host_authoritative_and_despawn_on_removal() {
        let mut host = HostReplication::new(ReplicationConfig::default());
        let mut client = ClientReplication::new();
        host.client_joined(peer1());
        let objects = vec![object(30, 1.0, 100.0), object(10, 2.0, 100.0)];
        let out = host.replicate(Tick::new(1), &objects);
        let NetMessage::Delta(full) = &out[0].message else {
            panic!("expected delta");
        };
        // Sorted by key ascending: key 10 -> 0x1_0000, key 30 -> 0x1_0001.
        assert_eq!(full.spawns.len(), 2);
        assert_eq!(full.spawns[0].object_id, 0x1_0000);
        assert_eq!(full.spawns[1].object_id, 0x1_0001);
        apply_all(&mut client, &out);
        host.ack_client(peer1(), Tick::new(1));
        assert_eq!(client.len(), 2);

        // Removing key 10 despawns only its object and never reuses its id.
        let out = host.replicate(Tick::new(3), &[object(30, 1.0, 100.0)]);
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(delta.despawns, vec![0x1_0000]);
        apply_all(&mut client, &out);
        assert_eq!(client.object_ids().collect::<Vec<_>>(), vec![0x1_0001]);
        host.ack_client(peer1(), Tick::new(3));

        // A new key gets the next fresh dynamic id (0x1_0002), independent of the removed one.
        let out = host.replicate(
            Tick::new(6),
            &[object(30, 1.0, 100.0), object(5, 3.0, 100.0)],
        );
        let NetMessage::Delta(delta) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(delta.spawns.len(), 1);
        assert_eq!(delta.spawns[0].object_id, 0x1_0002);
        apply_all(&mut client, &out);
        assert_eq!(client.object_ids().collect::<Vec<_>>(), vec![0x1_0001, 0x1_0002]);
    }

    #[test]
    fn sim_objects_are_deterministic_and_cover_200_agents() {
        // `objects_from_sim` without loading a level: verify the mapping through a tiny synthetic
        // WorldSim is covered by the headless integration; here check the pure helpers.
        let list = network_objects(200);
        assert_eq!(list.len(), 200);
        assert!(list.windows(2).all(|w| w[0].key < w[1].key));
        let mut host = HostReplication::new(ReplicationConfig::default());
        host.client_joined(peer1());
        let out = host.replicate(Tick::new(1), &list);
        let NetMessage::Delta(full) = &out[0].message else {
            panic!("expected delta");
        };
        assert_eq!(full.spawns.len(), 200);
        let ids: Vec<u32> = full.spawns.iter().map(|s| s.object_id).collect();
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(ids[0], 0x1_0000);
        assert_eq!(*ids.last().unwrap(), 0x1_0000 + 199);
    }

    // ---- loopback integration over the real UDP transport -------------------------------

    fn loopback_addr(host: &NetSession) -> String {
        host.local_addr()
            .expect("host local address")
            .replace("0.0.0.0", "127.0.0.1")
    }

    fn pump_until(
        host: &mut NetSession,
        clients: &mut [&mut NetSession],
        mut done: impl FnMut(&NetSession, &[&mut NetSession]) -> bool,
    ) -> bool {
        for _ in 0..5000 {
            host.poll();
            for client in clients.iter_mut() {
                client.poll();
            }
            if done(host, clients) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    }

    #[test]
    fn loopback_two_clients_200_npcs_bandwidth_and_cpu() {
        let identity = identity();
        let config = ReplicationConfig::default()
            .with_snapshot_hz(20)
            .with_interest(500.0, 25.0);
        let mut host = NetSession::host_with_replication(0, 4, "Host", identity.clone(), config)
            .expect("host");
        let addr = loopback_addr(&host);
        let mut client_a = NetSession::client(&addr, "ClientA", identity.clone()).expect("client a");
        let mut client_b = NetSession::client(&addr, "ClientB", identity).expect("client b");
        let joined = pump_until(&mut host, &mut [&mut client_a, &mut client_b], |host, clients| {
            host.joined_count() == 2 && clients.iter().all(|c| c.is_connected())
        });
        assert!(joined, "two loopback clients must join");

        // Per-client viewers: both at the origin, all 200 NPCs within the 500 m radius.
        let peer_a = client_a.assigned_peer().expect("client a peer");
        let peer_b = client_b.assigned_peer().expect("client b peer");
        host.set_client_viewer(peer_a, [0.0, 0.0, 0.0]);
        host.set_client_viewer(peer_b, [0.0, 0.0, 0.0]);

        let mut objects = network_objects(200);
        let before = host.transport.stats();
        let peer_a_before = host.transport.peer_stats(peer_a).expect("peer a stats");
        let peer_b_before = host.transport.peer_stats(peer_b).expect("peer b stats");
        let started = Instant::now();
        let mut host_cpu = Duration::ZERO;
        let mut publishes = 0u32;
        let mut tick = 0u64;
        // ~1.5 s of wall-clock: 30 publishes at 50 ms (20 Hz), 3 sim ticks of 60 Hz per publish.
        for step in 0..30u32 {
            // Advance 3 sim ticks: every object moves at 1.5 m/s along +x.
            for _ in 0..3 {
                tick += 1;
                for object in objects.iter_mut() {
                    object.state.position[0] += 1.5 / 60.0;
                }
            }
            host.poll();
            let t = Instant::now();
            host.replicate_tick(Tick::new(tick), &objects);
            host_cpu += t.elapsed();
            publishes += 1;
            host.poll();
            client_a.poll();
            client_b.poll();
            // Keep pacing roughly real-time (50 ms per publish); the first publish is the full
            // snapshot and is immediately available.
            let target = started + Duration::from_millis(50 * u64::from(step + 1));
            let now = Instant::now();
            if target > now {
                std::thread::sleep(target - now);
            }
            // Drain the loopback receive queues.
            for _ in 0..4 {
                host.poll();
                client_a.poll();
                client_b.poll();
            }
        }
        let elapsed = started.elapsed().as_secs_f64();
        let after = host.transport.stats();
        let peer_a_after = host.transport.peer_stats(peer_a).expect("peer a stats");
        let peer_b_after = host.transport.peer_stats(peer_b).expect("peer b stats");

        // Both clients converged to the full 200-object state.
        assert_eq!(client_a.replicated_count(), 200, "client A objects");
        assert_eq!(client_b.replicated_count(), 200, "client B objects");
        let host_state = objects.iter().map(|o| o.state).collect::<Vec<_>>();
        for client in [&client_a, &client_b] {
            for (index, expected) in host_state.iter().enumerate() {
                let object_id = 0x1_0000 + index as u32;
                let replicated = client.replicated_object(object_id).expect("replicated object");
                assert!(
                    (replicated.position[0] - expected.position[0]).abs()
                        <= gwe_net::POS_MAX_ERROR_METERS + 0.01,
                    "object {index} position diverged: {} vs {}",
                    replicated.position[0],
                    expected.position[0]
                );
            }
        }

        let wire_bytes_a = peer_a_after.bytes_sent - peer_a_before.bytes_sent;
        let wire_bytes_b = peer_b_after.bytes_sent - peer_b_before.bytes_sent;
        let packets_a = peer_a_after.packets_sent - peer_a_before.packets_sent;
        let packets_b = peer_b_after.packets_sent - peer_b_before.packets_sent;
        let bytes_per_sec_a = wire_bytes_a as f64 / elapsed;
        let bytes_per_sec_b = wire_bytes_b as f64 / elapsed;
        let cpu_per_publish_us = host_cpu.as_secs_f64() * 1e6 / f64::from(publishes);
        let cpu_per_sim_tick_us = cpu_per_publish_us / 3.0;
        let host_stats = host.host_replication_stats();
        println!(
            "net replication benchmark (200 NPCs, {} publishes at 20 Hz over {:.2} s): \
             host wire {:.1} KB/s per client (A {} bytes / {} datagrams, B {} bytes / {} datagrams), \
             total transport tx {} bytes, \
             host replicate CPU {:.1} us/publish ({:.1} us per 60 Hz sim tick), \
             snapshots sent {} (full {}, deltas {}), spawn records {}, changed records {}",
            publishes,
            elapsed,
            bytes_per_sec_a / 1024.0,
            wire_bytes_a,
            packets_a,
            wire_bytes_b,
            packets_b,
            after.bytes_sent - before.bytes_sent,
            cpu_per_publish_us,
            cpu_per_sim_tick_us,
            host_stats.snapshots_sent,
            host_stats.full_snapshots_sent,
            host_stats.deltas_sent,
            host_stats.spawns_sent,
            host_stats.objects_sent
        );
        assert!(
            bytes_per_sec_a < 200.0 * 1024.0 && bytes_per_sec_b < 200.0 * 1024.0,
            "bandwidth out of sanity bound: A {bytes_per_sec_a:.0} B/s, B {bytes_per_sec_b:.0} B/s"
        );
        assert_eq!(host_stats.full_snapshots_sent, 2, "one full snapshot per client");
        assert!(host_stats.deltas_sent > 20, "deltas must stream at 20 Hz");

        client_a.shutdown();
        client_b.shutdown();
        host.shutdown();
    }

    #[test]
    fn loopback_resync_after_client_join_mid_stream() {
        let identity = identity();
        let config = ReplicationConfig::default().with_interest(500.0, 25.0);
        let mut host = NetSession::host_with_replication(0, 2, "Host", identity.clone(), config)
            .expect("host");
        let addr = loopback_addr(&host);
        let mut objects = network_objects(16);
        // Host keeps ticking without clients: nothing is tracked/sent.
        for tick in 1..=5u64 {
            host.replicate_tick(Tick::new(tick), &objects);
            objects[0].state.position[0] += 0.5;
        }
        assert_eq!(host.host_replication_stats().snapshots_sent, 0);

        let mut client = NetSession::client(&addr, "Late", identity.clone()).expect("client");
        let joined = pump_until(&mut host, &mut [&mut client], |host, clients| {
            host.joined_count() == 1 && clients[0].is_connected()
        });
        assert!(joined);
        assert_eq!(client.replicated_count(), 0);
        let peer = client.assigned_peer().unwrap();
        host.set_client_viewer(peer, [0.0, 0.0, 0.0]);

        // The first publish after join is a full snapshot with host-assigned ids.
        host.replicate_tick(Tick::new(6), &objects);
        let full = pump_until(&mut host, &mut [&mut client], |_, clients| {
            clients[0].replicated_count() == objects.len()
        });
        assert!(full, "late client must receive the full snapshot");
        for index in 0..objects.len() {
            let id = 0x1_0000 + index as u32;
            let state = client.replicated_object(id).expect("object");
            assert!((state.position[0] - objects[index].state.position[0]).abs() <= 0.01);
        }
        client.shutdown();
        host.shutdown();
    }
}
