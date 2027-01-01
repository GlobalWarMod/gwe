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
//!     client's outstanding unacknowledged updates leave the history;
//!   * **delta** (`header.base_tick == client.acked_tick`): `despawns` (left interest / removed),
//!     `spawns` (entered interest / new objects) and `objects` field-mask records whose mask is
//!     computed by [`diff_mask`] at the wire precision of the codec (so unchanged objects and
//!     sub-quantum noise are never sent).
//!   Each delta is computed against the client's **acknowledged** baseline snapshot, not against
//!   the previous sent packet: a lost packet is simply covered by the next delta (cumulative),
//!   a reordered or duplicated packet is ignored by the client's tick check, and a lost ack is
//!   recovered by the client repeating `SnapshotAck` (see below). Idle peers receive nothing.
//!   Outstanding updates that reverted to baseline trigger a small empty delta as an ACK probe.
//! * **Client** ([`ClientReplication`]): owns a [`DeltaReplica`] and the object kinds. Full
//!   snapshots replace the replica. A delta merges onto its parent or a newer sibling
//!   if its absolute records cover the entire write set since the named parent.
//!   Replies with `SnapshotAck { tick }` after every applied snapshot; when a delta does not fit
//!   its replica tick it acknowledges the replica tick again (server rebases), or sends
//!   `SnapshotRequest` (reliable) when it has no usable baseline.
//! * **Interest set** ([`gwe_net::InterestSet`]): per client, radius + hysteresis around the
//!   client viewer position ([`HostReplication::set_client_viewer`]) with an optional sector
//!   filter ([`HostReplication::set_client_visible_sectors`] + [`ReplicatedObject::sector`],
//!   for custom world partitions only). Application and dedicated servers use the authoritative
//!   map and distance, independently of camera views and portal culling. Objects outside the set are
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

mod config;
mod policy;
mod replica;
mod replicate;
mod state;

#[cfg(test)]
mod tests;

pub(super) use config::{npc_key, npc_slot, FLAG_DOWNED, FLAG_GROUNDED, FLAG_SWIMMING};
pub use config::{
    objects_from_sim, ReplicatedObject, ReplicationConfig, ASSEMBLY_TIMEOUT_MS,
    DEFAULT_COALESCE_RESEND, DEFAULT_FAR_EPSILON_M, DEFAULT_FAR_RATE_DIVISOR,
    DEFAULT_IDLE_RATE_DIVISOR, DEFAULT_MAX_ACTIVE_BUILD_BYTES, DEFAULT_MAX_PAYLOAD_BYTES,
    DEFAULT_NEAR_FRACTION, DEFAULT_RECENT_SNAPSHOTS, DEFAULT_SEND_BUDGET_KBPS,
    DEFAULT_SNAPSHOT_HISTORY, DEFAULT_SNAPSHOT_HZ, FLAG_ALIVE, FLAG_MOVING, FLAG_TEAM_SHIFT,
    KIND_ITEM, KIND_NPC, MAX_HOST_RETRY_WINDOW_SNAPSHOTS, MAX_SEND_ATTEMPTS,
    MAX_SNAPSHOT_REQUEST_RETRY_MS, MAX_SNAPSHOT_REQUESTS, SENT_HISTORY,
    SNAPSHOT_REQUEST_REPLY_TIMEOUT_MS, SNAPSHOT_REQUEST_RESULT_TIMEOUT_MS,
    SNAPSHOT_REQUEST_RETRY_MS,
};
pub use policy::{
    ClientTrafficStats, Outgoing, RefusalKind, RequestFeedback, SendFeedback, SendOutcome,
    SendPriority,
};
pub use replica::{
    ClientApplyOutcome, ClientReplication, ClientReplicationStats, EventDisposition,
};
pub use state::{HostReplication, HostReplicationStats, InterestTier};
