use std::time::Duration;

use gwe_net::{InterestConfig, ObjectState};
use gwe_sim::sim::WorldSim;

/// Default snapshot broadcast rate of the host, in Hz.
pub const DEFAULT_SNAPSHOT_HZ: u32 = 20;
/// Number of published snapshots kept in the host ring for client baselines/acks.
pub const DEFAULT_SNAPSHOT_HISTORY: usize = 64;
/// Maximum number of unacknowledged sent snapshots remembered per client.
pub const SENT_HISTORY: usize = 32;
/// Default per-client outbound budget in KiB/s (`0` = unlimited; wave 23B).
pub const DEFAULT_SEND_BUDGET_KBPS: f32 = 52.0;
/// Default fraction of the interest radius that counts as the "near" tier.
pub const DEFAULT_NEAR_FRACTION: f32 = 0.5;
/// Default send-rate divisor for far moving/changed entities (1/2 cadence).
pub const DEFAULT_FAR_RATE_DIVISOR: u32 = 2;
/// Default send-rate divisor for far idle/static entities (1/4 cadence).
pub const DEFAULT_IDLE_RATE_DIVISOR: u32 = 4;
/// Default number of snapshots an object counts as "recently changed".
pub const DEFAULT_RECENT_SNAPSHOTS: u32 = 20;
/// Default minimum far-entity movement before a position-only delta is sent (metres).
pub const DEFAULT_FAR_EPSILON_M: f32 = 0.02;
/// Default number of snapshots an identical unacknowledged delta is coalesced before retry.
pub const DEFAULT_COALESCE_RESEND: u32 = 4;
/// Default transport payload limit used to split full snapshots (plan 53 N2):
/// `32 * 1170 = 37 440` bytes, the default `gwe-net-udp` fragmented message limit.
pub const DEFAULT_MAX_PAYLOAD_BYTES: usize = 37_440;
/// Consecutive refused sends of the same unconfirmed content before retries are suspended
/// (plan 53 N1: no infinite retry loop of one oversized/unacceptable message).
pub const MAX_SEND_ATTEMPTS: u32 = 8;
/// Client-side lifetime of an incomplete split full-snapshot assembly, in milliseconds
/// (plan 53 N2): expired assemblies are discarded and a fresh full snapshot is requested.
pub const ASSEMBLY_TIMEOUT_MS: u64 = 5_000;
/// Default cap of the immutable full-snapshot parts kept in active builds across all
/// clients (plan 69 R1: bounded memory for in-progress full publications).
pub const DEFAULT_MAX_ACTIVE_BUILD_BYTES: usize = 8 * 1024 * 1024;
/// Base delay before a client retries a refused/unanswered `SnapshotRequest`, in
/// milliseconds (plan 69 R3: deferred retry with a bounded backoff timer).
pub const SNAPSHOT_REQUEST_RETRY_MS: u64 = 100;
/// Upper bound of the `SnapshotRequest` retry backoff, in milliseconds.
pub const MAX_SNAPSHOT_REQUEST_RETRY_MS: u64 = 1_600;
/// How long the client waits for the transport result of an emitted `SnapshotRequest`
/// before treating the attempt as failed (fallback for callers that do not report back).
pub const SNAPSHOT_REQUEST_RESULT_TIMEOUT_MS: u64 = 1_000;
/// How long an accepted `SnapshotRequest` may wait for the full snapshot before the
/// deferred retry timer schedules another attempt.
pub const SNAPSHOT_REQUEST_REPLY_TIMEOUT_MS: u64 = 2_000;
/// Upper bound of `SnapshotRequest` attempts per resync episode (plan 69 R3).
pub const MAX_SNAPSHOT_REQUESTS: u32 = 8;
/// Upper bound of the host retry backoff window, in publish steps (plan 69 R3).
pub const MAX_HOST_RETRY_WINDOW_SNAPSHOTS: u64 = 64;

/// Entity kind of a simulation NPC ([`objects_from_sim`]).
pub const KIND_NPC: u16 = 1;
/// Replicated object flags: object is alive (`agent_alive`).
pub const FLAG_ALIVE: u32 = 1 << 0;
/// Replicated object flags: object is moving (speed > 0.05 m/s).
pub const FLAG_MOVING: u32 = 1 << 1;
/// NPC has controller support at the current simulation tick.
pub const FLAG_GROUNDED: u32 = 1 << 2;
/// NPC is currently swimming.
pub const FLAG_SWIMMING: u32 = 1 << 3;
/// Living NPC is incapacitated.
pub const FLAG_DOWNED: u32 = 1 << 4;
/// Shift of the team/group bits inside [`ObjectState::flags`].
pub const FLAG_TEAM_SHIFT: u32 = 8;
/// Entity kind of a replicated world item (wave 22C; `key = ITEM_KEY_BASE + spawn_id`).
pub const KIND_ITEM: u16 = 2;

/// Tuning of the replication layer (per [`NetSession`](super::NetSession)).
///
/// Wave 23B adds the traffic policy: per-client bandwidth budget, distance tiers
/// (near = full cadence, far = 1/`far_rate_divisor`, far idle = 1/`idle_rate_divisor`),
/// far position epsilon, recently-changed tracking and stale-delta coalescing. All defaults
/// are protocol-v4 compatible and can be overridden per host (dedicated `[server]` keys).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplicationConfig {
    /// Host snapshot broadcast rate in Hz (`0`/`1` = every wall-clock check, default 20).
    pub snapshot_hz: u32,
    /// Number of published snapshots kept for client baselines (default 64 ≈ 3.2 s at 20 Hz).
    pub history: usize,
    /// Per-client interest set radius, hysteresis and optional sector filter.
    pub interest: InterestConfig,
    /// Per-client outbound snapshot budget in KiB/s (`0` = unlimited, default 52).
    ///
    /// Applied per snapshot as `send_budget_kbps * 1024 / snapshot_hz` bytes (envelope and
    /// header included). Full snapshots (join/resync) are a one-time burst and bypass it.
    pub send_budget_kbps: f32,
    /// Fraction of `interest.radius` that counts as "near" (0..=1, default 0.5).
    /// Near entities are sent every snapshot with `High` priority.
    pub near_fraction: f32,
    /// Far moving/changed entity cadence divisor (default 2 → every second snapshot).
    pub far_rate_divisor: u32,
    /// Far idle/static entity cadence divisor (default 4 → every fourth snapshot).
    pub idle_rate_divisor: u32,
    /// Number of snapshots an object counts as "recently changed" (default 20).
    pub recent_snapshots: u32,
    /// Position-only changes below this distance are not sent for far entities (metres,
    /// default 0.02; accumulates against the baseline until exceeded).
    pub far_position_epsilon_m: f32,
    /// An identical unacknowledged delta is coalesced for this many snapshots before it is
    /// retried (default 4; 200 ms at 20 Hz).
    pub coalesce_resend_snapshots: u32,
    /// Transport payload limit in bytes for one encoded envelope (default 37 440 =
    /// `32 * 1170`, the default `gwe-net-udp` message limit). Full snapshots whose encoded
    /// envelope exceeds it are split into [`SnapshotPart`](gwe_net::SnapshotPart) messages
    /// (plan 53 N2).
    pub max_payload_bytes: usize,
    /// Cap of immutable full-snapshot parts held in active per-client builds summed over
    /// all clients (`0` = unlimited, default 8 MiB; plan 69 R1).
    pub max_active_build_bytes: usize,
}

impl Default for ReplicationConfig {
    fn default() -> Self {
        Self {
            snapshot_hz: DEFAULT_SNAPSHOT_HZ,
            history: DEFAULT_SNAPSHOT_HISTORY,
            interest: InterestConfig::default(),
            send_budget_kbps: DEFAULT_SEND_BUDGET_KBPS,
            near_fraction: DEFAULT_NEAR_FRACTION,
            far_rate_divisor: DEFAULT_FAR_RATE_DIVISOR,
            idle_rate_divisor: DEFAULT_IDLE_RATE_DIVISOR,
            recent_snapshots: DEFAULT_RECENT_SNAPSHOTS,
            far_position_epsilon_m: DEFAULT_FAR_EPSILON_M,
            coalesce_resend_snapshots: DEFAULT_COALESCE_RESEND,
            max_payload_bytes: DEFAULT_MAX_PAYLOAD_BYTES,
            max_active_build_bytes: DEFAULT_MAX_ACTIVE_BUILD_BYTES,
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

    /// Sets the per-client outbound budget in KiB/s (`<= 0` / non-finite = unlimited).
    pub fn with_send_budget_kbps(mut self, kbps: f32) -> Self {
        self.send_budget_kbps = if kbps.is_finite() && kbps > 0.0 { kbps } else { 0.0 };
        self
    }

    /// Sets the fraction of the interest radius that counts as the near tier (`0..=1`).
    pub fn with_near_fraction(mut self, fraction: f32) -> Self {
        self.near_fraction = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            DEFAULT_NEAR_FRACTION
        };
        self
    }

    /// Sets the far / far-idle cadence divisors (each clamped to `>= 1`).
    pub fn with_rate_divisors(mut self, far: u32, idle: u32) -> Self {
        self.far_rate_divisor = far.max(1);
        self.idle_rate_divisor = idle.max(1);
        self
    }

    /// Sets how many snapshots an object counts as recently changed (`>= 1`).
    pub fn with_recent_snapshots(mut self, snapshots: u32) -> Self {
        self.recent_snapshots = snapshots.max(1);
        self
    }

    /// Sets the far position-only epsilon in metres (`<= 0` disables the skip).
    pub fn with_far_epsilon(mut self, meters: f32) -> Self {
        self.far_position_epsilon_m = if meters.is_finite() && meters > 0.0 { meters } else { 0.0 };
        self
    }

    /// Sets how many snapshots an identical unacknowledged delta is coalesced (`>= 1`).
    pub fn with_coalesce_resend(mut self, snapshots: u32) -> Self {
        self.coalesce_resend_snapshots = snapshots.max(1);
        self
    }

    /// Sets the transport payload limit in bytes used to split full snapshots (`>= 1`).
    pub fn with_max_payload_bytes(mut self, bytes: usize) -> Self {
        self.max_payload_bytes = bytes.max(1);
        self
    }

    /// Sets the cap of active full-snapshot build bytes summed over all clients (`0` =
    /// unlimited).
    pub fn with_max_active_build_bytes(mut self, bytes: usize) -> Self {
        self.max_active_build_bytes = bytes;
        self
    }

    /// Wall-clock interval between host snapshots.
    pub fn snapshot_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.snapshot_hz.max(1) as f64)
    }

    /// Per-snapshot byte budget (`usize::MAX` when unlimited).
    pub fn snapshot_budget_bytes(&self) -> usize {
        if !self.send_budget_kbps.is_finite() || self.send_budget_kbps <= 0.0 {
            return usize::MAX;
        }
        let bytes = f64::from(self.send_budget_kbps) * 1024.0 / f64::from(self.snapshot_hz.max(1));
        if !bytes.is_finite() || bytes < 0.0 {
            return 0;
        }
        bytes.floor().min(usize::MAX as f64) as usize
    }

    /// Near-tier radius in metres (`interest.radius * near_fraction`).
    pub fn near_radius(&self) -> f32 {
        self.interest.radius.max(0.0) * self.near_fraction.clamp(0.0, 1.0)
    }
}

/// One replicated world object seen by the host.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplicatedObject {
    /// Host-local stable key (for [`objects_from_sim`] the agent identity); new keys are registered
    /// in ascending key order so dynamic [`gwe_core::ObjectId`] assignment is deterministic.
    pub key: u64,
    /// Entity kind passed to clients in the spawn record ([`KIND_NPC`], player, item, ...).
    pub kind: u16,
    /// Replicated state.
    pub state: ObjectState,
    /// Optional sector (`SectorGraph::sector_at`), used by the sector interest filter.
    pub sector: Option<u32>,
}

// First lives keep the legacy numeric key. Later lives use a separate
// domain above all ITEM_KEY_BASE + u32 spawn IDs. Only ObjectId goes over
// the wire, so replacing a life becomes a normal despawn + spawn delta.
const NEW_LIFE: u64 = 1 << 63;
const SLOT_BITS: u32 = 20;
const _: () = assert!(gwe_sim::sim::MAX_SIM_AGENTS <= gwe_net::MAX_NPC_SLOTS as usize);
const _: () = assert!(gwe_net::MAX_NPC_SLOTS <= 1 << SLOT_BITS);

pub(crate) fn npc_key((id, generation): (u32, u32)) -> u64 {
    if generation == 1 {
        u64::from(id)
    } else {
        NEW_LIFE | (u64::from(generation) << SLOT_BITS) | u64::from(id)
    }
}

pub(crate) fn npc_slot(key: u64) -> Option<usize> {
    let slot = (key & ((1 << SLOT_BITS) - 1)) as u32;
    let generation = if key & NEW_LIFE == 0 { 1 } else { (key >> SLOT_BITS) as u32 };
    (generation != 0 && (slot as usize) < gwe_sim::sim::MAX_SIM_AGENTS
        && key == npc_key((slot, generation))).then_some(slot as usize)
}

/// Builds the replicated object list of the simulation world ([`WorldSim`]): one
/// [`KIND_NPC`] object per agent (`key` includes the spawn generation), position/velocity from ECS components,
/// hp/alive/team from the combat state, yaw from the simulation, animation clip from
/// the horizontal speed (`0` idle, `1` walk, `2` run) and a position-derived phase.
///
/// Keys are unique. The host sorts them for deterministic ID allocation.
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
        let yaw = sanitize_coord(sim.agent_yaw(index).unwrap_or_default());
        let (id, generation) = sim.agent_identity(index).expect("present slot");
        let cover = sim.agent_cover_pose(index).map(|pose| {
            use gwe_configs::cover_profiles::CoverProfile;
            let profile = match pose.profile {
                CoverProfile::LowWall => 0,
                CoverProfile::LowBlock => 1,
                CoverProfile::CornerLeft => 2,
                CoverProfile::CornerRight => 3,
                CoverProfile::TreeLeft => 4,
                CoverProfile::TreeRight => 5,
            };
            gwe_net::NpcCover {
                profile,
                yaw: pose.yaw,
                since_tick: pose.since_tick,
            }
        });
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
        if sim.character_supported(index) {
            flags |= FLAG_GROUNDED;
        }
        if sim.npc_swimming(index) {
            flags |= FLAG_SWIMMING;
        }
        if sim.agent_downed(index) {
            flags |= FLAG_DOWNED;
        }
        out.push(ReplicatedObject {
            key: npc_key((id, generation)),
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
                npc: Some(gwe_net::NpcPresentation {
                    slot: id,
                    generation,
                    motion_epoch: sim.agent_motion_epoch(index).unwrap_or_default(),
                    weapon: sim
                        .npc_weapon_section(index)
                        .map_or(0, |section| super::super::fnv1a64(section.as_bytes())),
                    cover,
                    last_shot_tick: sim.agent_last_shot_tick(index),
                    reload_window: sim.agent_reload_window(index),
                    ammo: if sim.combat_enabled() { sim.agent_ammo(index) } else { 0 },
                    aiming: sim.agent_combat_target(index).is_some(),
                    air_since_tick: sim.agent_air_since_tick(index),
                    death_tick: sim.agent_death_tick(index),
                }),
            },
            sector: None,
        });
    }
    out
}

pub(super) fn sanitize_coord(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}
