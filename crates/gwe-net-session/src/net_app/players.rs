//! Players over the network (wave 22B, D27): authoritative per-peer `PlayerController`
//! simulation on the host, client-side input prediction with reconciliation and remote player
//! interpolation/extrapolation.
//!
//! # Authority
//!
//! * **Host / server** ([`ServerPlayers`]): one [`PlayerSystem`] (`ControllerMode::Full` KCC over
//!   `level.cform`) per client peer, plus the host player state supplied by the app
//!   ([`ServerPlayers::set_host_state`]). Each peer gets a pending command queue; the client
//!   sends up to [`gwe_net::MAX_INPUT_COMMANDS`] (32) unacknowledged [`InputCommand`]s per
//!   `InputPacket` (redundancy against loss). The server dedupes by `seq`, keeps a bounded queue
//!   ([`MAX_INPUT_QUEUE`]) and consumes **one command per 60 Hz tick**; a tick with no queued
//!   command leaves the peer frozen so its authoritative state is a pure function of the command
//!   sequence (no phantom steps from timing jitter, no divergence after packet loss).
//!   The resulting [`PlayerState`] list (with `acked_seq`) is broadcast in
//!   `PlayerStatesPacket` at 30 Hz (and immediately on join/leave).
//! * **Client** ([`ClientPredictor`]): generates one `InputCommand` per local fixed 60 Hz step
//!   (`seq` monotonic, yaw/pitch sampled with the step), applies it locally at once (prediction)
//!   and keeps it in a pending list (also the redundancy source). Incoming authoritative states
//!   for the local peer acknowledge `acked_seq`: pending commands `<= acked_seq` are removed and
//!   the predicted position at that sequence is compared with the authoritative position:
//!
//!   | horizontal error | reaction |
//!   |---|---|
//!   | `<= `[`PREDICT_IGNORE_M`] (5 cm) | ignored — the predicted state is kept (wire position quantization is ≤ 3.9 mm) |
//!   | `(`[`PREDICT_IGNORE_M`]`, `[`PREDICT_SNAP_M`]` (1.5 m)`]` | smooth correction: the residual is nudged into the capsule at ≤ [`CORRECTION_MAX_SPEED`] m/s with exponential decay (`~0.3 s`), local input keeps running |
//!   | `> `[`PREDICT_SNAP_M`] (or vertical `> `[`PREDICT_SNAP_HALF_M`]`) | snap: restore the authoritative state and replay the unacknowledged pending commands |
//!
//!   Without a connection (or before the first authoritative state) the predictor is idle and
//!   the offline [`PlayerSystem`] path runs unchanged.
//! * **Remote players** ([`RemotePlayers`]): per peer a short state buffer (3 samples); sampling
//!   at `now - `[`INTERP_DELAY_MS`] (100 ms) interpolates between the two bracketing samples and
//!   extrapolates from the newest sample for at most [`MAX_EXTRAPOLATION_MS`] (250 ms) when
//!   packets are lost. Each `PlayerStatesPacket` is the complete player list, so peers appearing
//!   in it spawn (`spawned`) and peers missing from a newer packet despawn (`despawned`).

use std::collections::{BTreeMap, VecDeque};

use glam::Vec3;
use gwe_net::{
    dequantize_angle_u16, dequantize_axis, quantize_angle_u16, quantize_axis, InputCommand,
    InputPacket, PeerId, PlayerState, PlayerStatesPacket, Tick, MAX_INPUT_COMMANDS,
};
use gwe_physics::{CharacterMoveRequest, PhysicsWorld};
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_render::ViewFocus;

use crate::player::{
    clamp_pitch, wrap_angle, PlayerConfig, PlayerInput, PlayerSystem, SpawnReserve,
    DEFAULT_RUN_SPEED, EDGE_GRACE_SECS,
};
use crate::player_clock::{FixedClock, FIXED_DT};
use crate::water_field::WaterField;

/// Fixed simulation step of the server player tick (60 Hz, same as the client / game).
pub const PLAYER_DT: f32 = FIXED_DT;
/// Maximum queued unapplied commands per server peer (older ones are dropped when full).
pub const MAX_INPUT_QUEUE: usize = 64;
/// Plan 66 I2: useful lifetime of a queued input command in server ticks. When the
/// front of a peer's queue is older than this the whole backlog's movement axes
/// collapse into the newest command (latest axis state, one-shot actions carried).
pub const INPUT_TTL_TICKS: u64 = 10;
/// Plan 66 I2: consecutive ticks a server peer keeps moving with its last held axes
/// while no queued command is available (short delivery gap) before falling back to
/// neutral input. Physics (gravity, friction, landing) always keeps running.
pub const INPUT_HOLD_TICKS: u32 = 3;
/// Plan 66 I3: maximum display-only reconciliation offset kept on the camera (m).
pub const DISPLAY_OFFSET_MAX_M: f32 = 1.5;
/// Maximum retained unacknowledged commands in the client predictor.
pub const MAX_PENDING_COMMANDS: usize = 256;
/// Client input re-send interval while commands stay unacknowledged (ms).
pub const INPUT_RESEND_MS: u64 = 50;
/// Reconciliation threshold below which prediction errors are ignored (m).
pub const PREDICT_IGNORE_M: f32 = 0.05;
/// Reconciliation threshold above which the client snaps to the authoritative state (m).
pub const PREDICT_SNAP_M: f32 = 1.5;
/// Vertical snap threshold (m): falling through a floor / launch mismatches snap sooner.
pub const PREDICT_SNAP_HALF_M: f32 = 0.6;
/// Exponential decay rate of the smooth reconciliation residual (1/s).
pub const CORRECTION_RATE: f32 = 8.0;
/// Maximum speed of the smooth reconciliation nudge (m/s).
pub const CORRECTION_MAX_SPEED: f32 = 4.0;
/// Interpolation delay of remote players behind the local clock (ms).
pub const INTERP_DELAY_MS: f32 = 100.0;
/// Maximum extrapolation beyond the newest remote sample (ms).
pub const MAX_EXTRAPOLATION_MS: f32 = 250.0;
/// Maximum extrapolated speed used for remote players (m/s).
pub const EXTRAP_MAX_SPEED: f32 = 12.0;
/// Number of remote state samples kept per player peer.
pub const REMOTE_SAMPLES: usize = 8;
/// `PlayerState::flags` bit: the player is alive.
pub const PLAYER_FLAG_ALIVE: u32 = 1 << 0;
/// `PlayerState::flags` bit: the capsule is grounded.
pub const PLAYER_FLAG_GROUNDED: u32 = 1 << 1;

pub(super) fn collision_pose(state: &PlayerState, config: &PlayerConfig) -> Option<(u32, gwe_physics::Vec3)> {
    (state.flags & PLAYER_FLAG_ALIVE != 0).then(|| {
        let mut center = gwe_physics::Vec3::from_array(state.position);
        center.y += config.capsule_center_offset();
        (u32::from(state.peer.raw()), center)
    })
}

pub(super) fn sync_collision_poses(
    world: &mut RapierPhysicsWorld,
    config: &PlayerConfig,
    poses: &[(u32, gwe_physics::Vec3)],
) -> Result<(), String> {
    world.sync_network_character_proxies(poses, config.capsule_half_height, config.capsule_radius)
        .map_err(|error| error.to_string())
}

const GAIT_PHASE_SCALE: f64 = 65_536.0;
const GAIT_COUNTER_CYCLES: f64 = 65_536.0;

fn encode_gait_phase(cycles: f64) -> u32 {
    // Keep the all-ones value available for snapshots without an authoritative phase.
    ((cycles.rem_euclid(GAIT_COUNTER_CYCLES) * GAIT_PHASE_SCALE) as u32)
        .min(u32::MAX - 1)
}

fn phase_from_units(units: f64) -> f32 {
    ((units / GAIT_PHASE_SCALE).rem_euclid(1.0) as f32).rem_euclid(1.0)
}

/// Plan 66 C2: wrapping-aware ordering of 32-bit input sequence numbers.
///
/// The client numbers its commands continuously across a session resume and skips `0`
/// at the wrap (`u32::MAX -> 1`), so a plain `<` comparison rejects every command after
/// `u32::MAX`. A sequence is newer than `last` when the wrapping difference lies in the
/// upper half-space (`1..=0x7FFF_FFFF`).
pub fn seq_after(seq: u32, last: u32) -> bool {
    let diff = seq.wrapping_sub(last);
    diff != 0 && diff < 0x8000_0000
}

/// Plan 66 C2: `seq` is the same as `last` or older (`!seq_after`).
pub fn seq_at_or_before(seq: u32, last: u32) -> bool {
    !seq_after(seq, last)
}

/// Next sequence number after `last` (`0` is never used; wraps `u32::MAX -> 1`).
pub fn seq_next(last: u32) -> u32 {
    last.wrapping_add(1).max(1)
}

// ---------------------------------------------------------------------------------------------
// Conversion helpers
// ---------------------------------------------------------------------------------------------

// Game-defined button bits. Both fit in the first varint byte. Held is
// continuous like an axis, release is an edge like the existing jump press.
const JUMP_HELD: u32 = 1 << 5;
const JUMP_RELEASE: u32 = 1 << 6;

/// Converts a wire [`InputCommand`] into the controller [`PlayerInput`] (axes clamped to
/// `-1..=1`, `NaN` to `0`).
pub fn input_from_command(command: &InputCommand) -> PlayerInput {
    let clamp = |v: f32| if v.is_nan() { 0.0 } else { v.clamp(-1.0, 1.0) };
    PlayerInput {
        forward: clamp(command.axes[0]),
        strafe: clamp(command.axes[1]),
        run: command.run,
        sprint: command.sprint,
        jump: command.jump,
        // Existing senders provide only a press, held for that tick.
        jump_held: command.buttons & JUMP_HELD != 0
            || (command.jump && command.buttons & JUMP_RELEASE == 0),
        jump_release: command.buttons & JUMP_RELEASE != 0,
    }
}

    /// Builds a wire [`InputCommand`] from the local input and look angles. Axes and angles are
    /// quantized to the exact wire precision so the local prediction applies the same values the
    /// server decodes from the packet.
    pub fn command_from_input(
        input: &PlayerInput,
        yaw: f32,
        pitch: f32,
        seq: u32,
        tick: Tick,
    ) -> InputCommand {
        let axis = |value: f32| {
            let value = if value.is_nan() { 0.0 } else { value.clamp(-1.0, 1.0) };
            dequantize_axis(quantize_axis(value))
        };
        InputCommand {
            tick,
            seq,
            axes: [axis(input.forward), axis(input.strafe)],
            yaw: dequantize_angle_u16(quantize_angle_u16(yaw)),
            pitch: dequantize_angle_u16(quantize_angle_u16(pitch)),
            buttons: u32::from(input.jump_held) * JUMP_HELD
                | u32::from(input.jump_release) * JUMP_RELEASE,
            jump: input.jump,
            run: input.run,
            sprint: input.sprint,
        }
        .sanitized()
    }

/// Extracts the authoritative [`PlayerState`] of a [`PlayerSystem`] + its physics world.
pub fn state_from_player(
    peer: PeerId,
    acked_seq: u32,
    system: &PlayerSystem,
    world: &RapierPhysicsWorld,
) -> PlayerState {
    state_from_player_opt(peer, acked_seq, system, Some(world))
}

/// Like [`state_from_player`] but works without a physics world handle (vertical velocity falls
/// back to the controller velocity; used for a standalone host player).
pub fn state_from_player_opt(
    peer: PeerId,
    acked_seq: u32,
    system: &PlayerSystem,
    world: Option<&RapierPhysicsWorld>,
) -> PlayerState {
    let player = &system.controller.player;
    let feet = player.position;
    let vertical = world
        .and_then(|world| world.character_state(system.character))
        .map(|state| state.vertical_velocity)
        .unwrap_or(player.velocity.y);
    let hv = player.horizontal_velocity;
    let mut flags = 0u32;
    if player.grounded {
        flags |= PLAYER_FLAG_GROUNDED;
    }
    flags |= PLAYER_FLAG_ALIVE;
    PlayerState {
        gait_phase: Some(encode_gait_phase(system.controller.gait_cycles_at(1.0))),
        peer,
        acked_seq,
        position: [feet.x, feet.y, feet.z],
        velocity: [hv.x, vertical, hv.z],
        yaw: player.yaw,
        pitch: player.pitch,
        grounded: player.grounded,
        flags,
    }
    .sanitized()
}

// ---------------------------------------------------------------------------------------------
// Server-side per-peer player simulation
// ---------------------------------------------------------------------------------------------

/// One server-side peer: its controller, pending command queue and applied seq.
struct ServerPeer {
    system: PlayerSystem,
    collision_active: bool,
    dead: bool,
    queue: VecDeque<InputCommand>,
    /// Server tick each queued command was accepted at (plan 66 I2 command age).
    queue_ticks: VecDeque<u64>,
    last_accepted_seq: Option<u32>,
    last_applied_seq: u32,
    last_state: PlayerState,
    commands_applied: u64,
    /// Last applied held input (plan 66 I2 short gap continuation).
    held_input: PlayerInput,
    held_yaw: f32,
    held_pitch: f32,
    /// Consecutive ticks stepped without a queued command (gap hold counter).
    gap_ticks: u32,
    /// One-shot actions carried from dropped / coalesced commands (never lost,
    /// applied at most once, then cleared).
    carry_jump: bool,
    carry_buttons: u32,
    /// Last command sequence dropped (overflow or TTL collapse; reported in
    /// stats / accessor; v5 `PlayerState.acked_seq` stays the applied boundary).
    last_dropped_seq: Option<u32>,
}

/// Server player simulation counters (diagnostics / tests).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ServerPlayerStats {
    /// Input commands received in packets (before dedup).
    pub inputs_received: u64,
    /// Commands accepted into a peer queue.
    pub inputs_accepted: u64,
    /// Duplicate / stale commands dropped by seq.
    pub inputs_stale: u64,
    /// Commands dropped because the peer queue was full (overflow).
    pub inputs_dropped: u64,
    /// Plan 66 I2: queued commands collapsed into a newer one (TTL / backlog
    /// coalescing; their movement axes were superseded by the latest state).
    pub inputs_coalesced: u64,
    /// Plan 66 I2: server ticks stepped without a command (gap continuation).
    pub gap_steps: u64,
    /// Plan 66 I2: one-shot actions (jump / buttons) carried across a drop or
    /// coalesce and applied at most once.
    pub actions_carried: u64,
    /// Plan 66 I2: last applied command sequence (any peer).
    pub last_applied_seq: u32,
    /// Plan 66 I2: last dropped / coalesced command sequence (any peer, 0 = none).
    pub last_dropped_seq: u32,
    /// Commands consumed and applied (one per 60 Hz tick).
    pub inputs_applied: u64,
    /// Server player ticks executed.
    pub ticks: u64,
    /// Total CPU time spent stepping peer controllers (accumulated seconds).
    pub step_seconds: f64,
    /// Worst single tick step time (seconds).
    pub worst_tick_seconds: f64,
}

impl ServerPlayerStats {
    /// Average CPU time of one server player tick (microseconds).
    pub fn avg_tick_us(&self) -> f64 {
        if self.ticks == 0 {
            0.0
        } else {
            self.step_seconds * 1e6 / self.ticks as f64
        }
    }
}

/// Plan 66 C2: the server-side input-stream boundary of one peer at a session resume.
///
/// The accepted boundary (last accepted command, applied ones plus the queue) cannot be
/// derived from the applied ACK alone, so the host reports the fate of the unapplied
/// queue together with both numbers: a resume discards the commands accepted for the
/// broken connection, which makes the accepted boundary equal the applied one the client
/// receives in its authoritative `PlayerState.acked_seq`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InputBoundary {
    /// Last command sequence applied to the authoritative player (`PlayerState.acked_seq`).
    pub applied_seq: u32,
    /// Last command sequence accepted before the resume (`applied_seq + queue`, including
    /// commands dropped earlier when the queue was full).
    pub accepted_seq: u32,
    /// Accepted-but-unapplied commands discarded with the broken connection.
    pub dropped_queued: usize,
}

/// Authoritative host-side player simulation (see the [module docs](self)).
pub struct ServerPlayers {
    world: RapierPhysicsWorld,
    foliage: gwe_assets_xray::FoliageField,
    water: WaterField,
    config: PlayerConfig,
    focus: ViewFocus,
    peers: BTreeMap<PeerId, ServerPeer>,
    requests: Vec<CharacterMoveRequest>,
    prepared: Vec<(PeerId, Option<u32>, Result<crate::player::PreparedMove, String>)>,
    host_state: Option<PlayerState>,
    pub(super) host_character: Option<gwe_physics::CharacterId>,
    pub(super) host_shot_damage: f32,
    tick: u64,
    stats: ServerPlayerStats,
    /// Spawn slots reserved by the live peers (plan 55/C6): a capsule created
    /// in the shared world is only visible to the physics queries after the
    /// next world step, so the server keeps its own authoritative reservation
    /// table to give two peers joining in the same tick different slots.
    spawn_reserve: SpawnReserve,
}

impl ServerPlayers {
    /// Set the arrival search center before registering the new peers.
    pub fn set_travel_focus(&mut self, position: [f32;3]) {
        self.focus.center = glam::Vec3::from(position);
        self.focus.radius = 3.0;
    }

    /// Loads the level physics (`level.cform`) under `root` and creates the empty peer set.
    pub fn load(
        root: &str,
        level: &str,
        config: PlayerConfig,
        focus: ViewFocus,
        water: WaterField,
    ) -> Result<Self, String> {
        let (world, foliage) =
            crate::player::load_level_physics_with_foliage(root, level, &config)?;
        Ok(Self::from_world(world, config, focus, foliage, water))
    }

    /// Wraps an existing physics world (tests use a flat synthetic floor world).
    pub fn from_world(
        world: RapierPhysicsWorld,
        config: PlayerConfig,
        focus: ViewFocus,
        foliage: gwe_assets_xray::FoliageField,
        water: WaterField,
    ) -> Self {
        Self {
            world,
            foliage,
            water,
            config,
            focus,
            peers: BTreeMap::new(),
            requests: Vec::new(),
            prepared: Vec::new(),
            host_state: None,
            host_character: None,
            host_shot_damage: 0.,
            tick: 0,
            stats: ServerPlayerStats::default(),
            spawn_reserve: SpawnReserve::new(),
        }
    }

    /// Number of simulated client peers (host player is not counted).
    pub fn peer_count(&self) -> usize {
        self.peers.len()
    }

    /// `true` when `peer` has a simulated controller.
    pub fn has_peer(&self, peer: PeerId) -> bool {
        self.peers.contains_key(&peer)
    }

    /// Current server tick (60 Hz player ticks executed).
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Effective player tuning.
    pub fn config(&self) -> &PlayerConfig {
        &self.config
    }

    /// Direct read access to the physics world (tests / diagnostics).
    pub fn world(&self) -> &RapierPhysicsWorld {
        &self.world
    }

    pub fn world_mut(&mut self) -> &mut RapierPhysicsWorld {
        &mut self.world
    }

    /// Adds a connected client peer: spawns its `PlayerSystem` in the shared level world at the
    /// level focus and registers the initial state (`acked_seq = 0`).
    pub fn add_peer(&mut self, peer: PeerId) -> Result<(), String> {
        if peer == PeerId::NONE {
            return Err("cannot simulate the NONE peer".to_owned());
        }
        if self.peers.contains_key(&peer) {
            return Ok(());
        }
        let system = PlayerSystem::new_shared_reserved(
            &mut self.world,
            self.config,
            self.focus,
            self.foliage.clone(),
            self.water.clone(),
            &mut self.spawn_reserve,
            u64::from(peer.raw()),
        )?;
        let state = state_from_player(peer, 0, &system, &self.world);
        self.world.publish_character_collision(system.character, true);
        self.peers.insert(
            peer,
            ServerPeer {
                system,
                collision_active: true,
                dead: false,
                queue: VecDeque::new(),
                queue_ticks: VecDeque::new(),
                last_accepted_seq: None,
                last_applied_seq: 0,
                last_state: state,
                commands_applied: 0,
                held_input: PlayerInput::default(),
                held_yaw: state.yaw,
                held_pitch: state.pitch,
                gap_ticks: INPUT_HOLD_TICKS,
                carry_jump: false,
                carry_buttons: 0,
                last_dropped_seq: None,
            },
        );
        Ok(())
    }

    /// Removes a left client peer; its controller is dropped from the player simulation and
    /// its capsule is explicitly released from the shared physics world.
    ///
    /// Dropping a `PlayerSystem` does not own the world's character (plan 55 S1), so the
    /// character must be removed here on final removal (leave, rejected peer, reconnect grace
    /// expiry, dropped restore peer). Reconnect via [`Self::move_peer`] keeps the peer entry
    /// and therefore its character/capsule. The release is idempotent: a character that is
    /// already gone only logs a debug message.
    pub fn remove_peer(&mut self, peer: PeerId) -> bool {
        let Some(entry) = self.peers.remove(&peer) else {
            return false;
        };
        // Release the reserved spawn slot (plan 55/C6) so a peer joining after
        // this leave can take the freed slot again.
        self.spawn_reserve.release(u64::from(peer.raw()));
        if let Err(error) = self.world.remove_character(entry.system.character) {
            log::debug!(
                "net: peer {} capsule already released from the shared world: {error}",
                peer.raw()
            );
        }
        true
    }

    /// Wave 23C: re-keys a simulated peer to a new peer id, keeping its controller, input
    /// sequence watermark and authoritative state (session resume). Returns `true` when `old`
    /// existed (or, for `old == new`, is present); a collision with an existing `new` peer
    /// leaves both untouched and returns `false`.
    ///
    /// Plan 69 I2: the transport id changes owner, so the moved peer enters the
    /// "control disabled" state ([`clear_control`]): no queued command, held axes, carried
    /// action or hold window of the previous connection survives the change.
    pub fn move_peer(&mut self, old: PeerId, new: PeerId) -> bool {
        if old == new {
            return self.peers.contains_key(&old);
        }
        if self.peers.contains_key(&new) {
            return false;
        }
        let Some(mut entry) = self.peers.remove(&old) else {
            return false;
        };
        entry.last_state.peer = new;
        let _ = clear_control(&mut entry);
        self.spawn_reserve
            .rename(u64::from(old.raw()), u64::from(new.raw()));
        self.peers.insert(new, entry);
        true
    }

    /// Sets (or clears) the host player's authoritative state (the host runs its own local
    /// `PlayerSystem`; the server publishes its state alongside the client peers).
    pub fn set_host_state(&mut self, state: Option<PlayerState>) {
        self.host_state = state.map(|state| {
            let mut state = state.sanitized();
            state.peer = PeerId::SERVER;
            state
        });
        let pose = self.host_state.as_ref().and_then(|state| collision_pose(state, &self.config));
        if let Err(error) = sync_collision_poses(&mut self.world, &self.config, pose.as_slice()) {
            log::warn!("net: could not publish host collision: {error}");
        }
    }

    /// Enqueues input commands of `packet` for `peer`: stale/duplicate `seq` values are dropped,
    /// the queue is bounded by [`MAX_INPUT_QUEUE`]. Plan 66 I2: when the queue is full the oldest
    /// unapplied command is coalesced/dropped, its one-shot actions (jump / buttons) are carried
    /// to the next applied step and the dropped sequence is reported
    /// ([`ServerPlayers::last_dropped_seq`] / [`ServerPlayerStats::last_dropped_seq`]; v5
    /// `PlayerState.acked_seq` stays the applied boundary). Returns the number of newly accepted
    /// commands.
    pub fn handle_input(&mut self, peer: PeerId, packet: &InputPacket) -> usize {
        let Some(peer_state) = self.peers.get_mut(&peer) else {
            return 0;
        };
        if peer_state.dead {
            return 0;
        }
        let accepted_tick = self.tick;
        let mut accepted = 0usize;
        for raw in &packet.commands {
            let command = raw.sanitized();
            self.stats.inputs_received += 1;
            if let Some(last) = peer_state.last_accepted_seq {
                if !seq_after(command.seq, last) {
                    self.stats.inputs_stale += 1;
                    continue;
                }
            }
            if peer_state.queue.len() >= MAX_INPUT_QUEUE {
                if let Some(dropped) = peer_state.queue.pop_front() {
                    peer_state.queue_ticks.pop_front();
                    if dropped.jump {
                        peer_state.carry_jump = true;
                    }
                    if dropped.buttons & !JUMP_HELD != 0 {
                        peer_state.carry_buttons |= dropped.buttons & !JUMP_HELD;
                    }
                    if is_action_command(&dropped) {
                        self.stats.actions_carried += 1;
                    }
                    peer_state.last_dropped_seq = Some(dropped.seq);
                    self.stats.last_dropped_seq = dropped.seq;
                    self.stats.inputs_dropped += 1;
                }
            }
            peer_state.last_accepted_seq = Some(command.seq);
            peer_state.queue.push_back(command);
            peer_state.queue_ticks.push_back(accepted_tick);
            accepted += 1;
            self.stats.inputs_accepted += 1;
        }
        accepted
    }

    /// Advances the server player simulation by one 60 Hz tick (plan 66 I2): every peer with a
    /// queued command consumes at most one command; a backlog whose front is older than
    /// [`INPUT_TTL_TICKS`] collapses its movement axes into the newest command (latest axis
    /// state, one-shot actions carried, dropped sequence reported); a peer without a queued
    /// command keeps stepping physics with briefly held then neutral input (no freeze in the
    /// air; no extra distance beyond the held-input window).
    pub fn step(&mut self) {
        self.step_with_batch(self.peers.len() >= 4);
    }

    pub(super) fn set_peer_dead(&mut self, peer: PeerId) {
        if let Some(entry) = self.peers.get_mut(&peer) {
            if !entry.dead {
                entry.dead = true;
                entry.last_state.flags &= !PLAYER_FLAG_ALIVE;
                let _ = clear_control(entry);
                self.world.publish_character_collision(entry.system.character, false);
                entry.collision_active = false;
            }
        }
    }

    pub(super) fn set_peer_collision(&mut self, peer: PeerId, active: bool) {
        if let Some(entry) = self.peers.get_mut(&peer) {
            let active = active && !entry.dead;
            entry.collision_active = active;
            self.world.publish_character_collision(entry.system.character, active);
        }
    }

    // Nearby players have to see earlier movement in this tick. Peers far
    // enough apart can still use the common immutable query state in a batch.
    fn peers_can_meet_this_tick(&self) -> bool {
        let reach = 2.0 * (self.config.capsule_radius + 0.1
            + self.config.walk_speed.max(self.config.run_speed).max(self.config.sprint_speed)
                * PLAYER_DT * 2.0);
        self.peers.iter().any(|(&peer, entry)| {
            if !entry.collision_active {
                return false;
            }
            let p = entry.system.controller.player.position;
            self.peers.range((std::ops::Bound::Excluded(peer), std::ops::Bound::Unbounded))
                .any(|(_, other)| {
                    let delta = p - other.system.controller.player.position;
                    other.collision_active && delta.x * delta.x + delta.z * delta.z <= reach * reach
                })
        })
    }

    fn step_with_batch(&mut self, batch: bool) {
        let started = std::time::Instant::now();
        let batch = batch && !self.peers_can_meet_this_tick();
        let Self { world, config, peers, stats, requests, prepared, .. } = self;
        for state in peers.values() {
            world.publish_character_collision(state.system.character, state.collision_active);
        }
        // Consume commands in order, then commit each result in the same order.
        let prepare = gwe_profiler::zone!("net/players/prepare");
        requests.clear();
        for (&peer, state) in peers.iter_mut() {
            if state.dead {
                continue;
            }
            let Some((input, seq)) = next_peer_input(state, self.tick, config, stats) else {
                continue;
            };
            if !batch {
                let result = state.system.apply_single(&input, PLAYER_DT, Some(world), false);
                record_peer_step(state, peer, seq, result.map(|_| ()), world, stats);
                if state.collision_active {
                    world.publish_character_collision(state.system.character, true);
                }
                continue;
            }
            let plan = state.system.prepare_server_move(&input, PLAYER_DT, world).and_then(|plan| {
                let v = plan.hv;
                if !v.is_finite() {
                    return Err("invalid player velocity".to_owned());
                }
                requests.push(CharacterMoveRequest::new(
                    state.system.character, gwe_physics::Vec3::new(v.x, v.y, v.z),
                ));
                Ok(plan)
            });
            prepared.push((peer, seq, plan));
        }
        drop(prepare);
        if !prepared.is_empty() {
            let solve = gwe_profiler::zone!("net/players/solve");
            let mut rows = world.move_characters_batch(requests, PLAYER_DT).map(Vec::into_iter);
            drop(solve);
            let _finish = gwe_profiler::zone!("net/players/commit");
            for (peer, seq, plan) in prepared.drain(..) {
                let state = peers.get_mut(&peer).expect("player set is fixed during the solve");
                let result = plan.and_then(|plan| {
                    let row = rows.as_mut().map_err(|e| e.to_string())?
                        .next().expect("one outcome per movement request");
                    debug_assert_eq!(row.character, state.system.character);
                    state.system.finish_server_move(plan, row, world)
                });
                record_peer_step(state, peer, seq, result, world, stats);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.stats.ticks += 1;
        let elapsed = started.elapsed().as_secs_f64();
        self.stats.step_seconds += elapsed;
        if elapsed > self.stats.worst_tick_seconds {
            self.stats.worst_tick_seconds = elapsed;
        }
    }

    /// Plan 69 I2: the explicit "control disabled" transition of a simulated peer.
    ///
    /// Applied when a peer leaves into the reconnect reserve, when the session is loaded and
    /// when its transport id changes owner (see [`ServerPlayers::resume_input_stream`],
    /// [`ServerPlayers::move_peer`] and [`ServerPlayers::restore_state`]). Movement axes,
    /// buttons, carried one-shot actions, the pending queue and the short hold window are
    /// cleared, so the simulation keeps stepping physics only (gravity, friction, landing,
    /// collision) and stays neutral until fresh input arrives. The last applied sequence
    /// number stays the boundary: the accepted boundary moves back onto it
    /// (`PlayerState.acked_seq`), so replays of the discarded commands are stale and the
    /// client continues its numbering after the acknowledged boundary. Returns the boundaries
    /// and the number of discarded queued commands; `None` for an unknown peer.
    pub fn disable_control(&mut self, peer: PeerId) -> Option<InputBoundary> {
        let entry = self.peers.get_mut(&peer)?;
        Some(clear_control(entry))
    }

    /// Plan 66 C2: prepares the input stream of `peer` for a resumed connection.
    ///
    /// Commands accepted for the previous connection but not applied yet are discarded
    /// (their sender is gone and the client will resynchronise from the authoritative
    /// state), which moves the accepted boundary back onto the applied boundary
    /// (`PlayerState.acked_seq`). Plan 69 I2: the resume is the same "control disabled"
    /// transition as [`ServerPlayers::disable_control`], so the returned peer stays neutral
    /// (no held axes, no hold window, no carried action) until fresh input arrives. Returns
    /// both boundaries and the number of dropped queued commands; `None` for an unknown peer.
    pub fn resume_input_stream(&mut self, peer: PeerId) -> Option<InputBoundary> {
        self.disable_control(peer)
    }

    /// Last input sequence accepted for `peer` (`None` before the first command).
    pub fn accepted_seq(&self, peer: PeerId) -> Option<u32> {
        self.peers.get(&peer).and_then(|entry| entry.last_accepted_seq)
    }

    /// Runs `ticks` server player ticks (tests: deterministic stepping without wall clock).
    pub fn step_n(&mut self, ticks: u32) {
        for _ in 0..ticks {
            self.step();
        }
    }

    /// Authoritative state of `peer` (client or `PeerId::SERVER` host state).
    pub fn state_of(&self, peer: PeerId) -> Option<PlayerState> {
        if peer == PeerId::SERVER {
            return self.host_state;
        }
        self.peers.get(&peer).map(|peer_state| peer_state.last_state)
    }

    pub(super) fn trace_aimed_shot(
        &self,
        shooter: PlayerState,
        yaw: f32,
        pitch: f32,
        sim_world: &RapierPhysicsWorld,
        range: f32,
    ) -> Option<(super::shot_audio::ConfirmedShot, Option<PeerId>)> {
        let own = self.peers.get(&shooter.peer)?.system.character;
        let origin = Vec3::from_array(shooter.position) + Vec3::Y * self.config.eye_height;
        let direction = crate::player::look_dir(shooter.yaw, shooter.pitch);
        let requested = crate::player::look_dir(yaw, pitch);
        const MIN_AIM_DOT: f32 = 0.985;
        if direction.dot(requested) < MIN_AIM_DOT {
            return None;
        }
        let p = |v: Vec3| gwe_physics::Vec3::new(v.x, v.y, v.z);
        let player_hit = self.world.cast_ray_excluding(p(origin), p(direction), range, None, Some(own));
        let mirror = sim_world.network_character_for_owner(u32::from(shooter.peer.raw()));
        let sim_hit = sim_world.cast_ray_excluding(p(origin), p(direction), range, None, mirror);
        let player_first = player_hit.hit && (!sim_hit.hit || player_hit.distance < sim_hit.distance);
        let distance = if player_first {
            player_hit.distance
        } else if sim_hit.hit {
            sim_hit.distance
        } else {
            range
        };
        let victim = if player_first {
            player_hit.character.and_then(|id| {
                if self.world.network_character_owner(id) == Some(u32::from(PeerId::SERVER.raw())) {
                    return Some(PeerId::SERVER);
                }
                self.peers.iter()
                    .find(|(_, peer)| peer.collision_active && !peer.dead && peer.system.character == id)
                    .map(|(&peer, _)| peer)
            })
        } else if sim_hit.hit {
            sim_hit.character.and_then(|id| {
                if self.host_character == Some(id) {
                    return Some(PeerId::SERVER);
                }
                // The mirrored player can be closer than the same capsule in the
                // authoritative world. Only match the same first-hit peer.
                let owner = sim_world.network_character_owner(id)?;
                let peer = PeerId::new(u16::try_from(owner).ok()?);
                self.peers.get(&peer).filter(|p| p.collision_active && !p.dead
                    && player_hit.character == Some(p.system.character)).map(|_| peer)
            })
        } else {
            None
        };
        Some((super::shot_audio::ConfirmedShot { flight: None,
            source: shooter.peer,
            contact: victim,
            from: origin.to_array(),
            to: (origin + direction * distance).to_array(),
        }, victim))
    }

    pub(super) fn prop_aim(&self, peer: PeerId) -> Option<([f32; 3], [f32; 3])> {
        let controller = &self.peers.get(&peer)?.system.controller;
        let direction = crate::player::look_dir(controller.player.yaw, controller.player.pitch);
        Some((controller.eye().to_array(), direction.to_array()))
    }

    /// Wave 22C: overrides the published authoritative state of `peer` (tests and synthetic
    /// servers driving a custom world; `position` is feet position).
    pub fn set_peer_state(&mut self, peer: PeerId, state: PlayerState) {
        if let Some(entry) = self.peers.get_mut(&peer) {
            let mut state = state.sanitized();
            state.peer = peer;
            entry.last_state = state;
        }
    }

    /// Full authoritative player list, ascending by peer id (host first when present).
    pub fn player_states(&self) -> Vec<PlayerState> {
        let mut out = Vec::with_capacity(self.peers.len() + 1);
        if let Some(host) = self.host_state {
            out.push(host);
        }
        for peer_state in self.peers.values() {
            out.push(peer_state.last_state);
        }
        out
    }

    /// A complete `PlayerStatesPacket` for the current [`ServerPlayers::tick`].
    pub fn packet(&self) -> PlayerStatesPacket {
        PlayerStatesPacket::new(Tick::new(self.tick), self.player_states())
    }

    /// Commands currently queued (unapplied) for `peer`.
    pub fn queued_commands(&self, peer: PeerId) -> usize {
        self.peers.get(&peer).map_or(0, |p| p.queue.len())
    }

    /// Last input sequence applied for `peer`.
    pub fn acked_seq(&self, peer: PeerId) -> u32 {
        self.peers.get(&peer).map_or(0, |p| p.last_applied_seq)
    }

    /// Plan 66 I2: last command sequence dropped / coalesced for `peer` (queue overflow or
    /// TTL collapse), if any. The applied boundary visible to the client stays in
    /// `PlayerState.acked_seq`; v5 carries no separate field for the dropped sequence.
    pub fn last_dropped_seq(&self, peer: PeerId) -> Option<u32> {
        self.peers.get(&peer).and_then(|p| p.last_dropped_seq)
    }

    /// Server player simulation counters.
    pub fn stats(&self) -> ServerPlayerStats {
        self.stats
    }

    /// Wave 44E: serializable state of the server-side player simulation (server saves).
    pub fn save_state(&self) -> super::server_save::SavedPlayers {
        super::server_save::SavedPlayers {
            tick: self.tick,
            host: self.host_state,
            peers: self
                .peers
                .iter()
                .map(|(&peer, entry)| super::server_save::SavedPeer {
                    peer,
                    state: entry.last_state,
                    last_accepted_seq: entry.last_accepted_seq,
                    last_applied_seq: entry.last_applied_seq,
                    commands_applied: entry.commands_applied,
                    queue: entry.queue.iter().copied().collect(),
                })
                .collect(),
        }
    }

    /// Wave 44E: restores a saved player simulation state (validated first): the previous
    /// peer controllers are dropped (their physics characters removed), every saved peer gets
    /// a fresh controller restored to its saved authoritative state with its pending input
    /// queue and sequence watermarks, and the player tick counter is restored.
    ///
    /// Plan 55/C6: a saved peer is created directly at its saved capsule centre
    /// ([`PlayerSystem::new_shared_at`]) instead of running the spawn search from the focus and
    /// teleporting afterwards; an overlapping saved pose is reported as an error and the restored
    /// slot is reserved in the shared spawn table.
    pub fn restore_state(
        &mut self,
        saved: &super::server_save::SavedPlayers,
    ) -> Result<(), String> {
        super::server_save::validate_saved_players(saved)?;
        for entry in self.peers.values() {
            let _ = self.world.remove_character(entry.system.character);
        }
        self.peers.clear();
        self.world.clear_network_character_proxies().map_err(|error| error.to_string())?;
        self.spawn_reserve.clear();
        self.host_state = saved.host.map(|state| {
            let mut state = state.sanitized();
            state.peer = PeerId::SERVER;
            state
        });
        let offset = self.config.capsule_center_offset();
        for saved_peer in &saved.peers {
            let state = saved_peer.state;
            let feet = Vec3::new(state.position[0], state.position[1], state.position[2]);
            // Plan 55/C6: a restored peer is placed at its saved capsule centre
            // directly (no spawn search from the focus, so a valid saved pose is
            // never moved); the pose is validated instead and an overlapping
            // capsule is reported as an error.
            let center = gwe_physics::Vec3::new(feet.x, feet.y + offset, feet.z);
            let mut system = PlayerSystem::new_shared_at(
                &mut self.world,
                self.config,
                center,
                self.foliage.clone(),
                self.water.clone(),
            )?;
            self.spawn_reserve
                .reserve(u64::from(saved_peer.peer.raw()), center);
            let horizontal = Vec3::new(state.velocity[0], 0.0, state.velocity[2]);
            system.restore_state(
                feet,
                horizontal,
                state.velocity[1],
                state.grounded,
                state.yaw,
                state.pitch,
                Some(&mut self.world),
            )?;
            let mut last_state = state;
            last_state.peer = saved_peer.peer;
            let mut entry = ServerPeer {
                system,
                collision_active: false,
                dead: false,
                queue: VecDeque::new(),
                queue_ticks: VecDeque::new(),
                last_accepted_seq: saved_peer.last_accepted_seq,
                last_applied_seq: saved_peer.last_applied_seq,
                last_state,
                commands_applied: saved_peer.commands_applied,
                held_input: PlayerInput::default(),
                held_yaw: state.yaw,
                held_pitch: state.pitch,
                gap_ticks: INPUT_HOLD_TICKS,
                carry_jump: false,
                carry_buttons: 0,
                last_dropped_seq: None,
            };
            // Plan 69 I2: loading is the same "control disabled" transition as a leave into
            // the reserve: the saved queue of the connection that was broken at save time and
            // any carried action are dropped, the accepted boundary equals the applied one and
            // the restored peer stays neutral (no held axes, no hold window) until the
            // returning client sends fresh input. Discard legacy commands
            // without assigning a synthetic age from the previous clock.
            let _ = clear_control(&mut entry);
            self.peers.insert(saved_peer.peer, entry);
        }
        self.tick = saved.tick;
        Ok(())
    }
}

/// Plan 69 I2: the single "control disabled" transition of one simulated peer.
///
/// Clears the movement axes and the held orientation input, the buttons, the carried one-shot
/// actions, the pending queue and the short hold window, so the following ticks step physics
/// only (gravity, friction, landing, collision) with neutral input. The last applied sequence
/// number is kept as the boundary: `PlayerState.acked_seq` and the accepted boundary move back
/// onto it, so a replay of a discarded command is rejected as stale and the client continues
/// its numbering after the acknowledged boundary. Returns the boundaries and the number of
/// discarded queued commands.
fn clear_control(state: &mut ServerPeer) -> InputBoundary {
    let applied_seq = state.last_applied_seq;
    let accepted_seq = state.last_accepted_seq.unwrap_or(applied_seq);
    let dropped_queued = state.queue.len();
    state.queue.clear();
    state.queue_ticks.clear();
    state.held_input = PlayerInput::default();
    state.system.controller.reset_jump_hold();
    state.carry_jump = false;
    state.carry_buttons = 0;
    // The hold window is finished: held axes must never resume after a return.
    state.gap_ticks = INPUT_HOLD_TICKS;
    state.last_accepted_seq = if state.last_accepted_seq.is_some() {
        Some(applied_seq)
    } else {
        None
    };
    state.last_state.acked_seq = applied_seq;
    InputBoundary {
        applied_seq,
        accepted_seq,
        dropped_queued,
    }
}

/// Plan 66 I2: collapses a peer's whole backlog into its newest command: the movement axes,
/// orientation and modifiers of the newest command are the latest state of the axis, while
/// one-shot actions (jump / buttons) of every dropped command are OR-ed into it and every
/// dropped sequence is reported. The collapsed command gets a fresh acceptance tick.
fn collapse_queue(state: &mut ServerPeer, now_tick: u64, stats: &mut ServerPlayerStats) {
    let Some(mut newest) = state.queue.pop_back() else {
        return;
    };
    state.queue_ticks.pop_back();
    let mut carry_jump = state.carry_jump | newest.jump;
    let mut carry_buttons = state.carry_buttons | newest.buttons;
    while let Some(old) = state.queue.pop_front() {
        state.queue_ticks.pop_front();
        carry_jump |= old.jump;
        carry_buttons |= old.buttons & !JUMP_HELD;
        if is_action_command(&old) {
            stats.actions_carried += 1;
        }
        state.last_dropped_seq = Some(old.seq);
        stats.last_dropped_seq = old.seq;
        stats.inputs_coalesced += 1;
    }
    newest.jump = carry_jump;
    newest.buttons = carry_buttons;
    state.queue.push_back(newest);
    state.queue_ticks.push_back(now_tick);
    state.carry_jump = false;
    state.carry_buttons = 0;
}

/// Consume at most one command. A gap move has no sequence to acknowledge.
fn next_peer_input(
    state: &mut ServerPeer,
    now_tick: u64,
    config: &PlayerConfig,
    stats: &mut ServerPlayerStats,
) -> Option<(PlayerInput, Option<u32>)> {
    // TTL: a backlog older than INPUT_TTL_TICKS collapses its movement axes into the newest
    // command; one-shot actions are carried and reported.
    if state.queue.len() > 1 {
        if let Some(&front_tick) = state.queue_ticks.front() {
            if now_tick.saturating_sub(front_tick) >= INPUT_TTL_TICKS {
                collapse_queue(state, now_tick, stats);
            }
        }
    }
    if let Some(mut command) = state.queue.pop_front() {
        state.queue_ticks.pop_front();
        if state.carry_jump {
            command.jump = true;
        }
        if state.carry_buttons != 0 {
            command.buttons |= state.carry_buttons;
        }
        state.carry_jump = false;
        state.carry_buttons = 0;
        state.system.controller.player.yaw = command.yaw;
        state.system.controller.player.pitch = clamp_pitch(command.pitch, config.max_pitch);
        let input = input_from_command(&command);
        state.held_input = PlayerInput {
            forward: input.forward,
            strafe: input.strafe,
            run: input.run,
            sprint: input.sprint,
            jump: false,
            jump_held: command.buttons & JUMP_HELD != 0,
            jump_release: false,
        };
        state.held_yaw = command.yaw;
        state.held_pitch = command.pitch;
        state.gap_ticks = 0;
        return Some((input, Some(command.seq)));
    }
    // Gap: no queued command. Keep the physics running (gravity, friction, landing) with
    // the last held axes for a short window, then neutral input. One-shot actions carried
    // from dropped commands are applied once here.
    let horizontal_speed_sq = state
        .system
        .controller
        .player
        .horizontal_velocity
        .length_squared();
    let hold_axes = state.held_input.forward != 0.0
        || state.held_input.strafe != 0.0
        || state.held_input.run
        || state.held_input.sprint;
    let needs_step = (state.gap_ticks < INPUT_HOLD_TICKS && hold_axes)
        || state.held_input.jump_held
        || !state.last_state.grounded
        || horizontal_speed_sq > 1.0e-4
        || state.carry_jump
        || state.carry_buttons != 0;
    if !needs_step {
        return None;
    }
    let mut input = if state.gap_ticks < INPUT_HOLD_TICKS {
        state.held_input
    } else {
        PlayerInput::default()
    };
    // Emit one neutral tick when a hold expires, even for an idle player.
    if state.gap_ticks >= INPUT_HOLD_TICKS {
        state.held_input.jump_held = false;
    }
    input.jump = state.carry_jump;
    input.jump_release = state.carry_buttons & JUMP_RELEASE != 0;
    state.carry_jump = false;
    state.carry_buttons = 0;
    state.system.controller.player.yaw = state.held_yaw;
    state.system.controller.player.pitch = clamp_pitch(state.held_pitch, config.max_pitch);
    state.gap_ticks = state.gap_ticks.saturating_add(1);
    stats.gap_steps += 1;
    Some((input, None))
}

fn record_peer_step(
    state: &mut ServerPeer,
    peer: PeerId,
    seq: Option<u32>,
    result: Result<(), String>,
    world: &RapierPhysicsWorld,
    stats: &mut ServerPlayerStats,
) {
    if let Err(error) = result {
        log::warn!("net: server player step failed for peer {}: {error}", peer.raw());
    } else if let Some(seq) = seq {
        state.last_applied_seq = seq;
        state.commands_applied += 1;
        stats.inputs_applied += 1;
    }
    if seq.is_some() {
        stats.last_applied_seq = state.last_applied_seq;
    }
    state.last_state = state_from_player(peer, state.last_applied_seq, &state.system, world);
}

// ---------------------------------------------------------------------------------------------
// Client-side prediction / reconciliation
// ---------------------------------------------------------------------------------------------

/// Client prediction counters (diagnostics / tests).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PredictorStats {
    /// Input commands generated (one per fixed 60 Hz step).
    pub commands_generated: u64,
    /// `InputPacket`s handed to the transport.
    pub input_packets: u64,
    /// Commands packed into those packets (redundancy traffic).
    pub commands_sent: u64,
    /// One-shot commands outside the newest resend window re-sent (plan 66 I2).
    pub action_resends: u64,
    /// Authoritative local states processed.
    pub acks_received: u64,
    /// Acks whose error was below [`PREDICT_IGNORE_M`] (no correction).
    pub ignored: u64,
    /// Acks corrected smoothly: verified capsule translation, display-only residual.
    pub smoothed: u64,
    /// Acks that snapped / restored the authoritative state and replayed pending commands.
    pub snapped: u64,
    /// Last measured prediction error at an acknowledged sequence (m).
    pub last_error_m: f32,
    /// Worst measured prediction error (m).
    pub max_error_m: f32,
    /// Worst measured vertical error (m).
    pub max_vertical_error_m: f32,
    /// Pending (unacknowledged) commands at the last check.
    pub pending: usize,
    /// Commands replayed after a snap (physics calls).
    pub replay_steps: u64,
    /// History entries visited while replaying with the ordered cursor (CPU proxy).
    pub history_visits: u64,
    /// Explicit resynchronisations when the unacknowledged window overflowed.
    pub resyncs: u64,
    /// CPU time spent in explicit resync (seconds).
    pub resync_seconds: f64,
    /// CPU time spent reconciling (seconds).
    pub reconcile_seconds: f64,
}

impl PredictorStats {
    /// Average reconciliation CPU per processed ack (microseconds).
    pub fn avg_reconcile_us(&self) -> f64 {
        if self.acks_received == 0 {
            0.0
        } else {
            self.reconcile_seconds * 1e6 / self.acks_received as f64
        }
    }
}

/// Predicted state recorded after a command was applied locally: position plus
/// the client-model movement timers needed to reproduce a jump on replay
/// (plan 66 I4: jump buffer and post-edge grace).
#[derive(Clone, Copy, Debug)]
struct PredictedSample {
    seq: u32,
    position: Vec3,
    grounded: bool,
    vertical: f32,
    jump_buffer: f32,
    jump: crate::player::JumpPrediction,
    edge_grace: f32,
}

/// Client-side local player predictor + reconciler (see the [module docs](self)).
///
/// Plan 66 I3 separates three things that used to be mixed: the saved
/// prediction after each command ([`Self::history`]), the last applied server
/// response (`last_ack` + `last_applied_tick`), and the display-only camera
/// residual ([`Self::correction`]). A duplicate response with the same
/// sequence and server tick is idempotent; a new physical result with the same
/// sequence is recognised by its newer state tick. Physical corrections either
/// translate the capsule along a verified clear path or restore + replay; only
/// the rendered camera is smoothed.
pub struct ClientPredictor {
    next_seq: u32,
    tick: u64,
    pending: VecDeque<InputCommand>,
    history: VecDeque<PredictedSample>,
    clock: FixedClock,
    pending_jump: bool,
    pending_release: bool,
    synced: bool,
    /// Latest authoritative state of the local peer (consumed in the next step).
    auth: Option<PlayerState>,
    /// Server state tick of [`Self::auth`] (revision of the same input ack).
    auth_tick: u64,
    /// Last processed authoritative local state and its response tick (kept for
    /// explicit resynchronisation and idempotence checks).
    last_auth: Option<PlayerState>,
    last_applied_tick: u64,
    /// Display-only camera residual (m): the rendered eye is offset by this
    /// and it decays to zero; the physics capsule is already corrected.
    correction: Vec3,
    /// Newest authoritative ack sequence already processed.
    last_ack: u32,
    /// Local view angles the last predicted step ended with: the base against
    /// which a fresh mouse delta is measured (plan 66 I4, kept apart from a
    /// restored/replayed state so a turn in a correction frame is not lost).
    model_yaw: f32,
    model_pitch: f32,
    last_send_ms: u64,
    dirty: bool,
    stats: PredictorStats,
}

impl ClientPredictor {
    /// Creates an unsynchronized predictor (idle until the first authoritative local state).
    pub fn new() -> Self {
        Self {
            next_seq: 1,
            tick: 0,
            pending: VecDeque::new(),
            history: VecDeque::new(),
            clock: FixedClock::new(),
            pending_jump: false,
            pending_release: false,
            synced: false,
            auth: None,
            auth_tick: 0,
            last_auth: None,
            last_applied_tick: 0,
            correction: Vec3::ZERO,
            last_ack: 0,
            model_yaw: 0.0,
            model_pitch: 0.0,
            last_send_ms: 0,
            dirty: false,
            stats: PredictorStats::default(),
        }
    }

    /// `true` after the first authoritative state was applied locally.
    pub fn is_synced(&self) -> bool {
        self.synced
    }

    /// Wave 22C: latest authoritative position of the local peer (`None` before the first
    /// `PlayerStates` packet).
    pub fn authoritative_position(&self) -> Option<[f32; 3]> {
        self.auth.map(|state| state.position)
    }

    /// Next input sequence number the predictor will use.
    pub fn next_seq(&self) -> u32 {
        self.next_seq
    }

    /// Plan 66 C2: last authoritative sequence acknowledged by the host.
    pub fn last_ack(&self) -> u32 {
        self.last_ack
    }

    /// Number of unacknowledged commands retained.
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// Residual display-only smooth-correction offset still applied to the
    /// rendered camera (m). The physics capsule is already at the corrected pose.
    pub fn correction_len(&self) -> f32 {
        self.correction.length()
    }

    /// Display-only reconciliation offset (m) applied to the rendered eye.
    pub fn display_offset(&self) -> Vec3 {
        self.correction
    }

    /// Predictor counters.
    pub fn stats(&self) -> PredictorStats {
        self.stats
    }

    /// Pending command sequence numbers (tests / diagnostics).
    pub fn pending_seqs(&self) -> Vec<u32> {
        self.pending.iter().map(|command| command.seq).collect()
    }

    /// Resets the predictor (disconnect): next connection starts from a fresh baseline.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Feeds a received `PlayerStates` packet: stores the newest authoritative local state.
    /// Plan 66 I3: the packet tick is the response revision; a duplicate with the same
    /// sequence and tick, or an older sequence, is ignored.
    pub fn on_states(&mut self, packet: &PlayerStatesPacket, local_peer: PeerId) {
        let Some(state) = packet.player(local_peer) else {
            return;
        };
        let tick = packet.tick.raw();
        if let Some(current) = self.auth {
            if seq_after(current.acked_seq, state.acked_seq) {
                return;
            }
            if current.acked_seq == state.acked_seq && tick <= self.auth_tick {
                return;
            }
        }
        if self.synced {
            if seq_after(self.last_ack, state.acked_seq) {
                return;
            }
            if state.acked_seq == self.last_ack && tick <= self.last_applied_tick {
                return;
            }
        }
        self.auth = Some(*state);
        self.auth_tick = tick;
    }

    /// Consumes a pending authoritative state to synchronize the predictor for the first time
    /// (restores the player capsule to the server position). Returns `true` when synced.
    pub fn try_sync(
        &mut self,
        player: &mut PlayerSystem,
        shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<bool, String> {
        if self.synced {
            return Ok(true);
        }
        let Some(auth) = self.auth.take() else {
            return Ok(false);
        };
        self.restore_from_auth(&auth, player, shared)?;
        self.synced = true;
        self.correction = Vec3::ZERO;
        player.set_view_offset(Vec3::ZERO);
        self.last_ack = auth.acked_seq;
        self.last_applied_tick = self.auth_tick;
        self.last_auth = Some(auth);
        // Plan 66 C2: the first command of this connection continues after the boundary the
        // host acknowledged in the authoritative state (a resumed session keeps its stream
        // numbering; a fresh session starts at 1 because `acked_seq == 0`). Before the first
        // valid command the client sends nothing (`step_frame` returns 0 until `synced`).
        self.next_seq = seq_next(auth.acked_seq);
        self.pending.clear();
        self.history.clear();
        let edge_grace = if auth.grounded { EDGE_GRACE_SECS } else { 0.0 };
        player.controller.set_jump_buffer(0.0);
        player.controller.set_edge_grace(edge_grace);
        self.model_yaw = player.controller.player.yaw;
        self.model_pitch = player.controller.player.pitch;
        self.history.push_back(PredictedSample {
            seq: auth.acked_seq,
            position: player.controller.player.position,
            grounded: auth.grounded,
            vertical: auth.velocity[1],
            jump_buffer: 0.0,
            jump: player.controller.jump_prediction(),
            edge_grace,
        });
        self.stats.acks_received += 1;
        Ok(true)
    }

    fn restore_from_auth(
        &self,
        auth: &PlayerState,
        player: &mut PlayerSystem,
        shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<(), String> {
        let [px, py, pz] = auth.position;
        let [vx, vy, vz] = auth.velocity;
        player.restore_state(
            Vec3::new(px, py, pz),
            Vec3::new(vx, 0.0, vz),
            vy,
            auth.grounded,
            auth.yaw,
            auth.pitch,
            shared,
        )
    }

    /// Advances the local prediction by the fixed steps due for `frame_dt` (mirrors
    /// [`PlayerSystem::apply_frame`]'s clock/jump latch), generating one `InputCommand` per step,
    /// applying it locally and recording it as pending. Returns the number of steps run.
    ///
    /// Plan 66 I4: a fresh mouse delta is measured against [`Self::model_yaw`] /
    /// [`Self::model_pitch`] and re-applied on top of any restored/replayed state, so a turn in
    /// a correction frame is not lost. Stepping past the pending working window performs an
    /// explicit, bounded resynchronisation instead of silently dropping unacknowledged input.
    pub fn step_frame(
        &mut self,
        input: &PlayerInput,
        frame_dt: f32,
        paused: bool,
        player: &mut PlayerSystem,
        mut shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<usize, String> {
        if !self.synced {
            return Ok(0);
        }
        if paused {
            self.pending_jump = false;
            self.pending_release = false;
        } else {
            self.pending_jump |= input.jump;
            self.pending_release |= input.jump_release;
        }
        let raw_yaw = player.controller.player.yaw;
        let raw_pitch = player.controller.player.pitch;
        let look_yaw = if raw_yaw.is_finite() {
            wrap_angle(raw_yaw - self.model_yaw)
        } else {
            0.0
        };
        let look_pitch = if raw_pitch.is_finite() {
            raw_pitch - self.model_pitch
        } else {
            0.0
        };
        let reconciled = self.reconcile(player, shared.as_deref_mut())?;
        if reconciled {
            // Restored/replayed model angles become the new base; the fresh mouse delta is
            // applied on top below.
            self.model_yaw = player.controller.player.yaw;
            self.model_pitch = player.controller.player.pitch;
        }
        let max_pitch = player.controller.cfg.max_pitch;
        player.controller.player.yaw = wrap_angle(self.model_yaw + look_yaw);
        player.controller.player.pitch = clamp_pitch(self.model_pitch + look_pitch, max_pitch);
        self.clock.set_output_cap(player.player_clock().output_cap());
        let steps = self.clock.advance(frame_dt, paused);
        for index in 0..steps {
            if self.pending.len() >= MAX_PENDING_COMMANDS {
                self.resync(player, shared.as_deref_mut())?;
            }
            let mut step_input = *input;
            step_input.jump = index == 0 && std::mem::take(&mut self.pending_jump);
            step_input.jump_release = index == 0 && std::mem::take(&mut self.pending_release);
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1).max(1);
            self.tick = self.tick.wrapping_add(1);
            let step_input = player.sampled_input(u64::from(self.tick), step_input);
            let command = command_from_input(
                &step_input,
                player.controller.player.yaw,
                player.controller.player.pitch,
                seq,
                Tick::new(self.tick),
            );
            player.controller.player.yaw = command.yaw;
            player.controller.player.pitch = clamp_pitch(command.pitch, max_pitch);
            let command_input = input_from_command(&command);
            player.apply(&command_input, PLAYER_DT, shared.as_deref_mut())?;
            self.model_yaw = player.controller.player.yaw;
            self.model_pitch = player.controller.player.pitch;
            self.pending.push_back(command);
            while self.pending.len() > MAX_PENDING_COMMANDS {
                self.pending.pop_front();
            }
            self.history.push_back(PredictedSample {
                seq,
                position: player.controller.player.position,
                grounded: player.controller.player.grounded,
                vertical: state_from_player_opt(PeerId::SERVER, seq, player, shared.as_deref()).velocity[1],
                jump_buffer: player.controller.jump_buffer(),
                jump: player.controller.jump_prediction(),
                edge_grace: player.controller.edge_grace(),
            });
            while self.history.len() > MAX_PENDING_COMMANDS + 8 {
                self.history.pop_front();
            }
            self.decay_display(PLAYER_DT);
            self.stats.commands_generated += 1;
            self.dirty = true;
        }
        if !paused {
            player.set_alpha(self.clock.alpha());
        }
        player.set_view_offset(self.correction);
        self.stats.pending = self.pending.len();
        Ok(steps as usize)
    }

    fn add_display_residual(&mut self, delta: Vec3) {
        if !delta.is_finite() {
            return;
        }
        self.correction += delta;
        let len = self.correction.length();
        if len > DISPLAY_OFFSET_MAX_M {
            self.correction *= DISPLAY_OFFSET_MAX_M / len;
        }
    }

    fn decay_display(&mut self, dt: f32) {
        if self.correction.length_squared() <= 1.0e-8 {
            self.correction = Vec3::ZERO;
            return;
        }
        let factor = (-CORRECTION_RATE * dt.max(0.0)).exp();
        self.correction *= factor;
        if self.correction.length() < 1.0e-3 {
            self.correction = Vec3::ZERO;
        }
    }

    /// Reconciles the prediction against the latest authoritative local state (ack).
    /// Returns `true` when the physical state was restored/replayed (model angles are then
    /// the restored/replayed ones).
    fn reconcile(
        &mut self,
        player: &mut PlayerSystem,
        mut shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<bool, String> {
        let Some(auth) = self.auth.take() else {
            self.prune_acked_pending(None);
            return Ok(false);
        };
        let ack = auth.acked_seq;
        if seq_after(self.last_ack, ack) {
            return Ok(false);
        }
        // Same sequence and same server state tick: an idempotent repeat of an already
        // processed response. A newer state tick with the same sequence is a new physical
        // result and must still be reconciled.
        if ack == self.last_ack && self.auth_tick <= self.last_applied_tick {
            return Ok(false);
        }
        let started = std::time::Instant::now();
        self.stats.acks_received += 1;
        self.last_ack = ack;
        self.last_applied_tick = self.auth_tick;
        self.last_auth = Some(auth);
        let Some(sample) = self.history.iter().rev().find(|s| s.seq == ack).copied() else {
            // The predictor no longer knows the timers at this ACK. Rebuild
            // once from the server with neutral timers and bounded pending input.
            self.prune_acked_pending(Some(ack));
            self.restore_and_replay(
                &auth, Vec3::from_array(auth.position), None, 0.0,
                if auth.grounded { EDGE_GRACE_SECS } else { 0.0 },
                player, shared,
            )?;
            self.correction = Vec3::ZERO;
            player.set_view_offset(Vec3::ZERO);
            self.stats.resyncs += 1;
            self.stats.reconcile_seconds += started.elapsed().as_secs_f64();
            return Ok(true);
        };
        let auth_pos = Vec3::new(auth.position[0], auth.position[1], auth.position[2]);
        let error = auth_pos - sample.position;
        let horizontal = (error.x * error.x + error.z * error.z).sqrt();
        let vertical = error.y.abs();
        self.stats.last_error_m = error.length();
        if self.stats.last_error_m > self.stats.max_error_m {
            self.stats.max_error_m = self.stats.last_error_m;
        }
        if vertical > self.stats.max_vertical_error_m {
            self.stats.max_vertical_error_m = vertical;
        }
        let mode_changed = sample.grounded != auth.grounded
            || (!auth.grounded && (sample.vertical - auth.velocity[1]).abs() > 0.5);
        if !mode_changed && horizontal <= PREDICT_IGNORE_M && vertical <= PREDICT_IGNORE_M {
            self.stats.ignored += 1;
            self.prune_acked_pending(Some(ack));
            self.prune_history(ack);
            self.stats.reconcile_seconds += started.elapsed().as_secs_f64();
            return Ok(false);
        }
        let large = horizontal > PREDICT_SNAP_M || vertical > PREDICT_SNAP_HALF_M;
        if !large && !mode_changed {
            // Medium error: translate the capsule immediately when the swept route is clear
            // (verified placement), shift the saved predictions of pending commands by the
            // same delta and smooth only the rendered camera.
            if player.nudge_position_checked(error, shared.as_deref_mut())? {
                self.stats.smoothed += 1;
                for sample in self.history.iter_mut() {
                    if !seq_after(ack, sample.seq) {
                        sample.position += error;
                    }
                }
                if let Some(sample) = self.history.iter_mut().find(|s| s.seq == ack) {
                    sample.position = auth_pos;
                }
                self.add_display_residual(-error);
                self.prune_acked_pending(Some(ack));
                self.prune_history(ack);
                self.stats.reconcile_seconds += started.elapsed().as_secs_f64();
                return Ok(false);
            }
        }
        // Physics always replays a movement-mode change. For nearby results
        // retain the previous rendered pose and decay its residual separately.
        let previous_position = player.controller.player.position;
        self.prune_acked_pending(Some(ack));
        self.restore_and_replay(
            &auth,
            auth_pos,
            // Never replay a grounded hold across an authoritative loss
            // of support: it would synthesize a takeoff on the next tick.
            (sample.grounded == auth.grounded).then_some(sample.jump),
            sample.jump_buffer,
            sample.edge_grace,
            player,
            shared,
        )?;
        let residual = previous_position - player.controller.player.position;
        if mode_changed && !large && residual.length() <= DISPLAY_OFFSET_MAX_M {
            self.add_display_residual(residual);
            self.stats.smoothed += 1;
        } else {
            self.stats.snapped += 1;
            self.correction = Vec3::ZERO;
            player.set_view_offset(Vec3::ZERO);
        }
        self.stats.reconcile_seconds += started.elapsed().as_secs_f64();
        Ok(true)
    }

    /// Restores the authoritative state at `auth.acked_seq`, restores the client-model
    /// movement timers recorded after that command and replays every pending command,
    /// walking the ordered pending buffer and the ordered history with one cursor each
    /// (plan 66 I4: no `pending × history` linear search).
    fn restore_and_replay(
        &mut self,
        auth: &PlayerState,
        auth_pos: Vec3,
        jump: Option<crate::player::JumpPrediction>,
        jump_buffer: f32,
        edge_grace: f32,
        player: &mut PlayerSystem,
        mut shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<(), String> {
        let ack = auth.acked_seq;
        let gait_cycles = player.controller.gait_cycles;
        self.restore_from_auth(auth, player, shared.as_deref_mut())?;
        player.controller.gait_cycles = gait_cycles;
        player.controller.set_jump_buffer(jump_buffer);
        player.controller.set_edge_grace(edge_grace);
        self.prune_history(ack);
        if let Some(snapshot) = jump {
            player.controller.rewind_jump(snapshot);
        }
        self.set_or_insert_sample(auth, auth_pos, player.controller.jump_prediction(), jump_buffer, edge_grace);
        let mut cursor = 0usize;
        while cursor < self.history.len() && !seq_after(self.history[cursor].seq, ack) {
            cursor += 1;
        }
        for command in &self.pending {
            let applied = apply_command_to_player(player, command, shared.as_deref_mut());
            // These ticks were already presented by the local prediction.
            player.controller.gait_cycles = gait_cycles;
            applied?;
            let position = player.controller.player.position;
            let grounded = player.controller.player.grounded;
            let vertical = state_from_player_opt(
                PeerId::SERVER, command.seq, player, shared.as_deref(),
            ).velocity[1];
            let jump_buffer = player.controller.jump_buffer();
            let edge_grace = player.controller.edge_grace();
            loop {
                if cursor >= self.history.len() {
                    break;
                }
                self.stats.history_visits += 1;
                if seq_after(command.seq, self.history[cursor].seq) {
                    cursor += 1;
                } else {
                    break;
                }
            }
            if cursor < self.history.len() && self.history[cursor].seq == command.seq {
                self.stats.history_visits += 1;
                let sample = &mut self.history[cursor];
                sample.position = position;
                sample.grounded = grounded;
                sample.vertical = vertical;
                sample.jump = player.controller.jump_prediction();
                sample.jump_buffer = jump_buffer;
                sample.edge_grace = edge_grace;
                cursor += 1;
            } else {
                self.history.insert(
                    cursor,
                    PredictedSample {
                        seq: command.seq,
                        position,
                        grounded,
                        vertical,
                        jump: player.controller.jump_prediction(),
                        jump_buffer,
                        edge_grace,
                    },
                );
                cursor += 1;
            }
            self.stats.replay_steps += 1;
        }
        Ok(())
    }

    /// Plan 66 I4: explicit resynchronisation when the unacknowledged pending window is full.
    /// Abandons the pending commands, restores the last authoritative local state once and
    /// keeps the input stream numbering continuous. Bounded to one state restore (no replay,
    /// no per-command physics), measured in [`PredictorStats::resync_seconds`].
    fn resync(
        &mut self,
        player: &mut PlayerSystem,
        mut shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<(), String> {
        let started = std::time::Instant::now();
        self.stats.resyncs += 1;
        let yaw = player.controller.player.yaw;
        let pitch = player.controller.player.pitch;
        self.pending.clear();
        self.history.clear();
        self.correction = Vec3::ZERO;
        if let Some(auth) = self.last_auth {
            self.restore_from_auth(&auth, player, shared.as_deref_mut())?;
            player.controller.player.yaw = yaw;
            player.controller.player.pitch = pitch;
            player.controller.set_jump_buffer(0.0);
            player.controller
                .set_edge_grace(if auth.grounded { EDGE_GRACE_SECS } else { 0.0 });
        }
        self.model_yaw = player.controller.player.yaw;
        self.model_pitch = player.controller.player.pitch;
        player.set_view_offset(Vec3::ZERO);
        self.stats.resync_seconds += started.elapsed().as_secs_f64();
        self.stats.pending = self.pending.len();
        Ok(())
    }

    fn set_or_insert_sample(
        &mut self,
        auth: &PlayerState,
        position: Vec3,
        jump: crate::player::JumpPrediction,
        jump_buffer: f32,
        edge_grace: f32,
    ) {
        let seq = auth.acked_seq;
        if let Some(sample) = self.history.iter_mut().find(|s| s.seq == seq) {
            sample.position = position;
            sample.grounded = auth.grounded;
            sample.vertical = auth.velocity[1];
            sample.jump = jump;
            sample.jump_buffer = jump_buffer;
            sample.edge_grace = edge_grace;
            return;
        }
        let index = self
            .history
            .iter()
            .position(|s| seq_after(s.seq, seq))
            .unwrap_or(self.history.len());
        self.history.insert(
            index,
            PredictedSample {
                seq,
                position,
                grounded: auth.grounded,
                vertical: auth.velocity[1],
                jump,
                jump_buffer,
                edge_grace,
            },
        );
    }

    fn prune_acked_pending(&mut self, ack: Option<u32>) {
        match ack {
            Some(ack) => {
                while self
                    .pending
                    .front()
                    .map_or(false, |command| seq_at_or_before(command.seq, ack))
                {
                    self.pending.pop_front();
                }
            }
            None => {
                while self.pending.len() > MAX_PENDING_COMMANDS {
                    self.pending.pop_front();
                }
            }
        }
    }

    fn prune_history(&mut self, ack: u32) {
        // Keep the sample at `ack` plus everything newer; drop older predictions.
        while self
            .history
            .front()
            .map_or(false, |sample| seq_after(ack, sample.seq))
        {
            self.history.pop_front();
        }
    }

    /// Builds the `InputPacket` to send now: up to [`MAX_INPUT_COMMANDS`] unacknowledged
    /// commands in queue order (oldest first).
    ///
    /// Plan 69 I1: the selection runs over the **whole** bounded queue
    /// ([`select_input_indices`]). The newest command always stays (it carries the latest axis
    /// state), every one-shot command (`jump` / `buttons`) that still fits is reserved ahead
    /// of the axis window no matter how old it is, and the remaining slots are filled with the
    /// freshest axis commands. The emitted commands keep the queue order and are never sorted
    /// by the raw sequence number (which wraps at `u32::MAX`). Sent when new commands were
    /// generated or every [`INPUT_RESEND_MS`] while anything stays unacknowledged; `None` when
    /// nothing is due.
    pub fn input_packet(&mut self, now_ms: u64) -> Option<InputPacket> {
        if self.pending.is_empty() {
            return None;
        }
        let due = self.dirty || now_ms.saturating_sub(self.last_send_ms) >= INPUT_RESEND_MS;
        if !due {
            return None;
        }
        let selected = select_input_indices(&self.pending);
        // One-shot commands older than the plain newest-command window are the ones that had
        // to be carried explicitly.
        let carried_actions = selected
            .iter()
            .filter(|&&index| {
                index + MAX_INPUT_COMMANDS < self.pending.len()
                    && is_action_command(&self.pending[index])
            })
            .count() as u64;
        let commands: Vec<InputCommand> =
            selected.into_iter().map(|i| self.pending[i]).collect();
        self.last_send_ms = now_ms;
        self.dirty = false;
        self.stats.input_packets += 1;
        self.stats.commands_sent += commands.len() as u64;
        self.stats.action_resends += carried_actions;
        Some(InputPacket::new(commands))
    }
}

impl Default for ClientPredictor {
    fn default() -> Self {
        Self::new()
    }
}

/// `true` for a command that carries a one-shot action (`jump` or a non-hold `buttons` bit) which must
/// be re-sent eagerly instead of waiting for the plain newest-command window.
fn is_action_command(command: &InputCommand) -> bool {
    command.jump || command.buttons & !JUMP_HELD != 0
}

/// Plan 69 I1: queue indices of one `InputPacket`, in queue order.
///
/// One pass from the newest entry to the oldest over the whole bounded queue:
/// * the newest command is always reserved (it carries the latest axis state);
/// * the one-shot actions (`jump` / `buttons`) get the remaining budget first, newest first,
///   so an action is never lost just because the axis window moved past it, no matter where
///   in the history it sits;
/// * the slots left after the actions go to the freshest axis commands.
///
/// Indices are queue positions: the output follows the generation order and is never sorted
/// by the raw sequence number, which wraps at `u32::MAX`.
fn select_input_indices(pending: &VecDeque<InputCommand>) -> Vec<usize> {
    let len = pending.len();
    if len == 0 {
        return Vec::new();
    }
    let newest = len - 1;
    let budget = MAX_INPUT_COMMANDS - 1;
    let mut actions: Vec<usize> = Vec::new();
    let mut axes: Vec<usize> = Vec::new();
    for index in (0..newest).rev() {
        if actions.len() >= budget {
            break;
        }
        if is_action_command(&pending[index]) {
            actions.push(index);
        } else if axes.len() < budget {
            axes.push(index);
        }
    }
    let axis_slots = budget - actions.len();
    let mut selected = Vec::with_capacity(MAX_INPUT_COMMANDS);
    selected.push(newest);
    selected.extend(actions);
    selected.extend(axes.into_iter().take(axis_slots));
    selected.sort_unstable();
    selected
}

/// Applies one wire command to `player` (used by the snap-replay path): sets the command view
/// angles, clamps the pitch and steps the controller by one fixed step.
fn apply_command_to_player(
    player: &mut PlayerSystem,
    command: &InputCommand,
    shared: Option<&mut RapierPhysicsWorld>,
) -> Result<(), String> {
    player.controller.player.yaw = command.yaw;
    player.controller.player.pitch =
        crate::player::clamp_pitch(command.pitch, player.controller.cfg.max_pitch);
    let input = input_from_command(command);
    player.apply_single(&input, PLAYER_DT, shared, false).map(|_| ())
}

// ---------------------------------------------------------------------------------------------
// Remote player interpolation / extrapolation
// ---------------------------------------------------------------------------------------------

/// One buffered remote state sample.
#[derive(Clone, Copy, Debug)]
struct RemoteSample {
    tick: Tick,
    ground_m: f64,
    at_ms: u64,
    state: PlayerState,
}

// Cycles advance only while walking on the ground. A wrapped delta across
// the end of the counter is small, whereas a restart or backward correction
// exceeds the physical cadence of the controller.
fn gait_delta(a: &RemoteSample, b: &RemoteSample) -> Option<(u32, f64)> {
    if !a.state.grounded || !b.state.grounded
        || a.state.flags & b.state.flags & PLAYER_FLAG_ALIVE == 0
    {
        return None;
    }
    let from = a.state.gait_phase?;
    let units = b.state.gait_phase?.wrapping_sub(from);
    let elapsed = b.tick.raw().saturating_sub(a.tick.raw()) as f64 / f64::from(super::PLAYER_TICK_HZ);
    // The controller caps cadence at 1.75 cycles/s. Allow for quantization
    // and one phase tick at the boundary between the local/world clocks.
    let max_units = (elapsed + f64::from(PLAYER_DT)) * 1.75 * GAIT_PHASE_SCALE + 2.0;
    (elapsed > 0.0 && f64::from(units) <= max_units)
        .then_some((from, f64::from(units)))
}

/// Remote network player rendered as a skinned actor (wave 22B; `gwe-app::sim_view`
/// re-exports this type under its historical `crate::sim_view::RemoteActorView` path).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RemoteActorView {
    /// Feet position in meters (the model origin).
    pub feet: glam::Vec3,
    /// Model rotation about `+Y` (model forward is `+Z`).
    pub yaw: f32,
    /// Horizontal speed in m/s (walk/run animation state).
    pub speed: f32,
    /// `false` plays the death state.
    pub alive: bool,
}

/// Interpolated / extrapolated remote player view of one peer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RemotePlayerView {
    /// Horizontal arc length through grounded network samples in this track.
    pub ground_m: f64,
    /// Authoritative normalized gait phase at this view's representation time.
    pub gait_phase: Option<f32>,
    /// Remote peer.
    pub peer: PeerId,
    /// Interpolated feet position in meters.
    pub position: [f32; 3],
    /// Interpolated velocity `[hv.x, vertical, hv.z]` m/s.
    pub velocity: [f32; 3],
    /// View yaw in radians.
    pub yaw: f32,
    /// View pitch in radians.
    pub pitch: f32,
    /// Grounded flag of the newer sample.
    pub grounded: bool,
    /// State flags of the newer sample.
    pub flags: u32,
    /// Extrapolation beyond the newest sample (ms, `0` while interpolating).
    pub extrapolated_ms: f32,
    /// Age of the newest sample in the buffer at sampling time (ms).
    pub newest_age_ms: f32,
}

impl RemotePlayerView {
    /// `true` while the view is extrapolated beyond its newest sample.
    pub fn is_extrapolated(&self) -> bool {
        self.extrapolated_ms > 0.0
    }

    /// Model yaw for the skinned actor view (model forward is `+Z`; player yaw `0` looks down
    /// `-Z`, so the actor rotation is `yaw + PI`).
    pub fn model_yaw(&self) -> f32 {
        self.yaw + std::f32::consts::PI
    }

    /// Horizontal speed in m/s.
    pub fn speed(&self) -> f32 {
        (self.velocity[0] * self.velocity[0] + self.velocity[2] * self.velocity[2]).sqrt()
    }

    /// Converts to the skinned actor view of `sim_view`.
    pub fn actor_view(&self) -> RemoteActorView {
        RemoteActorView {
            feet: glam::Vec3::new(self.position[0], self.position[1], self.position[2]),
            yaw: self.model_yaw(),
            speed: self.speed(),
            alive: self.flags & PLAYER_FLAG_ALIVE != 0,
        }
    }
}

/// Result of [`RemotePlayers::on_states`]: spawn/despawn lifecycle and update count.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteUpdate {
    /// Peers that appeared in the player list.
    pub spawned: Vec<PeerId>,
    /// Peers removed from the player list (left / disconnected).
    pub despawned: Vec<PeerId>,
    /// Peers that received a new sample.
    pub updated: usize,
}

impl RemoteUpdate {
    /// `true` when no peer spawned or despawned.
    pub fn is_empty(&self) -> bool {
        self.spawned.is_empty() && self.despawned.is_empty() && self.updated == 0
    }
}

/// Remote player interpolation buffer/manager (see the [module docs](self)).
pub struct RemotePlayers {
    tracks: BTreeMap<PeerId, VecDeque<RemoteSample>>,
    last_tick: Tick,
    have_tick: bool,
    spawned_total: u64,
    despawned_total: u64,
    samples_total: u64,
}

impl RemotePlayers {
    /// Empty remote player set.
    pub fn new() -> Self {
        Self {
            tracks: BTreeMap::new(),
            last_tick: Tick::ZERO,
            have_tick: false,
            spawned_total: 0,
            despawned_total: 0,
            samples_total: 0,
        }
    }

    /// Number of tracked remote peers.
    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    /// `true` when no remote peer is tracked.
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    /// `true` when `peer` is tracked.
    pub fn contains(&self, peer: PeerId) -> bool {
        self.tracks.contains_key(&peer)
    }

    /// Peers tracked, ascending.
    pub fn peers(&self) -> impl Iterator<Item = PeerId> + '_ {
        self.tracks.keys().copied()
    }

    /// Tick of the newest accepted `PlayerStates` packet.
    pub fn last_tick(&self) -> Tick {
        self.last_tick
    }

    /// Total spawn events since creation.
    pub fn spawned_total(&self) -> u64 {
        self.spawned_total
    }

    /// Total despawn events since creation.
    pub fn despawned_total(&self) -> u64 {
        self.despawned_total
    }

    /// Buffered samples across all peers.
    pub fn buffered_samples(&self) -> usize {
        self.tracks.values().map(|samples| samples.len()).sum()
    }

    /// Current authoritative poses for collision. Render interpolation has a
    /// separate delay and must not move these capsules backwards in time.
    pub(super) fn collision_states(&self) -> impl Iterator<Item = &PlayerState> {
        self.tracks.values().filter_map(|samples| samples.back().map(|sample| &sample.state))
    }

    /// Drops every remote peer (disconnect).
    pub fn clear(&mut self) {
        self.tracks.clear();
        self.have_tick = false;
        self.last_tick = Tick::ZERO;
    }

    /// Applies a complete player list received at local time `now_ms`: new peers spawn, peers
    /// missing from the list despawn, existing ones append a sample (bounded to
    /// [`REMOTE_SAMPLES`]). Out-of-order / duplicate ticks are ignored.
    pub fn on_states(
        &mut self,
        packet: &PlayerStatesPacket,
        local_peer: PeerId,
        now_ms: u64,
    ) -> RemoteUpdate {
        if self.have_tick && packet.tick <= self.last_tick {
            return RemoteUpdate::default();
        }
        self.have_tick = true;
        self.last_tick = packet.tick;
        let mut update = RemoteUpdate::default();
        let mut present: Vec<PeerId> = Vec::with_capacity(packet.states.len());
        for state in &packet.states {
            if state.peer == local_peer || state.peer == PeerId::NONE {
                continue;
            }
            present.push(state.peer);
            let samples = self.tracks.entry(state.peer).or_insert_with(|| {
                update.spawned.push(state.peer);
                self.spawned_total += 1;
                VecDeque::new()
            });
            if let Some(previous) = samples.back() {
                if previous.state.flags >> 2 != state.flags >> 2 {
                    samples.clear();
                    update.despawned.push(state.peer);
                    update.spawned.push(state.peer);
                    self.despawned_total += 1;
                    self.spawned_total += 1;
                } else if Vec3::from_array(previous.state.position)
                    .distance_squared(Vec3::from_array(state.position)) > 16.0 * 16.0
                {
                    samples.clear();
                }
            }
            let state = state.sanitized();
            let ground_m = samples.back().map_or(0., |prev| {
                let prior = &prev.state;
                if !prior.grounded || !state.grounded
                    || prior.flags & state.flags & PLAYER_FLAG_ALIVE == 0 {
                    return prev.ground_m;
                }
                let dx = state.position[0] - prior.position[0];
                let dz = state.position[2] - prior.position[2];
                prev.ground_m + f64::from(dx.hypot(dz))
            });
            samples.push_back(RemoteSample {
                tick: packet.tick,
                ground_m,
                at_ms: now_ms,
                state,
            });
            while samples.len() > REMOTE_SAMPLES {
                samples.pop_front();
            }
            self.samples_total += 1;
            update.updated += 1;
        }
        present.sort_by_key(|peer| peer.raw());
        let gone: Vec<PeerId> = self
            .tracks
            .keys()
            .copied()
            .filter(|peer| !present.contains(peer) && *peer != local_peer)
            .collect();
        for peer in gone {
            self.tracks.remove(&peer);
            self.despawned_total += 1;
            update.despawned.push(peer);
        }
        update.spawned.sort_by_key(|peer| peer.raw());
        update
    }

    /// Samples a tracked peer at `now_ms`: interpolation at `now - `[`INTERP_DELAY_MS`] between
    /// bracketing samples, bounded extrapolation (≤ [`MAX_EXTRAPOLATION_MS`], speed clamped to
    /// [`EXTRAP_MAX_SPEED`]) when the newer sample is late.
    pub fn sample(&self, peer: PeerId, now_ms: u64) -> Option<RemotePlayerView> {
        let samples = self.tracks.get(&peer)?;
        if samples.is_empty() {
            return None;
        }
        let newest = samples.back()?;
        let newest_age_ms = now_ms.saturating_sub(newest.at_ms) as f32;
        let target = (now_ms as f64 - f64::from(INTERP_DELAY_MS)).max(0.0);
        let mut view = view_from_state(peer, &newest.state);
        view.ground_m = newest.ground_m;
        if target <= samples.front()?.at_ms as f64 {
            let first = samples.front()?;
            view = view_from_state(peer, &first.state);
            view.ground_m = first.ground_m;
            view.newest_age_ms = newest_age_ms;
            return Some(view);
        }
        if target >= newest.at_ms as f64 {
            let extrap_ms =
                ((target - newest.at_ms as f64) as f32).clamp(0.0, MAX_EXTRAPOLATION_MS);
            view.newest_age_ms = newest_age_ms;
            if extrap_ms > 0.0 {
                let velocity = Vec3::new(
                    newest.state.velocity[0],
                    newest.state.velocity[1],
                    newest.state.velocity[2],
                );
                let speed = velocity.length();
                let velocity = if speed > EXTRAP_MAX_SPEED {
                    velocity * (EXTRAP_MAX_SPEED / speed)
                } else {
                    velocity
                };
                let delta = velocity * (extrap_ms / 1000.0);
                view.position[0] += delta.x;
                view.position[1] += delta.y;
                view.position[2] += delta.z;
                if view.grounded && view.flags & PLAYER_FLAG_ALIVE != 0 {
                    view.ground_m += f64::from(delta.x.hypot(delta.z));
                    if view.speed() > 0.0 {
                        if let Some(prior) = samples.iter().rev().nth(1) {
                            if let Some((from, units)) = gait_delta(prior, newest) {
                                let elapsed = (newest.tick.raw() - prior.tick.raw()) as f64
                                    / f64::from(super::PLAYER_TICK_HZ);
                                let cadence = (units / elapsed).min(1.75 * GAIT_PHASE_SCALE);
                                let future = f64::from(extrap_ms) / 1000.0;
                                view.gait_phase = Some(phase_from_units(
                                    f64::from(from) + units + cadence * future,
                                ));
                            }
                        }
                    }
                }
                view.extrapolated_ms = extrap_ms;
            }
            return Some(view);
        }
        // Interpolate between the bracketing pair.
        let mut pair: Option<(&RemoteSample, &RemoteSample)> = None;
        for (a, b) in samples.iter().zip(samples.iter().skip(1)) {
            if a.at_ms as f64 <= target && target <= b.at_ms as f64 {
                pair = Some((a, b));
                break;
            }
        }
        let Some((a, b)) = pair else {
            view.newest_age_ms = newest_age_ms;
            return Some(view);
        };
        let span = (b.at_ms - a.at_ms) as f64;
        let t = if span > 0.0 {
            ((target - a.at_ms as f64) / span).clamp(0.0, 1.0) as f32
        } else {
            1.0
        };
        let mut view = view_from_state(peer, &b.state);
        view.ground_m = a.ground_m + (b.ground_m - a.ground_m) * f64::from(t);
        if t < 1.0 {
            view.gait_phase = if let Some((from, units)) = gait_delta(a, b) {
                Some(phase_from_units(f64::from(from) + units * f64::from(t)))
            } else {
                a.state.gait_phase.map(|units| phase_from_units(f64::from(units)))
            };
        }
        for i in 0..3 {
            view.position[i] = a.state.position[i] + (b.state.position[i] - a.state.position[i]) * t;
            view.velocity[i] = a.state.velocity[i] + (b.state.velocity[i] - a.state.velocity[i]) * t;
        }
        view.yaw = lerp_angle(a.state.yaw, b.state.yaw, t);
        view.pitch = a.state.pitch + (b.state.pitch - a.state.pitch) * t;
        view.newest_age_ms = newest_age_ms;
        Some(view)
    }

    /// Samples every tracked remote peer (ascending peer order).
    pub fn views(&self, now_ms: u64) -> Vec<RemotePlayerView> {
        self.tracks
            .keys()
            .filter_map(|&peer| self.sample(peer, now_ms))
            .collect()
    }
}

impl Default for RemotePlayers {
    fn default() -> Self {
        Self::new()
    }
}

fn view_from_state(peer: PeerId, state: &PlayerState) -> RemotePlayerView {
    RemotePlayerView {
        ground_m: 0.,
        gait_phase: state.gait_phase.map(|units| phase_from_units(f64::from(units))),
        peer,
        position: state.position,
        velocity: state.velocity,
        yaw: state.yaw,
        pitch: state.pitch,
        grounded: state.grounded,
        flags: state.flags,
        extrapolated_ms: 0.0,
        newest_age_ms: 0.0,
    }
}

fn lerp_angle(from: f32, to: f32, t: f32) -> f32 {
    let tau = std::f32::consts::TAU;
    let mut delta = (to - from) % tau;
    if delta > std::f32::consts::PI {
        delta -= tau;
    } else if delta < -std::f32::consts::PI {
        delta += tau;
    }
    from + delta * t.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_app::{LevelIdentity, NetSession};
    use crate::player::{PlayerConfig, PlayerInput, PlayerSystem};
    use gwe_assets_xray::FoliageField;
    use gwe_net::{NetMessage, SplitMix64, Tick};
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PVec3};
    use std::time::{Duration, Instant};

    fn test_focus() -> ViewFocus {
        ViewFocus {
            center: glam::Vec3::new(0.0, 1.2, 0.0),
            radius: 3.0,
        }
    }

    /// Flat cuboid floor (top at y = 0, 160 m wide, no trimesh seam under the walk path).
    fn flat_world() -> RapierPhysicsWorld {
        let cfg = PlayerConfig::default();
        let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(80.0, 0.5, 80.0))
                    .at(PVec3::new(0.0, -0.5, 0.0))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        world.step(PLAYER_DT);
        world
    }

    fn server_players() -> ServerPlayers {
        ServerPlayers::from_world(
            flat_world(),
            PlayerConfig::default(),
            test_focus(),
            FoliageField::empty(),
            WaterField::default(),
        )
    }

    fn client_system(world: &mut RapierPhysicsWorld) -> PlayerSystem {
        PlayerSystem::new_shared(
            world,
            PlayerConfig::default(),
            test_focus(),
            FoliageField::empty(),
            WaterField::default(),
        )
        .expect("client player spawn")
    }

    fn synced_client() -> (RapierPhysicsWorld, PlayerSystem, ClientPredictor, PeerId) {
        let mut world = flat_world();
        let mut player = client_system(&mut world);
        let peer = PeerId::new(1);
        let mut predictor = ClientPredictor::new();
        let init = PlayerStatesPacket::new(
            Tick::new(0),
            vec![state_from_player(peer, 0, &player, &world)],
        );
        predictor.on_states(&init, peer);
        assert!(predictor.try_sync(&mut player, Some(&mut world)).unwrap());
        (world, player, predictor, peer)
    }

    fn input(forward: f32, strafe: f32, run: bool, jump: bool) -> PlayerInput {
        PlayerInput {
            forward,
            strafe,
            run,
            sprint: false,
            jump,
            jump_held: jump,
            jump_release: false,
        }
    }

    fn wire_cmd(seq: u32, forward: f32, strafe: f32, jump: bool) -> InputCommand {
        InputCommand {
            tick: Tick::new(u64::from(seq)),
            seq,
            axes: [forward, strafe],
            yaw: 0.0,
            pitch: 0.0,
            buttons: 0,
            jump,
            run: false,
            sprint: false,
        }
    }

    fn place_peer(server: &mut ServerPlayers, peer: PeerId, z: f32) {
        server.add_peer(peer).unwrap();
        let entry = server.peers.get_mut(&peer).unwrap();
        entry.system.restore_state(
            Vec3::new(0.0, 0.02, z), Vec3::ZERO, 0.0, true, 0.0, 0.0,
            Some(&mut server.world),
        ).unwrap();
        entry.last_state = state_from_player(peer, 0, &entry.system, &server.world);
    }

    #[test]
    fn network_players_block_each_other_and_grace_releases_the_passage() {
        let mut server = server_players();
        let a = PeerId::new(1);
        let b = PeerId::new(2);
        place_peer(&mut server, a, 1.2);
        place_peer(&mut server, b, -1.2);
        for seq in 1..=90 {
            server.handle_input(a, &InputPacket::new(vec![wire_cmd(seq, 1.0, 0.0, false)]));
            server.handle_input(b, &InputPacket::new(vec![wire_cmd(seq, -1.0, 0.0, false)]));
            server.step();
        }
        let a_z = server.state_of(a).unwrap().position[2];
        let b_z = server.state_of(b).unwrap().position[2];
        let diameter = 2.0 * server.config.capsule_radius;
        assert!((diameter - 0.01..diameter + 0.12).contains(&(a_z - b_z)), "{a_z} / {b_z}");
        server.disable_control(b);
        server.set_peer_collision(b, false);
        for seq in 91..=180 {
            server.handle_input(a, &InputPacket::new(vec![wire_cmd(seq, 1.0, 0.0, false)]));
            server.step();
        }
        assert!(server.state_of(a).unwrap().position[2] < b_z - diameter);
        assert!(server.has_peer(b));
        assert!(server.remove_peer(b));
    }

    #[test]
    fn authoritative_host_capsule_blocks_a_remote_player() {
        let mut server = server_players();
        let peer = PeerId::new(1);
        place_peer(&mut server, peer, 1.2);
        let host = PlayerState {
            peer: PeerId::SERVER,
            position: [0.0, 0.02, 0.0],
            ..server.state_of(peer).unwrap()
        };
        server.set_host_state(Some(host));
        for seq in 1..=90 {
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 1.0, 0.0, false)]));
            server.step();
        }
        let stopped = server.state_of(peer).unwrap().position[2];
        let diameter = 2.0 * server.config.capsule_radius;
        assert!((diameter - 0.01..diameter + 0.12).contains(&stopped), "{stopped}");
        server.set_host_state(None);
        for seq in 91..=180 {
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 1.0, 0.0, false)]));
            server.step();
        }
        assert!(server.state_of(peer).unwrap().position[2] < 0.0);
    }

    #[test]
    fn client_prediction_blocks_on_remote_capsules_and_clears_them_on_disconnect() {
        use crate::net_app::ClientPhase;
        let mut session = NetSession::client("127.0.0.1:29999", "client", identity()).unwrap();
        session.enable_client_predictor();
        session.phase = Some(ClientPhase::Connected);
        let peer = PeerId::new(1);
        session.assigned_peer = Some(peer);

        let mut world = flat_world();
        let mut player = client_system(&mut world);
        player.restore_state(
            Vec3::new(0.0, 0.02, 1.2), Vec3::ZERO, 0.0, true, 0.0, 0.0,
            Some(&mut world),
        ).unwrap();
        let local = state_from_player(peer, 0, &player, &world);
        let remote = PlayerState {
            peer: PeerId::SERVER,
            position: [0.0, 0.02, 0.0],
            ..local
        };
        session.handle_client_player_states(
            PlayerStatesPacket::new(Tick::new(1), vec![local, remote]),
            Instant::now(),
        );
        let walking = input(1.0, 0.0, false, false);
        for _ in 0..90 {
            session.step_local_player(&walking, PLAYER_DT, false, &mut player, Some(&mut world)).unwrap();
        }
        let stopped = player.controller.player.position.z;
        let diameter = 2.0 * player.controller.cfg.capsule_radius;
        assert!((diameter - 0.01..diameter + 0.12).contains(&stopped), "{stopped}");

        session.phase = Some(ClientPhase::Failed);
        session.reset_client_players();
        for _ in 0..90 {
            session.step_local_player(&walking, PLAYER_DT, false, &mut player, Some(&mut world)).unwrap();
        }
        assert!(player.controller.player.position.z < 0.0);
    }

    #[test]
    fn jump_phases_latch_edges_once_across_empty_and_multi_tick_frames() {
        let mut world = flat_world();
        let mut player = client_system(&mut world);
        let mut predictor = ClientPredictor::new();
        predictor.synced = true;
        let tap = PlayerInput { jump: true, jump_release: true, ..Default::default() };
        assert_eq!(predictor.step_frame(&tap, 0., false, &mut player, Some(&mut world)).unwrap(), 0);
        let steps = predictor.step_frame(
            &PlayerInput::default(), 2. * PLAYER_DT, false, &mut player, Some(&mut world),
        ).unwrap();
        assert_eq!(steps, 2);
        let first = input_from_command(&predictor.pending[0]);
        let second = input_from_command(&predictor.pending[1]);
        assert!(first.jump && first.jump_release && !first.jump_held);
        assert!(!second.jump && !second.jump_release && !second.jump_held);
    }

    #[test]
    fn jump_phases_preserve_edge_order_and_expire_on_packet_loss() {
        for (press, held, release) in [
            (true, true, false), (false, true, false), (false, false, true),
            (true, false, true), (true, true, true),
        ] {
            let input = PlayerInput {
                jump: press, jump_held: held, jump_release: release,
                ..PlayerInput::default()
            };
            let command = command_from_input(&input, 0., 0., 1, Tick::new(1));
            let bytes = NetMessage::Input(InputPacket::new(vec![command])).encode_envelope();
            let NetMessage::Input(packet) = NetMessage::decode_envelope(&bytes).unwrap() else {
                panic!("expected input packet");
            };
            let command = packet.commands[0];
            let back = input_from_command(&command);
            assert_eq!((back.jump, back.jump_held, back.jump_release), (press, held, release));
            assert_eq!(is_action_command(&command), press || release);
        }
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        let mut press = wire_cmd(1, 0., 0., true);
        press.buttons = JUMP_HELD;
        server.handle_input(peer, &InputPacket::new(vec![press]));
        let state = server.peers.get_mut(&peer).unwrap();
        let mut take = |tick| next_peer_input(state, tick, &server.config, &mut server.stats).unwrap().0;
        assert!(take(0).jump);
        for _ in 0..INPUT_HOLD_TICKS {
            let gap = take(1);
            assert!(gap.jump_held && !gap.jump && !gap.jump_release);
        }
        assert!(!take(2).jump_held);
        assert!(!state.held_input.jump_held);
    }

    #[test]
    fn jump_phases_coalesce_edges_but_not_stale_held_state() {
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        let mut press = wire_cmd(1, 0., 0., true);
        press.buttons = JUMP_HELD;
        let mut release = wire_cmd(2, 0., 0., false);
        release.buttons = JUMP_RELEASE | 3;
        server.handle_input(peer, &InputPacket::new(vec![press, release]));
        let state = server.peers.get_mut(&peer).unwrap();
        collapse_queue(state, 100, &mut server.stats);
        let cmd = state.queue.front().unwrap();
        assert_eq!(cmd.buttons, JUMP_RELEASE | 3);
        let tap = input_from_command(cmd);
        assert!(tap.jump && tap.jump_release && !tap.jump_held);
    }

    #[test]
    fn batched_server_moves_match_serial_commands_gaps_and_rejoins() {
        let make = || {
            let mut s = server_players();
            for id in 1..=12 {
                s.add_peer(PeerId::new(id)).unwrap();
            }
            // Include committed character colliders, not just the static floor.
            s.world.step(PLAYER_DT);
            s
        };
        let (mut reference, mut batch) = (make(), make());
        for tick in 1..=160 {
            for s in [&mut reference, &mut batch] {
                if tick == 49 {
                    s.remove_peer(PeerId::new(4));
                }
                if tick == 58 {
                    s.add_peer(PeerId::new(4)).unwrap();
                }
                for id in 1..=12 {
                    let peer = PeerId::new(id);
                    if !s.has_peer(peer) || (tick + u32::from(id)) % 9 == 0 || (15..=28).contains(&tick) {
                        continue;
                    }
                    let fwd = if id % 2 == 0 { -1.0 } else { 1.0 };
                    let start = tick * 20;
                    let count = if tick == 33 { 18 } else { 1 };
                    let commands = (start..start + count).map(|seq| {
                        wire_cmd(seq, fwd, 0.5, (seq + u32::from(id)) % 29 == 0)
                    }).collect();
                    s.handle_input(peer, &InputPacket::new(commands));
                }
            }
            reference.step_with_batch(false);
            batch.step_with_batch(true);
            assert_eq!(batch.player_states(), reference.player_states(), "tick {tick}");
            for (id, p) in &batch.peers {
                let r = &reference.peers[id];
                assert_eq!(p.queue, r.queue);
                assert_eq!(p.last_applied_seq, r.last_applied_seq);
                assert_eq!(
                    batch.world.character_resume_state(p.system.character),
                    reference.world.character_resume_state(r.system.character),
                );
            }
            let stable = |mut stats: ServerPlayerStats| {
                stats.step_seconds = 0.0;
                stats.worst_tick_seconds = 0.0;
                stats
            };
            assert_eq!(stable(batch.stats()), stable(reference.stats()));
        }
    }

    #[test]
    fn server_applies_one_command_per_tick_dedupes_and_bounds_queue() {
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        assert!(server.has_peer(peer));
        assert_eq!(server.peer_count(), 1);
        let initial = server.state_of(peer).unwrap();
        assert_eq!(initial.acked_seq, 0);
        assert!(initial.position[1].is_finite());

        let commands: Vec<InputCommand> = (1..=60u32)
            .map(|seq| wire_cmd(seq, 1.0, 0.0, false))
            .collect();
        assert_eq!(server.handle_input(peer, &InputPacket::new(commands.clone())), 60);
        assert_eq!(server.queued_commands(peer), 60);

        server.step_n(10);
        assert_eq!(server.acked_seq(peer), 10, "one command per 60 Hz tick");
        server.step_n(50);
        assert_eq!(server.acked_seq(peer), 60);
        let state = server.state_of(peer).unwrap();
        assert_eq!(state.acked_seq, 60);
        // yaw = 0 walks along -Z.
        assert!(
            state.position[2] < initial.position[2] - 1.0,
            "server player moved forward: {:?} -> {:?}",
            initial.position,
            state.position
        );
        assert!(state.grounded, "player settled on the floor");
        assert!((state.position[0] - initial.position[0]).abs() < 0.05);

        // Redundant resend of the same commands is deduped by seq.
        assert_eq!(server.handle_input(peer, &InputPacket::new(commands.clone())), 0);
        assert_eq!(server.stats().inputs_stale, 60);

        // Queue bound: 200 new commands keep at most MAX_INPUT_QUEUE.
        let many: Vec<InputCommand> = (1000..1200u32)
            .map(|seq| wire_cmd(seq, 1.0, 0.0, false))
            .collect();
        let accepted = server.handle_input(peer, &InputPacket::new(many));
        assert_eq!(accepted, 200);
        assert_eq!(server.queued_commands(peer), MAX_INPUT_QUEUE);
        assert_eq!(server.stats().inputs_dropped, 200 - MAX_INPUT_QUEUE as u64);

        // Malformed axes / NaN values are sanitized on accept.
        let dirty = InputCommand {
            axes: [f32::NAN, 12.0],
            yaw: f32::INFINITY,
            ..wire_cmd(2000, 0.0, 0.0, false)
        };
        assert_eq!(server.handle_input(peer, &InputPacket::new(vec![dirty])), 1);

        // Unknown peer input is ignored.
        assert_eq!(server.handle_input(PeerId::new(9), &InputPacket::new(commands)), 0);

        // Host state is included in the authoritative packet, sorted by peer.
        let host_state = PlayerState {
            gait_phase: None,
            peer: PeerId::new(77), // forced to SERVER by set_host_state
            acked_seq: 0,
            position: [1.0, 0.0, 2.0],
            velocity: [0.0; 3],
            yaw: 0.5,
            pitch: 0.0,
            grounded: true,
            flags: PLAYER_FLAG_ALIVE,
        };
        server.set_host_state(Some(host_state));
        let packet = server.packet();
        assert_eq!(packet.player(PeerId::SERVER).unwrap().position, [1.0, 0.0, 2.0]);
        assert!(packet.player(peer).is_some());
        assert!(packet
            .states
            .windows(2)
            .all(|pair| pair[0].peer.raw() < pair[1].peer.raw()));
        packet.validate().unwrap();

        // Leave despawns the peer.
        server.remove_peer(peer);
        assert!(!server.has_peer(peer));
        assert!(server.state_of(peer).is_none());
        assert!(server.packet().player(peer).is_none());
    }

    #[test]
    fn server_jump_lifts_player_and_lands_back() {
        let mut server = server_players();
        let peer = PeerId::new(2);
        server.add_peer(peer).unwrap();
        // 40 idle commands settle the capsule on the floor.
        let settle: Vec<InputCommand> = (1..=40u32)
            .map(|seq| wire_cmd(seq, 0.0, 0.0, false))
            .collect();
        server.handle_input(peer, &InputPacket::new(settle));
        server.step_n(40);
        let grounded = server.state_of(peer).unwrap();
        assert!(grounded.grounded, "settled before jumping");
        let floor_y = grounded.position[1];

        // Jump on the next command.
        server.handle_input(peer, &InputPacket::new(vec![wire_cmd(41, 0.0, 0.0, true)]));
        server.step_n(1);
        let jump = server.state_of(peer).unwrap();
        assert!(jump.velocity[1] > 1.0, "jump gives upward velocity: {jump:?}");
        let mut apex = jump.position[1];
        for seq in 42..=80u32 {
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 0.0, 0.0, false)]));
            server.step_n(1);
            apex = apex.max(server.state_of(peer).unwrap().position[1]);
        }
        assert!(apex > floor_y + 0.5, "jump apex {apex} above floor {floor_y}");
        let landed = server.state_of(peer).unwrap();
        assert!(landed.grounded, "landed back on the floor: {landed:?}");
        assert!((landed.position[1] - floor_y).abs() < 0.05);
    }

    /// Simulates a lossy/latent transport in memory by feeding encoded envelopes through the
    /// wire codec (so quantization and validation are exercised too).
    #[test]
    fn predictor_converges_under_loss_and_latency() {
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        let mut world = flat_world();
        let mut player = client_system(&mut world);
        let mut predictor = ClientPredictor::new();
        predictor.on_states(&server.packet(), peer);
        assert!(predictor.try_sync(&mut player, Some(&mut world)).unwrap());

        let mut rng = SplitMix64::new(0x22B_2026);
        let loss = 0.25f32;
        let latency_in_ms = 90u64;
        let latency_out_ms = 110u64;
        let tick_ms = 17u64;
        let mut in_flight: Vec<(u64, NetMessage)> = Vec::new();
        let mut states_in_flight: Vec<(u64, NetMessage)> = Vec::new();
        let mut dropped_input = 0u32;
        let mut dropped_states = 0u32;
        let mut max_pending = 0usize;

        let mut deliver_inputs = |in_flight: &mut Vec<(u64, NetMessage)>,
                                  now_ms: u64,
                                  server: &mut ServerPlayers| {
            let mut remaining = Vec::new();
            for (at, message) in in_flight.drain(..) {
                if at <= now_ms {
                    if let NetMessage::Input(packet) = message {
                        server.handle_input(peer, &packet);
                    }
                } else {
                    remaining.push((at, message));
                }
            }
            *in_flight = remaining;
        };
        let mut deliver_states = |states: &mut Vec<(u64, NetMessage)>,
                                  now_ms: u64,
                                  predictor: &mut ClientPredictor| {
            let mut remaining = Vec::new();
            for (at, message) in states.drain(..) {
                if at <= now_ms {
                    if let NetMessage::PlayerStates(packet) = message {
                        predictor.on_states(&packet, peer);
                    }
                } else {
                    remaining.push((at, message));
                }
            }
            *states = remaining;
        };

        let mut server_tick = 0u64;
        for tick in 0..900u64 {
            let now_ms = tick * tick_ms;
            let (fwd, strf, jump) = match tick {
                0..120 => (0.0, 0.0, false),
                120..420 => (1.0, 0.0, false),
                420..600 => (1.0, 0.5, false),
                600..780 => (1.0, 0.0, tick == 600 || tick == 660 || tick == 720),
                _ => (0.0, 0.0, false),
            };
            let run = (120..780).contains(&tick);
            let step_input = input(fwd, strf, run, jump);
            let steps = predictor
                .step_frame(&step_input, PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            assert_eq!(steps, 1, "one fixed step per frame");
            if let Some(packet) = predictor.input_packet(now_ms) {
                let bytes = NetMessage::Input(packet).encode_envelope();
                let decoded = NetMessage::decode_envelope(&bytes).unwrap();
                if rng.chance(loss) {
                    dropped_input += 1;
                } else {
                    in_flight.push((now_ms + latency_in_ms, decoded));
                }
            }
            deliver_inputs(&mut in_flight, now_ms, &mut server);
            server.step();
            server_tick += 1;
            if server_tick % 2 == 0 {
                let bytes = NetMessage::PlayerStates(server.packet()).encode_envelope();
                let decoded = NetMessage::decode_envelope(&bytes).unwrap();
                if rng.chance(loss) {
                    dropped_states += 1;
                } else {
                    states_in_flight.push((now_ms + latency_out_ms, decoded));
                }
            }
            deliver_states(&mut states_in_flight, now_ms, &mut predictor);
            max_pending = max_pending.max(predictor.pending_len());
            assert!(predictor.pending_len() <= MAX_PENDING_COMMANDS);
        }

        assert!(dropped_input > 0, "input loss must be exercised");
        assert!(dropped_states > 0, "state loss must be exercised");
        assert!(
            max_pending <= 32,
            "pending commands stay bounded (latency + a few lost ticks): {max_pending}"
        );
        let stats = predictor.stats();
        assert!(stats.ignored > 0, "ordinary acks are within the ignore threshold: {stats:?}");
        assert_eq!(stats.snapped, 0, "no snap resets under 25% loss: {stats:?}");
        assert!(stats.smoothed <= 2, "at most rare smooth corrections: {stats:?}");
        let server_stats = server.stats();
        // Plan 66 I2: the server keeps stepping physics during a short delivery gap
        // (neutral / briefly held input), so an authoritative update between two input
        // commands may move the capsule by up to about one 60 Hz tick of motion; that is
        // reconciled smoothly, never snapped.
        assert!(
            stats.max_error_m <= PREDICT_IGNORE_M + 0.1,
            "prediction error stays bounded by a gap step: {stats:?} server {server_stats:?}"
        );
        assert!(stats.max_vertical_error_m <= PREDICT_IGNORE_M + 0.01);

        // Drain: stop generating commands, keep delivering until the server caught up.
        let mut now_ms = 900 * tick_ms;
        for _ in 0..160 {
            // Keep resending pending input like a live client (`step_local_player` does this).
            if let Some(packet) = predictor.input_packet(now_ms) {
                let bytes = NetMessage::Input(packet).encode_envelope();
                let decoded = NetMessage::decode_envelope(&bytes).unwrap();
                in_flight.push((now_ms + latency_in_ms, decoded));
            }
            deliver_inputs(&mut in_flight, now_ms, &mut server);
            server.step();
            server_tick += 1;
            now_ms += tick_ms;
            if server_tick % 2 == 0 {
                let bytes = NetMessage::PlayerStates(server.packet()).encode_envelope();
                let decoded = NetMessage::decode_envelope(&bytes).unwrap();
                states_in_flight.push((now_ms + latency_out_ms, decoded));
            }
            deliver_states(&mut states_in_flight, now_ms, &mut predictor);
            // paused frame: runs reconciliation without generating a command
            predictor
                .step_frame(
                    &PlayerInput::default(),
                    PLAYER_DT,
                    true,
                    &mut player,
                    Some(&mut world),
                )
                .unwrap();
        }
        assert_eq!(predictor.pending_len(), 0, "all commands acknowledged");
        let server_state = server.state_of(peer).unwrap();
        let client_pos = player.controller.player.position;
        let error = ((server_state.position[0] - client_pos.x).powi(2)
            + (server_state.position[1] - client_pos.y).powi(2)
            + (server_state.position[2] - client_pos.z).powi(2))
        .sqrt();
        assert!(
            error <= 0.01,
            "client prediction converges to the server state ({error} m): server {:?} client {:?}",
            server_state.position,
            client_pos
        );
        assert_eq!(predictor.stats().snapped, 0);
    }

    fn run_frames(
        world: &mut RapierPhysicsWorld,
        player: &mut PlayerSystem,
        predictor: &mut ClientPredictor,
        frames: usize,
        frame_input: &PlayerInput,
    ) {
        for _ in 0..frames {
            predictor
                .step_frame(frame_input, PLAYER_DT, false, player, Some(world))
                .unwrap();
        }
    }

    #[test]
    fn equal_position_does_not_hide_reversed_velocity_or_changed_support() {
        let (mut world, mut player, mut predictor, peer) = synced_client();
        for (tick, grounded, vertical) in [(1, false, 3.0), (2, false, -3.0), (3, true, 0.0)] {
            let mut auth = state_from_player(peer, 0, &player, &world);
            auth.grounded = grounded;
            auth.velocity[1] = vertical;
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(tick), vec![auth]), peer);
            assert!(predictor.reconcile(&mut player, Some(&mut world)).unwrap());
            let actual = state_from_player(peer, 0, &player, &world);
            assert_eq!(actual.velocity[1], vertical);
            assert_eq!(actual.grounded, grounded);
        }
        predictor.history.clear();
        let mut auth = state_from_player(peer, 0, &player, &world);
        auth.position[0] += 1.0;
        predictor.on_states(&PlayerStatesPacket::new(Tick::new(4), vec![auth]), peer);
        assert!(predictor.reconcile(&mut player, Some(&mut world)).unwrap());
        assert_eq!(player.controller.player.position.x, auth.position[0]);
        assert_eq!(predictor.stats().resyncs, 1);
    }

    #[test]
    fn reconciliation_ignores_small_errors_smooths_medium_and_snaps_large() {
        let peer = PeerId::new(1);
        let forward = input(1.0, 0.0, false, false);

        // ---- small error (2 cm): ignored, pending acked commands pruned -------------------
        {
            let (mut world, mut player, mut predictor, _) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, 60, &forward);
            let sample = predictor
                .history
                .iter()
                .find(|sample| sample.seq == 30)
                .copied()
                .expect("history at seq 30");
            let mut auth = state_from_player(peer, 30, &player, &world);
            auth.position = [sample.position.x + 0.02, sample.position.y, sample.position.z];
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(1), vec![auth]), peer);
            let before = player.controller.player.position;
            predictor
                .step_frame(&PlayerInput::default(), PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            let stats = predictor.stats();
            assert_eq!(stats.ignored, 1, "2 cm error is ignored: {stats:?}");
            assert_eq!(stats.smoothed, 0);
            assert_eq!(stats.snapped, 0);
            assert_eq!(predictor.correction_len(), 0.0);
            assert!(predictor.pending_seqs().iter().all(|&seq| seq > 30));
            // Input keeps driving the movement; no teleport happened.
            assert!(player.controller.player.position.z < before.z - 0.05);
        }

        // ---- medium error (0.5 m): smooth correction converges, never snaps ----------------
        {
            let (mut world, mut player, mut predictor, _) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, 60, &forward);
            // Reference run without error for the same total frames (60 fwd + 61 idle).
            let (mut ref_world, mut ref_player, mut ref_predictor, _) = synced_client();
            run_frames(&mut ref_world, &mut ref_player, &mut ref_predictor, 60, &forward);
            run_frames(
                &mut ref_world,
                &mut ref_player,
                &mut ref_predictor,
                61,
                &PlayerInput::default(),
            );

            let sample = predictor
                .history
                .iter()
                .find(|sample| sample.seq == 30)
                .copied()
                .unwrap();
            let mut auth = state_from_player(peer, 30, &player, &world);
            auth.position = [sample.position.x + 0.5, sample.position.y, sample.position.z];
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(1), vec![auth]), peer);
            predictor
                .step_frame(&PlayerInput::default(), PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            let stats = predictor.stats();
            assert_eq!(stats.smoothed, 1, "0.5 m error is smoothed: {stats:?}");
            assert_eq!(stats.snapped, 0);
            assert_eq!(stats.ignored, 0);
            assert!(predictor.correction_len() > 0.2, "residual pending");
            run_frames(
                &mut world,
                &mut player,
                &mut predictor,
                60,
                &PlayerInput::default(),
            );
            assert_eq!(predictor.correction_len(), 0.0, "residual decayed to zero");
            assert_eq!(predictor.stats().snapped, 0);
            let expected = ref_player.controller.player.position + Vec3::new(0.5, 0.0, 0.0);
            let error = (player.controller.player.position - expected).length();
            assert!(
                error <= 0.06,
                "smooth correction converges to the authoritative offset ({error} m): got {:?}, expected {:?}",
                player.controller.player.position,
                expected
            );
        }

        // ---- large error (3 m): snap + replay of unacknowledged commands -------------------
        {
            let (mut world, mut player, mut predictor, _) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, 60, &forward);
            let (mut ref_world, mut ref_player, mut ref_predictor, _) = synced_client();
            run_frames(&mut ref_world, &mut ref_player, &mut ref_predictor, 60, &forward);
            ref_predictor
                .step_frame(&PlayerInput::default(), PLAYER_DT, false, &mut ref_player, Some(&mut ref_world))
                .unwrap();

            let sample = predictor
                .history
                .iter()
                .find(|sample| sample.seq == 30)
                .copied()
                .unwrap();
            let mut auth = state_from_player(peer, 30, &player, &world);
            auth.position = [sample.position.x + 3.0, sample.position.y, sample.position.z];
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(2), vec![auth]), peer);
            predictor
                .step_frame(&PlayerInput::default(), PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            let stats = predictor.stats();
            assert_eq!(stats.snapped, 1, "3 m error snaps: {stats:?}");
            assert_eq!(stats.smoothed, 0);
            assert_eq!(stats.replay_steps, 30, "pending commands 31..60 replayed");
            assert_eq!(
                player.controller.gait_cycles,
                ref_player.controller.gait_cycles,
                "position correction and replay must not replay visible foot contacts"
            );
            assert_eq!(predictor.correction_len(), 0.0);
            let expected = ref_player.controller.player.position + Vec3::new(3.0, 0.0, 0.0);
            let error = (player.controller.player.position - expected).length();
            assert!(
                error <= 0.15,
                "snap + replay lands on the authoritative trajectory ({error} m): got {:?}, expected {:?}",
                player.controller.player.position,
                expected
            );
            // Still synced and responsive afterwards.
            let before = player.controller.player.position;
            run_frames(&mut world, &mut player, &mut predictor, 30, &forward);
            assert!(
                (player.controller.player.position - before).length() > 0.5,
                "player moves normally after the snap"
            );
        }
    }

    #[test]
    fn predictor_matches_offline_apply_frame_and_is_idle_until_synced() {
        // An unsynchronized predictor never steps the player (the app falls back to offline).
        let mut world = flat_world();
        let mut player = client_system(&mut world);
        let mut idle = ClientPredictor::new();
        let before = player.controller.player.position;
        assert_eq!(
            idle.step_frame(&input(1.0, 0.0, false, false), PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap(),
            0
        );
        assert_eq!(player.controller.player.position, before);
        assert!(!idle.is_synced());

        // Predictor stepping == offline `PlayerSystem::apply_frame` for the same input frames.
        let (mut pworld, mut pplayer, mut predictor, _) = synced_client();
        let mut oworld = flat_world();
        let mut oplayer = client_system(&mut oworld);
        let dt = 1.0 / 60.0;
        for frame in 0..240u64 {
            let frame_input = if frame < 60 {
                input(1.0, 0.0, false, false)
            } else if frame == 60 {
                input(1.0, 0.0, true, true)
            } else if frame < 180 {
                input(1.0, 0.5, true, false)
            } else {
                PlayerInput::default()
            };
            let offline_steps = oplayer
                .apply_frame(&frame_input, dt, false, Some(&mut oworld))
                .unwrap();
            let predicted_steps = predictor
                .step_frame(&frame_input, dt, false, &mut pplayer, Some(&mut pworld))
                .unwrap();
            assert_eq!(offline_steps, predicted_steps, "frame {frame}");
        }
        let diff = (oplayer.controller.player.position - pplayer.controller.player.position).length();
        assert!(
            diff <= 0.02,
            "prediction parity with offline movement: {diff} m (offline {:?}, predicted {:?})",
            oplayer.controller.player.position,
            pplayer.controller.player.position
        );
    }

    fn remote_state(peer: PeerId, x: f32, vx: f32, yaw: f32) -> PlayerState {
        PlayerState {
            gait_phase: None,
            peer,
            acked_seq: 0,
            position: [x, 0.0, 0.0],
            velocity: [vx, 0.0, 0.0],
            yaw,
            pitch: 0.0,
            grounded: true,
            flags: PLAYER_FLAG_ALIVE | PLAYER_FLAG_GROUNDED,
        }
    }

    fn player_packet(tick: u64, states: Vec<PlayerState>) -> PlayerStatesPacket {
        PlayerStatesPacket::new(Tick::new(tick), states)
    }

    #[test]
    fn server_gait_phase_tracks_grounded_travel_and_freezes_at_takeoff() {
        let mut server = server_players();
        let peer = PeerId::FIRST_CLIENT;
        server.add_peer(peer).unwrap();
        server.step_n(6);
        for seq in 1..=30 {
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 1.0, 0.0, false)]));
            server.step();
        }
        let moving = server.state_of(peer).unwrap();
        assert!(moving.grounded);
        let phase = moving.gait_phase.expect("server publishes authoritative gait");
        assert!(phase > 0);
        let bytes = NetMessage::PlayerStates(server.packet()).encode_envelope();
        let NetMessage::PlayerStates(packet) = NetMessage::decode_envelope(&bytes).unwrap() else {
            panic!("expected authoritative player packet");
        };
        let mut late_client = RemotePlayers::new();
        late_client.on_states(&packet, PeerId::NONE, 1000);
        assert_eq!(
            late_client.sample(peer, 1000).unwrap().gait_phase,
            Some(phase_from_units(f64::from(phase))),
        );
        server.handle_input(peer, &InputPacket::new(vec![wire_cmd(31, 1.0, 0.0, true)]));
        server.step();
        let jumping = server.state_of(peer).unwrap();
        assert!(!jumping.grounded);
        assert_eq!(jumping.gait_phase, Some(phase));
    }

    #[test]
    fn remote_gait_wraps_through_loss_and_does_not_extrapolate_in_air() {
        let mut players = RemotePlayers::new();
        let peer = PeerId::FIRST_CLIENT;
        let mut state = remote_state(peer, 0.0, 1.0, 0.0);
        state.gait_phase = Some(encode_gait_phase(65_535.875));
        players.on_states(&player_packet(1, vec![state]), PeerId::SERVER, 0);
        state.position[0] = 0.2;
        state.gait_phase = Some(encode_gait_phase(65_536.125));
        players.on_states(&player_packet(16, vec![state]), PeerId::SERVER, 250);
        // The intermediate packets are missing. Both normal cycle wrap and
        // counter wrap travel forward through zero at the same sample.
        assert_eq!(players.sample(peer, 225).unwrap().gait_phase, Some(0.0));
        assert_eq!(players.sample(peer, 400).unwrap().gait_phase, Some(0.175));
        assert_eq!(players.sample(peer, 5000).unwrap().gait_phase, Some(0.375));

        state.grounded = false;
        players.on_states(&player_packet(19, vec![state]), PeerId::SERVER, 300);
        assert_eq!(players.sample(peer, 500).unwrap().gait_phase, Some(0.125));

        // A new connection can reuse the same peer id and start a fresh phase.
        state.flags |= 4;
        state.grounded = true;
        state.gait_phase = Some(0);
        players.on_states(&player_packet(22, vec![state]), PeerId::SERVER, 350);
        assert_eq!(players.sample(peer, 350).unwrap().gait_phase, Some(0.0));
    }

    #[test]
    fn remote_players_interpolate_and_bound_extrapolation() {
        let local = PeerId::new(1);
        let remote = PeerId::new(2);
        let mut players = RemotePlayers::new();
        assert!(players.is_empty());

        // Samples arrive every 100 ms: x = 0, 1, 2 m at 2 m/s.
        players.on_states(
            &player_packet(1, vec![remote_state(local, 0.0, 0.0, 0.0), remote_state(remote, 0.0, 2.0, 3.0)]),
            local,
            0,
        );
        players.on_states(
            &player_packet(2, vec![remote_state(local, 0.0, 0.0, 0.0), remote_state(remote, 1.0, 2.0, -3.0)]),
            local,
            100,
        );
        players.on_states(
            &player_packet(3, vec![remote_state(local, 0.0, 0.0, 0.0), remote_state(remote, 2.0, 2.0, -3.0)]),
            local,
            200,
        );
        assert_eq!(players.len(), 1);
        assert_eq!(players.buffered_samples(), 3);
        assert!(players.contains(remote));
        assert!(!players.contains(local), "local peer is never a remote actor");

        // Interpolation at now - 100 ms: now 250 -> target 150 -> between samples at 100/200.
        let mid = players.sample(remote, 250).unwrap();
        assert!((mid.position[0] - 1.5).abs() < 1e-4, "interpolated x {}", mid.position[0]);
        assert_eq!(mid.extrapolated_ms, 0.0);
        assert!((mid.ground_m - 1.5).abs() < 1e-5);
        assert!(!mid.is_extrapolated());
        // Yaw interpolation takes the short way across the ±pi seam.
        assert!(mid.yaw.abs() > 2.9, "yaw across the seam: {}", mid.yaw);

        // Early sample (now 50 -> target 0, at the first sample): first sample held.
        let early = players.sample(remote, 50).unwrap();
        assert!((early.position[0] - 0.0).abs() < 1e-4);

        // Extrapolation: now 350 -> target 250, newest sample at 200 -> 50 ms extrapolated.
        let extrap = players.sample(remote, 350).unwrap();
        assert!((extrap.extrapolated_ms - 50.0).abs() < 1e-3, "{extrap:?}");
        assert!((extrap.ground_m - 2.1).abs() < 1e-4);
        assert!((extrap.position[0] - 2.1).abs() < 1e-3, "x {}", extrap.position[0]);

        // Bound: at now 900 the target is 800 (600 ms past the newest sample) but extrapolation
        // is capped at 250 ms -> x = 2 + 2 * 0.25 = 2.5.
        let bounded = players.sample(remote, 900).unwrap();
        assert!((bounded.extrapolated_ms - MAX_EXTRAPOLATION_MS).abs() < 1e-3);
        assert!((bounded.position[0] - 2.5).abs() < 1e-3, "x {}", bounded.position[0]);

        // Speed clamp: an absurd velocity is limited to EXTRAP_MAX_SPEED.
        players.on_states(
            &player_packet(4, vec![remote_state(remote, 2.0, 1000.0, 0.0)]),
            local,
            400,
        );
        let clamped = players.sample(remote, 750).unwrap(); // target 650 -> 250 ms past 400
        assert!((clamped.extrapolated_ms - MAX_EXTRAPOLATION_MS).abs() < 1e-3);
        assert!(
            (clamped.position[0] - (2.0 + EXTRAP_MAX_SPEED * 0.25)).abs() < 1e-2,
            "clamped extrapolation x {}",
            clamped.position[0]
        );
        // `views` lists every tracked peer.
        assert_eq!(players.views(250).len(), 1);
    }

    #[test]
    fn reused_slot_does_not_interpolate_across_missing_leave_packet() {
        let mut players = RemotePlayers::new();
        let peer = PeerId::FIRST_CLIENT;
        let mut state = remote_state(peer, 1.0, 0.0, 0.0);
        state.flags |= 4;
        players.on_states(&player_packet(1, vec![state]), PeerId::SERVER, 0);
        state.flags ^= 4 | 8;
        state.position[0] = 1.5;
        let update = players.on_states(&player_packet(3, vec![state]), PeerId::SERVER, 60);
        assert_eq!(update.despawned, vec![peer]);
        assert_eq!(update.spawned, vec![peer]);
        assert_eq!(players.buffered_samples(), 1);
        assert_eq!(players.sample(peer, 65).unwrap().position[0], 1.5);
    }

    #[test]
    fn remote_players_spawn_despawn_and_ignore_stale_ticks() {
        let local = PeerId::new(1);
        let a = PeerId::new(2);
        let b = PeerId::new(3);
        let mut players = RemotePlayers::new();
        let update = players.on_states(
            &player_packet(10, vec![remote_state(local, 0.0, 0.0, 0.0), remote_state(a, 1.0, 0.0, 0.0)]),
            local,
            0,
        );
        assert_eq!(update.spawned, vec![a]);
        assert!(update.despawned.is_empty());
        assert_eq!(update.updated, 1, "local peer skipped");

        // New peer B spawns.
        let update = players.on_states(
            &player_packet(
                11,
                vec![
                    remote_state(local, 0.0, 0.0, 0.0),
                    remote_state(a, 1.5, 0.0, 0.0),
                    remote_state(b, 4.0, 0.0, 0.0),
                ],
            ),
            local,
            50,
        );
        assert_eq!(update.spawned, vec![b]);
        assert_eq!(update.updated, 2);
        assert_eq!(players.len(), 2);

        // Stale / duplicate tick is ignored entirely.
        let stale = players.on_states(
            &player_packet(11, vec![remote_state(local, 0.0, 0.0, 0.0)]),
            local,
            60,
        );
        assert!(stale.is_empty());
        assert_eq!(players.len(), 2);

        // A leaves: despawned on the next newer packet.
        let update = players.on_states(
            &player_packet(12, vec![remote_state(local, 0.0, 0.0, 0.0), remote_state(b, 4.5, 0.0, 0.0)]),
            local,
            100,
        );
        assert_eq!(update.despawned, vec![a]);
        assert!(update.spawned.is_empty());
        assert!(!players.contains(a));
        assert!(players.contains(b));
        assert_eq!(players.despawned_total(), 1);
        assert_eq!(players.spawned_total(), 2);
        assert_eq!(players.last_tick(), Tick::new(12));
        // Buffer stays bounded by REMOTE_SAMPLES.
        for tick in 13..20u64 {
            players.on_states(
                &player_packet(tick, vec![remote_state(b, 4.5 + tick as f32 * 0.1, 1.0, 0.0)]),
                local,
                100 + tick * 10,
            );
        }
        assert_eq!(players.buffered_samples(), REMOTE_SAMPLES);

        // Clearing drops everything (disconnect).
        players.clear();
        assert!(players.is_empty());
        assert!(!players.contains(b));
    }

    // ---- real loopback UDP integration ------------------------------------------------

    fn loopback_addr(host: &NetSession) -> String {
        host.local_addr()
            .expect("host local address")
            .replace("0.0.0.0", "127.0.0.1")
    }

    fn identity() -> LevelIdentity {
        LevelIdentity {
            name: "factory".to_owned(),
            configs_hash: 0x1111_2222_3333_4444,
            geom_hash: 0x5555_6666_7777_8888,
            cform_hash: 0x9999_aaaa_bbbb_cccc,
            manifest_version: gwe_configs::manifest::MANIFEST_VERSION,
            manifest_hash: 0xdddd_eeee_ffff_0001,
        }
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

    fn auto_input(frame: u64) -> PlayerInput {
        PlayerInput {
            forward: 1.0,
            strafe: if frame % 97 > 60 { 0.5 } else { 0.0 },
            run: true,
            sprint: false,
            jump: frame % 180 == 30,
            jump_held: frame % 180 == 30,
            jump_release: false,
        }
    }

    #[test]
    fn loopback_two_clients_move_and_see_each_other() {
        let identity = identity();
        let mut host = NetSession::host(0, 4, "Host", identity.clone()).expect("host");
        host.install_server_players(server_players()).expect("server players");
        let addr = loopback_addr(&host);
        let mut client_a = NetSession::client(&addr, "ClientA", identity.clone()).expect("client a");
        let mut client_b = NetSession::client(&addr, "ClientB", identity).expect("client b");
        client_a.enable_client_predictor();
        client_b.enable_client_predictor();

        let joined = pump_until(
            &mut host,
            &mut [&mut client_a, &mut client_b],
            |host, clients| host.joined_count() == 2 && clients.iter().all(|c| c.is_connected()),
        );
        assert!(joined, "both loopback clients must join");
        let peer_a = client_a.assigned_peer().expect("peer a");
        let peer_b = client_b.assigned_peer().expect("peer b");
        let server = host.server_players().expect("server player simulation");
        assert!(server.has_peer(peer_a) && server.has_peer(peer_b));
        let start_a = server.state_of(peer_a).unwrap().position;
        let start_b = server.state_of(peer_b).unwrap().position;

        let mut world_a = flat_world();
        let mut player_a = client_system(&mut world_a);
        let mut world_b = flat_world();
        let mut player_b = client_system(&mut world_b);

        let host_bytes_before = host.transport.stats().bytes_sent;
        let host_bytes_recv_before = host.transport.stats().bytes_recv;
        let started = Instant::now();
        for step in 0..240u64 {
            host.poll();
            host.host_step_players(1);
            client_a.poll();
            client_a
                .step_local_player(&auto_input(step), PLAYER_DT, false, &mut player_a, Some(&mut world_a))
                .expect("client a step");
            client_b.poll();
            client_b
                .step_local_player(&auto_input(step + 40), PLAYER_DT, false, &mut player_b, Some(&mut world_b))
                .expect("client b step");
            host.poll();
            if step % 4 == 0 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        // Drain: keep polling and ticking the server while clients stop producing input.
        for _ in 0..60 {
            host.poll();
            host.host_step_players(1);
            client_a.poll();
            client_a
                .step_local_player(&PlayerInput::default(), PLAYER_DT, true, &mut player_a, Some(&mut world_a))
                .expect("client a drain");
            client_b.poll();
            client_b
                .step_local_player(&PlayerInput::default(), PLAYER_DT, true, &mut player_b, Some(&mut world_b))
                .expect("client b drain");
            std::thread::sleep(Duration::from_millis(1));
        }
        let elapsed = started.elapsed().as_secs_f64();

        let server = host.server_players().expect("server player simulation");
        let state_a = server.state_of(peer_a).unwrap();
        let state_b = server.state_of(peer_b).unwrap();
        assert!(state_a.acked_seq > 150, "server applied commands for A: {}", state_a.acked_seq);
        assert!(state_b.acked_seq > 150, "server applied commands for B: {}", state_b.acked_seq);
        let moved_a = ((state_a.position[0] - start_a[0]).powi(2)
            + (state_a.position[2] - start_a[2]).powi(2))
        .sqrt();
        let moved_b = ((state_b.position[0] - start_b[0]).powi(2)
            + (state_b.position[2] - start_b[2]).powi(2))
        .sqrt();
        assert!(moved_a > 1.0, "server A moved {moved_a} m");
        assert!(moved_b > 1.0, "server B moved {moved_b} m");

        let stats_a = client_a.predictor_stats().expect("predictor a");
        let stats_b = client_b.predictor_stats().expect("predictor b");
        for (name, stats) in [("A", stats_a), ("B", stats_b)] {
            assert!(stats.acks_received > 50, "{name} acks {}", stats.acks_received);
            assert_eq!(stats.snapped, 0, "{name} snapped: {stats:?}");
            assert!(
                stats.max_error_m <= 0.5,
                "{name} prediction error bounded (gap-continuation steps reconciled): {stats:?}"
            );
        }
        assert!(client_a.predictor().unwrap().pending_len() <= 16);
        // Clients see each other (remote player list) and the interpolated views are finite.
        assert!(
            client_a.remote_players().contains(peer_b),
            "client A sees B: {:?}",
            client_a.remote_players().peers().collect::<Vec<_>>()
        );
        assert!(
            client_b.remote_players().contains(peer_a),
            "client B sees A: {:?}",
            client_b.remote_players().peers().collect::<Vec<_>>()
        );
        let views_a = client_a.remote_views(client_a.session_ms());
        assert_eq!(views_a.len(), 1);
        assert_eq!(views_a[0].peer, peer_b);
        assert!(views_a[0].position.iter().all(|v| v.is_finite()));

        let host_bytes = host.transport.stats().bytes_sent - host_bytes_before;
        let host_recv = host.transport.stats().bytes_recv - host_bytes_recv_before;
        let server_stats = host.server_player_stats().unwrap();
        println!(
            "net players loopback (2 clients, 240 ticks + drain over {:.2} s): \
             host tx {} bytes rx {} bytes ({:.1} KB/s tx total), \
             server player ticks {} avg {:.1} us/tick worst {:.1} us, \
             Acks A {} err {:.3} m ign {} smooth {} snap {} (reconcile {:.2} us/ack), \
             Acks B {} err {:.3} m ign {} smooth {} snap {} | A moved {:.2} m, B moved {:.2} m",
            elapsed,
            host_bytes,
            host_recv,
            host_bytes as f64 / elapsed.max(1e-3) / 1024.0,
            server_stats.ticks,
            server_stats.avg_tick_us(),
            server_stats.worst_tick_seconds * 1e6,
            stats_a.acks_received,
            stats_a.max_error_m,
            stats_a.ignored,
            stats_a.smoothed,
            stats_a.snapped,
            stats_a.avg_reconcile_us(),
            stats_b.acks_received,
            stats_b.max_error_m,
            stats_b.ignored,
            stats_b.smoothed,
            stats_b.snapped,
            moved_a,
            moved_b,
        );

        // Leave: B disconnects -> despawned from A's remote player list and from the server.
        client_b.shutdown();
        let despawned = pump_until(&mut host, &mut [&mut client_a], |host, clients| {
            !host.server_players().unwrap().has_peer(peer_b)
                && !clients[0].remote_players().contains(peer_b)
        });
        assert!(despawned, "client B despawns on A and on the server");
        assert!(client_a.remote_players().despawned_total() >= 1);

        client_a.shutdown();
        host.shutdown();
    }

    // ---- S1: capsule release on final peer removal ------------------------------------

    /// Release accounting of the shared player world: `(characters, colliders, bodies)`.
    fn world_counts(server: &ServerPlayers) -> (u32, u32, usize) {
        let stats = server.world().stats();
        (
            stats.characters,
            stats.colliders,
            server.world().body_count(),
        )
    }

    #[test]
    fn join_leave_cycles_release_characters_and_colliders() {
        let mut server = server_players();
        // Flat floor only: 1 static body, 1 collider, no characters.
        assert_eq!(world_counts(&server), (0, 1, 1));

        // Sequential join/leave cycles: every leave frees the capsule and its body.
        for cycle in 0..8u16 {
            let peer = PeerId::new(cycle + 1);
            server.add_peer(peer).unwrap();
            assert!(server.has_peer(peer));
            assert_eq!(
                world_counts(&server),
                (1, 2, 1),
                "cycle {cycle}: spawned capsule"
            );
            server.step_n(3);
            assert!(server.remove_peer(peer), "cycle {cycle}: first removal");
            assert!(!server.has_peer(peer));
            assert_eq!(
                world_counts(&server),
                (0, 1, 1),
                "cycle {cycle}: leaked capsule"
            );
            // Repeating removal of the same (already gone) peer is safe and changes nothing.
            assert!(!server.remove_peer(peer), "cycle {cycle}: second removal");
            assert_eq!(
                world_counts(&server),
                (0, 1, 1),
                "cycle {cycle}: double removal mutated the world"
            );
            assert!(!server.remove_peer(PeerId::new(999)), "unknown peer removal");
        }

        // Several concurrent peers release all their capsules on leave.
        let peers = [PeerId::new(1), PeerId::new(2), PeerId::new(3)];
        for &peer in &peers {
            server.add_peer(peer).unwrap();
        }
        assert_eq!(server.peer_count(), peers.len());
        assert_eq!(world_counts(&server), (3, 4, 1), "three capsules spawned");
        for &peer in &peers {
            assert!(server.remove_peer(peer));
        }
        assert_eq!(server.peer_count(), 0);
        assert_eq!(world_counts(&server), (0, 1, 1), "concurrent peers released");
    }

    #[test]
    fn move_peer_preserves_the_character_and_capsule() {
        let mut server = server_players();
        let old = PeerId::new(1);
        let new = PeerId::new(0x8002);
        server.add_peer(old).unwrap();
        // Move the capsule forward so the preserved state is distinguishable from spawn.
        let commands: Vec<InputCommand> = (1..=30u32)
            .map(|seq| wire_cmd(seq, 1.0, 0.0, false))
            .collect();
        assert_eq!(server.handle_input(old, &InputPacket::new(commands)), 30);
        server.step_n(30);
        let before_state = server.state_of(old).unwrap();
        assert_eq!(before_state.acked_seq, 30);
        let moved_before = before_state.position;
        assert_eq!(world_counts(&server), (1, 2, 1));

        // Reconnect/resume: the peer entry (controller + capsule) is re-keyed, not dropped.
        assert!(server.move_peer(old, new), "move_peer to a new peer id");
        assert!(!server.has_peer(old));
        assert!(server.has_peer(new));
        let after_move = server.state_of(new).unwrap();
        assert_eq!(after_move.peer, new);
        assert_eq!(after_move.position, moved_before, "state moved with the peer");
        assert_eq!(
            world_counts(&server),
            (1, 2, 1),
            "move_peer keeps exactly one capsule"
        );

        // The same capsule keeps simulating under the new peer id.
        let more: Vec<InputCommand> = (31..=60u32)
            .map(|seq| wire_cmd(seq, 1.0, 0.0, false))
            .collect();
        assert_eq!(server.handle_input(new, &InputPacket::new(more)), 30);
        server.step_n(30);
        let after_steps = server.state_of(new).unwrap();
        assert_eq!(
            after_steps.acked_seq, 60,
            "same controller applied commands after move_peer"
        );
        assert!(
            after_steps.position[2] < moved_before[2] - 0.5,
            "capsule moved forward under the new peer id: {:?} -> {:?}",
            moved_before,
            after_steps.position
        );
        assert_eq!(
            world_counts(&server),
            (1, 2, 1),
            "still exactly one capsule"
        );

        // Final removal releases it.
        assert!(server.remove_peer(new));
        assert!(!server.has_peer(new));
        assert_eq!(world_counts(&server), (0, 1, 1), "capsule released on leave");
    }

    // ---- C6: spawn slot reservation (same tick joins, leave, restore) ---------

    fn peer_spawn_position(server: &ServerPlayers, peer: PeerId) -> [f32; 3] {
        server.state_of(peer).expect("peer state").position
    }

    fn horizontal_distance(a: [f32; 3], b: [f32; 3]) -> f32 {
        ((a[0] - b[0]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
    }

    #[test]
    fn peers_joining_in_the_same_tick_get_different_spawn_slots() {
        let mut server = server_players();
        let a = PeerId::new(1);
        let b = PeerId::new(2);
        server.add_peer(a).unwrap();
        server.add_peer(b).unwrap();
        let pa = peer_spawn_position(&server, a);
        let pb = peer_spawn_position(&server, b);
        let sep = horizontal_distance(pa, pb);
        println!("same-tick spawn: peer a {pa:?}, peer b {pb:?} ({sep:.2} m apart)");
        let min_sep = 2.0 * server.config().capsule_radius + 0.08 - 1.0e-3;
        assert!(
            sep >= min_sep,
            "two peers spawned in the same tick overlap: {sep:.3} m apart (min {min_sep:.3})"
        );
        // Both capsules rest at the spawn gap above the flat floor.
        for p in [pa, pb] {
            assert!(
                p[1] > 0.0 && p[1] < 0.1,
                "peer spawn is not resting on the floor: {p:?}"
            );
        }
    }

    #[test]
    fn leaving_frees_the_spawn_slot_for_the_next_peer() {
        let mut server = server_players();
        let first = PeerId::new(1);
        let second = PeerId::new(2);
        server.add_peer(first).unwrap();
        let slot = peer_spawn_position(&server, first);
        server.add_peer(second).unwrap();
        assert_ne!(peer_spawn_position(&server, second), slot);
        assert!(server.remove_peer(first));
        let third = PeerId::new(3);
        server.add_peer(third).unwrap();
        assert_eq!(
            peer_spawn_position(&server, third),
            slot,
            "a peer joining after the leave takes the freed spawn slot"
        );
    }

    #[test]
    fn restore_state_keeps_the_saved_pose_without_spawn_search() {
        use crate::net_app::server_save::{SavedPeer, SavedPlayers};
        let mut server = server_players();
        let peer = PeerId::new(1);
        // Far from the focus spawn (0, 0.05, 0): a restore must not run the
        // search from the focus and move the player back.
        let saved_feet = [12.0f32, 0.05, -7.0];
        let saved = SavedPlayers {
            tick: 42,
            host: None,
            peers: vec![SavedPeer {
                peer,
                state: PlayerState {
                    gait_phase: None,
                    peer,
                    acked_seq: 7,
                    position: saved_feet,
                    velocity: [0.0, 0.0, 0.0],
                    yaw: 0.75,
                    pitch: -0.1,
                    grounded: true,
                    flags: 0,
                },
                last_accepted_seq: Some(7),
                last_applied_seq: 7,
                commands_applied: 7,
                queue: Vec::new(),
            }],
        };
        server.restore_state(&saved).expect("saved pose restores");
        assert_eq!(
            peer_spawn_position(&server, peer),
            saved_feet,
            "the restored pose must not be moved by a spawn search"
        );
        assert_eq!(server.tick(), 42);
        // The restored slot is reserved: a fresh peer does not take it.
        let other = PeerId::new(2);
        server.add_peer(other).unwrap();
        let other_pos = peer_spawn_position(&server, other);
        assert!(
            horizontal_distance(other_pos, saved_feet) >= 0.78 - 1.0e-3,
            "fresh peer spawned on the restored slot: {other_pos:?} vs {saved_feet:?}"
        );

        // A saved pose whose capsule overlaps a solid is reported, not moved.
        let mut world = flat_world();
        world
            .add_body(
                &BodyDesc::static_body(ColliderShape::cuboid(1.0, 1.0, 1.0))
                    .at(PVec3::new(12.0, 1.0, -7.0))
                    .with_material(0.9, 0.0),
            )
            .unwrap();
        world.step(PLAYER_DT);
        let mut blocked = ServerPlayers::from_world(
            world,
            PlayerConfig::default(),
            test_focus(),
            FoliageField::empty(),
            WaterField::default(),
        );
        let err = blocked
            .restore_state(&saved)
            .expect_err("an overlapping saved pose must be reported");
        assert!(err.contains("overlaps"), "unexpected error: {err}");
    }

    // ---- plan 66 C2: input stream continuation and u32 wrap -----------------------------

    #[test]
    fn seq_ordering_is_wrap_safe() {
        assert!(seq_after(2, 1));
        assert!(!seq_after(1, 1));
        assert!(!seq_after(1, 2));
        // Crossing u32::MAX: 1 is newer than u32::MAX (0 is skipped by `seq_next`).
        assert_eq!(seq_next(u32::MAX), 1);
        assert!(seq_after(1, u32::MAX));
        assert!(seq_after(0x7FFF_FFFE, u32::MAX));
        assert!(!seq_after(0x8000_0000, u32::MAX));
        assert!(!seq_after(u32::MAX, 1));
        assert!(seq_at_or_before(u32::MAX, u32::MAX));
        assert!(seq_at_or_before(5, 6));
        assert!(!seq_at_or_before(7, 6));
        let mut last = u32::MAX - 2;
        for _ in 0..6 {
            let next = seq_next(last);
            assert!(seq_after(next, last), "{next} after {last}");
            last = next;
        }
        assert_eq!(last, 4, "u32::MAX-2 + 6 commands wraps through 0 to 4");
    }

    fn commands_packet(seqs: impl IntoIterator<Item = u32>) -> InputPacket {
        InputPacket::new(seqs.into_iter().map(|seq| wire_cmd(seq, 1.0, 0.0, false)).collect())
    }

    #[test]
    fn resume_input_stream_discards_the_unapplied_queue_and_reports_boundaries() {
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        // 3600 commands accepted over the connection (redundant resend: repeats are stale).
        let mut accepted = 0usize;
        for chunk in (1..=3600u32).collect::<Vec<_>>().chunks(32) {
            accepted += server.handle_input(peer, &commands_packet(chunk.iter().copied()));
        }
        assert_eq!(accepted, 3600);
        assert_eq!(server.accepted_seq(peer), Some(3600));
        // Apply 10 ticks: applied boundary moves, the rest stays queued.
        server.step_n(10);
        let applied = server.acked_seq(peer);
        assert_eq!(applied, 3537 + 9, "queue holds the newest 64 commands (3537..=3600)");
        let queued = server.queued_commands(peer);
        assert_eq!(queued, MAX_INPUT_QUEUE - 10, "bounded queue keeps the unapplied tail");

        let boundary = server.resume_input_stream(peer).expect("known peer");
        assert_eq!(boundary.applied_seq, applied);
        assert_eq!(boundary.accepted_seq, 3600);
        assert_eq!(boundary.dropped_queued, queued);
        assert_eq!(server.queued_commands(peer), 0, "queue discarded on resume");
        // The accepted boundary now equals the applied boundary reported in PlayerState.
        assert_eq!(server.accepted_seq(peer), Some(applied));
        assert_eq!(server.state_of(peer).unwrap().acked_seq, applied);
        // Only the first commands after the boundary are accepted; older numbers are stale.
        assert_eq!(
            server.handle_input(peer, &commands_packet([applied + 1, applied + 2])),
            2
        );
        assert_eq!(
            server.handle_input(peer, &commands_packet([applied, applied + 1, 5])),
            0
        );
        assert_eq!(server.stats().inputs_stale, 3, "only the three replays are stale");
        // The first new command is the one executed by the next authoritative tick.
        server.step();
        assert_eq!(server.acked_seq(peer), applied + 1);
        assert_eq!(server.queued_commands(peer), 1);
    }

    #[test]
    fn resume_input_stream_after_thousands_of_commands_lets_the_first_new_command_run() {
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        // Simulate thousands of already applied commands: feed and step 3600 commands.
        let mut applied = 0u32;
        for seq in 1..=3600u32 {
            assert_eq!(
                server.handle_input(peer, &commands_packet([seq])),
                1,
                "command {seq} accepted before the resume"
            );
            server.step();
            applied = seq;
        }
        assert_eq!(applied, 3600);
        assert_eq!(server.acked_seq(peer), 3600);
        assert_eq!(server.accepted_seq(peer), Some(3600));
        let boundary = server.resume_input_stream(peer).expect("known peer");
        assert_eq!((boundary.applied_seq, boundary.accepted_seq, boundary.dropped_queued), (3600, 3600, 0));
        // The old numbering cannot be replayed (stale), the continued one runs.
        assert_eq!(server.handle_input(peer, &commands_packet([1, 100, 3600])), 0);
        assert_eq!(server.handle_input(peer, &commands_packet([3601])), 1);
        server.step();
        assert_eq!(server.acked_seq(peer), 3601, "first new command applied after sync");
    }

    #[test]
    fn resumed_client_predictor_continues_next_seq_from_the_acknowledged_boundary() {
        let peer = PeerId::new(7);
        // A brand new predictor (returning client) synced against the resumed session:
        // the authoritative state carries the applied boundary (3600).
        for (boundary, expected_next) in [(0u32, 1u32), (3600, 3601), (u32::MAX - 1, u32::MAX), (u32::MAX, 1)] {
            let mut world = flat_world();
            let mut player = client_system(&mut world);
            let state = state_from_player(peer, boundary, &player, &world);
            let mut predictor = ClientPredictor::new();
            assert!(!predictor.is_synced());
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(0), vec![state]), peer);
            let synced = predictor.try_sync(&mut player, Some(&mut world));
            assert!(
                matches!(synced, Ok(true)),
                "boundary {boundary}: {synced:?}"
            );
            assert_eq!(predictor.next_seq(), expected_next, "boundary {boundary}");
            assert_eq!(predictor.last_ack(), boundary);
            let steps = predictor
                .step_frame(&input(1.0, 0.0, false, false), PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            assert_eq!(steps, 1);
            let packet = predictor.input_packet(0).expect("new input packet");
            assert_eq!(
                packet.commands.iter().map(|c| c.seq).collect::<Vec<_>>(),
                vec![expected_next],
                "first command after sync uses the continued number (boundary {boundary})"
            );
        }
    }

    #[test]
    fn resumed_client_command_is_accepted_and_an_old_replay_is_dropped_after_wrap() {
        // Host stream crossed u32::MAX: last applied command is u32::MAX-1, the resumed
        // client continues at u32::MAX and then 1 (0 is skipped).
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        for seq in [u32::MAX - 2, u32::MAX - 1] {
            assert_eq!(server.handle_input(peer, &commands_packet([seq])), 1);
            server.step();
        }
        assert_eq!(server.acked_seq(peer), u32::MAX - 1);
        let boundary = server.resume_input_stream(peer).expect("known peer");
        assert_eq!(boundary.applied_seq, u32::MAX - 1);
        // Stale numbering before the boundary is refused (half-space comparison).
        assert_eq!(
            server.handle_input(peer, &commands_packet([u32::MAX - 3, u32::MAX - 2, u32::MAX - 1])),
            0
        );
        // Continuation across the wrap is accepted and applied.
        let next = seq_next(boundary.applied_seq);
        assert_eq!(next, u32::MAX);
        assert_eq!(server.handle_input(peer, &commands_packet([next])), 1);
        server.step();
        assert_eq!(server.acked_seq(peer), u32::MAX);
        let next = seq_next(u32::MAX);
        assert_eq!(next, 1);
        assert_eq!(server.handle_input(peer, &commands_packet([next])), 1);
        assert_eq!(server.handle_input(peer, &commands_packet([u32::MAX])), 0);
        server.step();
        assert_eq!(server.acked_seq(peer), 1);
        assert_eq!(server.stats().inputs_applied, 4);
    }

    // ---- plan 66 I2: command lifetime, gap continuation, queue overflow ---------------

    fn history_position(predictor: &ClientPredictor, seq: u32) -> Vec3 {
        predictor
            .history
            .iter()
            .find(|sample| sample.seq == seq)
            .map(|sample| sample.position)
            .unwrap_or_else(|| panic!("history sample {seq} missing"))
    }

    #[test]
    fn server_command_age_returns_to_baseline_after_a_200ms_delivery_pause() {
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        let mut accepted_at: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
        let mut seq = 0u32;
        let mut max_age = 0u64;
        let mut last_ages: Vec<u64> = Vec::new();
        let start = server.state_of(peer).unwrap().position;
        let mut total_ticks = 0u64;

        let feed = |server: &mut ServerPlayers, seq: u32, accepted_at: &mut std::collections::HashMap<u32, u64>| {
            accepted_at.insert(seq, server.tick());
            assert_eq!(
                server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 1.0, 0.0, false)])),
                1,
                "command {seq} accepted"
            );
        };
        // Steady 1 command/tick stream: every command applied at age 0.
        for _ in 0..40 {
            seq += 1;
            feed(&mut server, seq, &mut accepted_at);
            let applied_tick = server.tick();
            server.step();
            total_ticks += 1;
            let acked = server.acked_seq(peer);
            assert_eq!(acked, seq);
            let age = applied_tick - accepted_at[&acked];
            max_age = max_age.max(age);
            last_ages.push(age);
        }
        assert_eq!(max_age, 0, "baseline command age is 0");

        // 200 ms delivery pause: 12 server ticks without a command. The player must not
        // freeze in place (short hold, then friction to a stop).
        let pause_start = server.state_of(peer).unwrap().position;
        for _ in 0..12 {
            server.step();
            total_ticks += 1;
        }
        let pause_moved = {
            let p = server.state_of(peer).unwrap().position;
            ((p[0] - pause_start[0]).powi(2) + (p[2] - pause_start[2]).powi(2)).sqrt()
        };
        assert!(pause_moved > 0.05, "gap continuation keeps moving briefly: {pause_moved} m");
        assert!(server.stats().gap_steps >= 3);

        // 12 delayed commands arrive in one burst, then the steady stream continues.
        let burst: Vec<InputCommand> = (0..12)
            .map(|_| {
                seq += 1;
                accepted_at.insert(seq, server.tick());
                wire_cmd(seq, 1.0, 0.0, false)
            })
            .collect();
        assert_eq!(server.handle_input(peer, &InputPacket::new(burst)), 12);
        assert_eq!(server.queued_commands(peer), 12);
        let mut recovery_ages: Vec<u64> = Vec::new();
        for tick in 0..60 {
            // Continuing stream after the pause: one new command every tick, including
            // while the delayed burst is still queued.
            seq += 1;
            feed(&mut server, seq, &mut accepted_at);
            let applied_tick = server.tick();
            let previous = server.acked_seq(peer);
            server.step();
            total_ticks += 1;
            let acked = server.acked_seq(peer);
            if acked != previous {
                let accepted = *accepted_at
                    .get(&acked)
                    .expect("applied command was accepted");
                let age = applied_tick.saturating_sub(accepted);
                max_age = max_age.max(age);
                if tick >= 30 {
                    recovery_ages.push(age);
                }
            }
            if tick >= 12 {
                // The steady command must be applied exactly once per tick (no backlog).
                assert_eq!(acked, seq, "steady stream after recovery applies immediately");
            }
        }
        assert!(
            recovery_ages.iter().all(|&age| age == 0),
            "command age returns to the 0-tick baseline after recovery: {recovery_ages:?}"
        );
        assert!(
            max_age <= INPUT_TTL_TICKS,
            "command age is bounded by the TTL ({max_age} <= {INPUT_TTL_TICKS})"
        );
        assert!(
            server.stats().inputs_coalesced > 0,
            "the TTL collapse had to drain the burst: {:?}",
            server.stats()
        );
        assert!(server.queued_commands(peer) <= 2);
        // No extra meters: ground speed never exceeds the run tier and the held-input gap
        // window is bounded.
        let end = server.state_of(peer).unwrap().position;
        let travelled = ((end[0] - start[0]).powi(2) + (end[2] - start[2]).powi(2)).sqrt();
        let max_travel = total_ticks as f32 * DEFAULT_RUN_SPEED * PLAYER_DT * 1.05 + 0.05;
        assert!(
            travelled <= max_travel,
            "server granted extra meters: travelled {travelled} m over {total_ticks} ticks (max {max_travel})"
        );
        println!(
            "I2 burst recovery: max command age {} ticks, coalesced {}, gap steps {}, pause_moved {:.3} m, travelled {:.2} m over {} ticks",
            max_age,
            server.stats().inputs_coalesced,
            server.stats().gap_steps,
            pause_moved,
            travelled,
            total_ticks
        );
    }

    #[test]
    fn server_gap_keeps_gravity_lands_once_and_holds_input_briefly() {
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        let mut seq = 0u32;
        // Settle on the floor with idle commands (one per tick, no backlog).
        for _ in 0..45 {
            seq += 1;
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 0.0, 0.0, false)]));
            server.step();
        }
        let floor_y = server.state_of(peer).unwrap().position[1];
        assert!(server.state_of(peer).unwrap().grounded);
        // Jump, then no commands at all: the gap continuation must keep gravity running.
        seq += 1;
        server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 0.0, 0.0, true)]));
        server.step();
        let mut apex = floor_y;
        let mut landed_after = None;
        let mut grounded_ticks_after_landing = 0;
        let mut launch_ticks = 0;
        let mut previous_vy = 0.0f32;
        for tick in 0..100 {
            let before = server.state_of(peer).unwrap();
            server.step();
            let state = server.state_of(peer).unwrap();
            apex = apex.max(state.position[1]);
            if state.velocity[1] > 1.0 && previous_vy <= 0.5 {
                launch_ticks += 1;
                let _ = before;
            }
            previous_vy = state.velocity[1];
            if state.grounded {
                if landed_after.is_none() && tick > 2 {
                    landed_after = Some(tick);
                }
                grounded_ticks_after_landing += 1;
            }
        }
        assert!(apex > floor_y + 0.5, "jump apex {apex} vs floor {floor_y}");
        assert!(
            landed_after.is_some_and(|tick| tick < 80),
            "airborne player lands under gap continuation"
        );
        let final_state = server.state_of(peer).unwrap();
        assert!(final_state.grounded, "player is not hovering in the air");
        assert!(
            (final_state.position[1] - floor_y).abs() < 0.03,
            "landed back on the floor: {} vs {floor_y}",
            final_state.position[1]
        );
        assert_eq!(launch_ticks, 1, "the jump is not repeated by the gap continuation");
        assert!(
            grounded_ticks_after_landing >= 20,
            "player stays on the ground without commands"
        );

        // Short gap with held forward input: keeps moving briefly, then neutral + friction.
        for _ in 0..30 {
            seq += 1;
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 1.0, 0.0, false)]));
            server.step();
        }
        let gap_start = server.state_of(peer).unwrap().position;
        let mut gap_positions = Vec::new();
        for _ in 0..25 {
            server.step();
            gap_positions.push(server.state_of(peer).unwrap());
        }
        let gap_end = gap_positions.last().unwrap().position;
        let gap_moved = ((gap_end[0] - gap_start[0]).powi(2)
            + (gap_end[2] - gap_start[2]).powi(2))
        .sqrt();
        let first_hold = gap_positions[INPUT_HOLD_TICKS as usize - 1].position;
        let hold_moved = ((first_hold[0] - gap_start[0]).powi(2)
            + (first_hold[2] - gap_start[2]).powi(2))
        .sqrt();
        assert!(hold_moved > 0.1, "held input moves during the short gap: {hold_moved} m");
        assert!(
            gap_moved < 2.2,
            "gap hold + friction deceleration is bounded (no extra meters): {gap_moved} m"
        );
        let tail_speed = {
            let a = gap_positions[gap_positions.len() - 2].position;
            let b = gap_end;
            ((b[0] - a[0]).powi(2) + (b[2] - a[2]).powi(2)).sqrt() / PLAYER_DT
        };
        assert!(tail_speed < 0.05, "neutral gap input settles to rest: {tail_speed} m/s");
    }

    #[test]
    fn server_queue_63_64_65_preserves_a_jump_on_overflow_and_collapse() {
        // 63 / 64 / 65 boundary: overflow drops the oldest command but carries its jump.
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        let mut seq = 0u32;
        for _ in 0..30 {
            seq += 1;
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 0.0, 0.0, false)]));
            server.step();
        }
        assert!(server.state_of(peer).unwrap().grounded);
        let floor_y = server.state_of(peer).unwrap().position[1];
        let mut commands = Vec::new();
        for index in 0..64u32 {
            seq += 1;
            commands.push(wire_cmd(seq, 0.0, 0.0, index == 0));
        }
        assert_eq!(server.handle_input(peer, &InputPacket::new(commands)), 64);
        assert_eq!(server.queued_commands(peer), 63 + 1);
        let dropped_jump_seq = seq - 63;
        seq += 1;
        assert_eq!(
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 0.0, 0.0, false)])),
            1
        );
        assert_eq!(server.queued_commands(peer), MAX_INPUT_QUEUE);
        assert_eq!(server.stats().inputs_dropped, 1);
        assert_eq!(server.last_dropped_seq(peer), Some(dropped_jump_seq));
        assert_eq!(server.stats().last_dropped_seq, dropped_jump_seq);
        assert_eq!(server.stats().actions_carried, 1);
        // Next step applies the next queued command with the carried jump (not lost).
        server.step();
        let state = server.state_of(peer).unwrap();
        assert!(
            state.velocity[1] > 1.0 || !state.grounded,
            "carried jump lifted the player: {state:?}"
        );
        assert_eq!(server.stats().last_applied_seq, dropped_jump_seq + 1);
        // Run the single jump to landing without commands: no repeated jump.
        let mut max_y = floor_y;
        let mut last_grounded = false;
        for _ in 0..90 {
            server.step();
            let state = server.state_of(peer).unwrap();
            max_y = max_y.max(state.position[1]);
            last_grounded = state.grounded;
        }
        assert!(max_y > floor_y + 0.4, "carried jump apex {max_y}");
        assert!(last_grounded, "single jump lands once");
        let landed_y = server.state_of(peer).unwrap().position[1];

        // TTL collapse: old axis commands are folded into the newest command (latest axes),
        // and an older jump is carried to that newest command.
        let mut server = server_players();
        server.add_peer(peer).unwrap();
        let mut seq = 0u32;
        for _ in 0..30 {
            seq += 1;
            server.handle_input(peer, &InputPacket::new(vec![wire_cmd(seq, 0.0, 0.0, false)]));
            server.step();
        }
        let mut queued = Vec::new();
        for index in 0..20u32 {
            seq += 1;
            // Newest command turns the held axis on; older ones stay neutral; jump at 15.
            let (forward, jump) = if index == 19 { (1.0, false) } else { (0.0, index == 14) };
            queued.push(wire_cmd(seq, forward, 0.0, jump));
        }
        assert_eq!(server.handle_input(peer, &InputPacket::new(queued)), 20);
        let first_seq = seq - 19;
        let mut collapsed = false;
        for _ in 0..40 {
            server.step();
            if server.stats().inputs_coalesced > 0 {
                collapsed = true;
                break;
            }
        }
        assert!(collapsed, "TTL collapse triggers for a parked backlog");
        assert!(
            server.stats().inputs_coalesced >= 1,
            "old axis commands collapsed: {:?}",
            server.stats()
        );
        assert_eq!(server.stats().last_applied_seq, seq, "newest command applied");
        assert_eq!(server.stats().last_dropped_seq, seq - 1);
        assert_eq!(server.stats().actions_carried, 1, "jump carried from seq 15");
        let state = server.state_of(peer).unwrap();
        assert!(
            state.velocity[1] > 1.0 || !state.grounded,
            "carried jump applied with the collapsed newest command: {state:?}"
        );
        assert!(
            state.position[2] < 0.0 || state.velocity[2] < -0.01,
            "newest command axes (forward) were used, not the old neutral ones: {state:?}"
        );
        let _ = (first_seq, landed_y);
    }

    #[test]
    fn client_resend_keeps_old_one_shot_and_loss_of_1_12_33_commands_is_recovered() {
        // Direct packet selection: a jump outside the newest 32-command window is re-sent.
        {
            let (mut world, mut player, mut predictor, peer) = synced_client();
            for frame in 0..50 {
                let frame_input = if frame == 5 {
                    input(1.0, 0.0, true, true)
                } else {
                    input(1.0, 0.0, true, false)
                };
                predictor
                    .step_frame(&frame_input, PLAYER_DT, false, &mut player, Some(&mut world))
                    .unwrap();
            }
            assert_eq!(predictor.pending_len(), 50);
            let packet = predictor.input_packet(0).expect("input packet due");
            let seqs: Vec<u32> = packet.commands.iter().map(|c| c.seq).collect();
            assert!(seqs.len() <= MAX_INPUT_COMMANDS);
            assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]), "ordered: {seqs:?}");
            assert_eq!(seqs.first().copied(), Some(6), "old jump command carried: {seqs:?}");
            assert_eq!(seqs.last().copied(), Some(50));
            assert!(predictor.stats().action_resends >= 1);
            let _ = peer;
        }

        // Lossy stream: drop the first N packets (N = 1 / 12 / 33) including the jump packet.
        for lost_packets in [1usize, 12, 33] {
            let mut server = server_players();
            let peer = PeerId::new(1);
            server.add_peer(peer).unwrap();
            let mut world = flat_world();
            let mut player = client_system(&mut world);
            let mut predictor = ClientPredictor::new();
            predictor.on_states(&server.packet(), peer);
            assert!(predictor.try_sync(&mut player, Some(&mut world)).unwrap());
            let start = server.state_of(peer).unwrap().position;
            let mut max_apex = start[1];
            let mut previous_vy = 0.0f32;
            let mut launches = 0u32;
            let mut frames = 0u64;
            let mut now_ms = 0u64;
            let run_frames_lossy = |predictor: &mut ClientPredictor,
                                         player: &mut PlayerSystem,
                                         world: &mut RapierPhysicsWorld,
                                         server: &mut ServerPlayers,
                                         frame: usize,
                                         drop_packet: bool,
                                         now_ms: &mut u64| {
                let frame_input = if frame == 0 {
                    input(1.0, 0.0, true, true)
                } else {
                    input(1.0, 0.0, true, false)
                };
                predictor
                    .step_frame(&frame_input, PLAYER_DT, false, player, Some(world))
                    .unwrap();
                if let Some(packet) = predictor.input_packet(*now_ms) {
                    if !drop_packet {
                        server.handle_input(peer, &packet);
                    }
                }
                server.step();
                predictor.on_states(&server.packet(), peer);
                *now_ms += 16;
            };
            for frame in 0..80usize {
                let drop_packet = frame < lost_packets;
                run_frames_lossy(
                    &mut predictor,
                    &mut player,
                    &mut world,
                    &mut server,
                    frame,
                    drop_packet,
                    &mut now_ms,
                );
                frames += 1;
                let state = server.state_of(peer).unwrap();
                max_apex = max_apex.max(state.position[1]);
                if state.velocity[1] > 1.0 && previous_vy <= 0.5 {
                    launches += 1;
                }
                previous_vy = state.velocity[1];
            }
            // Drain: resend pending input and reconcile until acknowledged.
            for _ in 0..220 {
                if let Some(packet) = predictor.input_packet(now_ms) {
                    server.handle_input(peer, &packet);
                }
                now_ms += 16;
                server.step();
                frames += 1;
                predictor.on_states(&server.packet(), peer);
                predictor
                    .step_frame(&PlayerInput::default(), PLAYER_DT, true, &mut player, Some(&mut world))
                    .unwrap();
                let state = server.state_of(peer).unwrap();
                max_apex = max_apex.max(state.position[1]);
                if state.velocity[1] > 1.0 && previous_vy <= 0.5 {
                    launches += 1;
                }
                previous_vy = state.velocity[1];
                if predictor.pending_len() == 0
                    && (state.position[0] - player.controller.player.position.x).abs() < 0.08
                    && (state.position[2] - player.controller.player.position.z).abs() < 0.08
                {
                    break;
                }
            }
            assert_eq!(
                predictor.pending_len(),
                0,
                "loss {lost_packets}: all pending commands acknowledged"
            );
            assert!(
                max_apex > start[1] + 0.3,
                "loss {lost_packets}: jump from a lost packet was preserved (apex {max_apex})"
            );
            assert_eq!(launches, 1, "loss {lost_packets}: exactly one jump, no repeat");
            let server_state = server.state_of(peer).unwrap();
            assert!(server_state.grounded, "loss {lost_packets}: lands on the floor");
            let final_error = (player.controller.player.position
                - Vec3::new(
                    server_state.position[0],
                    server_state.position[1],
                    server_state.position[2],
                ))
            .length();
            assert!(
                final_error <= 0.12,
                "loss {lost_packets}: prediction converges to the authoritative state ({final_error} m)"
            );
            let moved = ((server_state.position[0] - start[0]).powi(2)
                + (server_state.position[2] - start[2]).powi(2))
            .sqrt();
            let max_travel = frames as f32 * 8.5 * PLAYER_DT * 1.05 + 0.1;
            assert!(
                moved <= max_travel,
                "loss {lost_packets}: no extra meters ({moved} <= {max_travel})"
            );
            println!(
                "I2 loss {lost_packets}: apex {:.2} m, launches {}, converged error {:.3} m, moved {:.2} m over {} ticks, coalesced {}, gap steps {}",
                max_apex,
                launches,
                final_error,
                moved,
                frames,
                server.stats().inputs_coalesced,
                server.stats().gap_steps
            );
            let _ = frames;
        }
    }

    // ---- plan 66 I3: saved prediction, response revision, display-only smoothing ----------

    #[test]
    fn repeated_ack_is_idempotent_and_a_new_state_tick_reconciles_the_same_ack() {
        let (mut world, mut player, mut predictor, peer) = synced_client();
        let idle = PlayerInput::default();
        run_frames(&mut world, &mut player, &mut predictor, 60, &idle);
        let sample = history_position(&predictor, 30);
        let base = Vec3::new(sample.x, sample.y, sample.z);
        let mut auth = state_from_player(peer, 30, &player, &world);
        auth.position = [base.x + 0.5, base.y, base.z];
        let packet = PlayerStatesPacket::new(Tick::new(1), vec![auth]);
        predictor.on_states(&packet, peer);
        predictor
            .step_frame(&idle, PLAYER_DT, false, &mut player, Some(&mut world))
            .unwrap();
        let stats = predictor.stats();
        assert_eq!(
            (stats.smoothed, stats.snapped, stats.ignored),
            (1, 0, 0),
            "{stats:?}"
        );
        let corrected = player.controller.player.position;
        assert!(
            (corrected - (base + Vec3::new(0.5, 0.0, 0.0))).length() < 0.03,
            "verified translation puts the physical capsule on the authoritative pose: {corrected:?} vs {:?} + 0.5x",
            base
        );
        assert!(predictor.correction_len() > 0.2, "display residual kept for the camera");
        assert!(
            predictor.display_offset().x < -0.3,
            "the camera offset keeps the pre-correction view (decayed by the step), not the capsule: {:?}",
            predictor.display_offset()
        );
        let acks_before = predictor.stats().acks_received;
        let smoothed_before = predictor.stats().smoothed;
        // Exact duplicate packet (same ack, same server tick): idempotent.
        predictor.on_states(&packet, peer);
        assert_eq!(
            predictor
                .step_frame(&idle, PLAYER_DT, true, &mut player, Some(&mut world))
                .unwrap(),
            0
        );
        assert_eq!(predictor.stats().acks_received, acks_before, "duplicate identical ACK not processed");
        assert_eq!(predictor.stats().smoothed, smoothed_before);
        assert!(
            (player.controller.player.position - corrected).length() < 1.0e-5,
            "duplicate ACK does not move the capsule"
        );
        assert!(predictor.correction_len() > 0.2, "duplicate ACK does not cancel the display residual");

        // Same ack, newer state tick, same physical pose: a new revision with zero residual.
        let same_packet = PlayerStatesPacket::new(Tick::new(2), vec![auth]);
        predictor.on_states(&same_packet, peer);
        predictor
            .step_frame(&idle, PLAYER_DT, true, &mut player, Some(&mut world))
            .unwrap();
        assert_eq!(
            predictor.stats().ignored,
            1,
            "same pose on a new tick is an ignored revision: {:?}",
            predictor.stats()
        );
        assert_eq!(predictor.stats().smoothed, 1);
        assert!((player.controller.player.position - corrected).length() < 1.0e-5);

        // Same ack, newer tick, new physical result +0.2 m: processed against the saved prediction.
        let mut moved = auth;
        moved.position[0] += 0.2;
        let moved_packet = PlayerStatesPacket::new(Tick::new(3), vec![moved]);
        predictor.on_states(&moved_packet, peer);
        predictor
            .step_frame(&idle, PLAYER_DT, true, &mut player, Some(&mut world))
            .unwrap();
        assert_eq!(
            predictor.stats().smoothed,
            2,
            "new physical result with the same ack is reconciled: {:?}",
            predictor.stats()
        );
        assert_eq!(predictor.stats().snapped, 0);
        let after = player.controller.player.position;
        assert!(
            (after.x - (corrected.x + 0.2)).abs() < 0.03,
            "capsule follows the new physical result: {after:?} vs {corrected:?} + 0.2x"
        );

        // The display residual decays without moving the already-corrected capsule.
        run_frames(&mut world, &mut player, &mut predictor, 80, &idle);
        assert_eq!(predictor.correction_len(), 0.0);
        assert!(
            (player.controller.player.position.x - (corrected.x + 0.2)).abs() < 0.05,
            "physical pose stays corrected while the camera catches up"
        );
        assert_eq!(predictor.last_ack(), 30);
        println!(
            "I3 repeat ack: smoothed {}, ignored {}, corrected offset {:.2} m, display offset after correction {:?}",
            predictor.stats().smoothed,
            predictor.stats().ignored,
            corrected.x - base.x,
            predictor.display_offset()
        );
    }

    #[test]
    fn final_error_after_corrections_matches_authority_for_004_05_16_meters() {
        let idle = PlayerInput::default();
        for (offset, kind) in [(0.04f32, "ignored"), (0.5, "smoothed"), (1.6, "snapped")] {
            let (mut world, mut player, mut predictor, peer) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, 60, &idle);
            let (mut ref_world, mut ref_player, mut ref_predictor, _) = synced_client();
            run_frames(&mut ref_world, &mut ref_player, &mut ref_predictor, 60, &idle);
            run_frames(&mut ref_world, &mut ref_player, &mut ref_predictor, 61, &idle);

            let sample = history_position(&predictor, 30);
            let mut auth = state_from_player(peer, 30, &player, &world);
            auth.position = [sample.x + offset, sample.y, sample.z];
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(1), vec![auth]), peer);
            predictor
                .step_frame(&idle, PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            run_frames(&mut world, &mut player, &mut predictor, 60, &idle);

            let expected = ref_player.controller.player.position + Vec3::new(offset, 0.0, 0.0);
            let final_error = (player.controller.player.position - expected).length();
            let stats = predictor.stats();
            println!(
                "I3 final error offset {offset}: kind {kind}, final_error {final_error:.4} m, smoothed {}, snapped {}, replay_steps {}",
                stats.smoothed,
                stats.snapped,
                stats.replay_steps
            );
            match kind {
                "ignored" => {
                    assert_eq!((stats.ignored, stats.smoothed, stats.snapped), (1, 0, 0), "{stats:?}");
                    assert!(
                        final_error <= PREDICT_IGNORE_M + 0.01,
                        "0.04 m stays inside the ignore band: {final_error} m"
                    );
                    assert_eq!(predictor.correction_len(), 0.0);
                }
                "smoothed" => {
                    assert_eq!((stats.ignored, stats.smoothed, stats.snapped), (0, 1, 0), "{stats:?}");
                    assert!(
                        final_error <= 0.06,
                        "0.5 m physical correction ends on the authoritative trajectory: {final_error} m"
                    );
                    assert_eq!(predictor.correction_len(), 0.0, "display residual decayed");
                }
                _ => {
                    assert_eq!((stats.ignored, stats.smoothed, stats.snapped), (0, 0, 1), "{stats:?}");
                    assert_eq!(stats.replay_steps, 30, "pending commands 31..60 replayed");
                    assert!(
                        final_error <= 0.15,
                        "1.6 m snap + replay ends on the authoritative trajectory: {final_error} m"
                    );
                    assert_eq!(predictor.correction_len(), 0.0);
                }
            }
        }
    }

    #[test]
    fn blocked_translation_falls_back_to_replay_for_wall_step_and_support_change() {
        let idle = PlayerInput::default();
        // Wall between the predicted and authoritative pose: verified translation is refused.
        {
            let (mut world, mut player, mut predictor, peer) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, 20, &idle);
            let p = player.controller.player.position;
            world
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(0.05, 1.0, 3.0))
                        .at(PVec3::new(p.x + 0.55, p.y + 1.0, p.z))
                        .with_material(0.9, 0.0),
                )
                .unwrap();
            world.step(PLAYER_DT);
            let sample = history_position(&predictor, 10);
            let mut auth = state_from_player(peer, 10, &player, &world);
            auth.position = [sample.x + 1.2, sample.y, sample.z];
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(1), vec![auth]), peer);
            predictor
                .step_frame(&idle, PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            assert_eq!(predictor.stats().snapped, 1, "blocked translation restores + replays");
            assert_eq!(predictor.stats().smoothed, 0);
            assert!(
                (player.controller.player.position.x - (sample.x + 1.2)).abs() < 0.08,
                "final error after replay: {:?}",
                player.controller.player.position
            );
        }
        // Low step (0.2 m) in the sweep path: the capsule translation is blocked by the riser.
        {
            let (mut world, mut player, mut predictor, peer) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, 20, &idle);
            let p = player.controller.player.position;
            world
                .add_body(
                    &BodyDesc::static_body(ColliderShape::cuboid(0.1, 0.1, 3.0))
                        .at(PVec3::new(p.x + 0.5, p.y + 0.1, p.z))
                        .with_material(0.9, 0.0),
                )
                .unwrap();
            world.step(PLAYER_DT);
            let sample = history_position(&predictor, 10);
            let mut auth = state_from_player(peer, 10, &player, &world);
            auth.position = [sample.x + 1.0, sample.y, sample.z];
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(1), vec![auth]), peer);
            predictor
                .step_frame(&idle, PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            assert_eq!(predictor.stats().snapped, 1, "blocked by the step riser");
            assert_eq!(predictor.stats().smoothed, 0);
            assert!(
                (player.controller.player.position.x - (sample.x + 1.0)).abs() < 0.08,
                "final error after step fallback: {:?}",
                player.controller.player.position
            );
        }
        // Support change: vertical mismatch snaps and adopts the authoritative grounded flag.
        {
            let (mut world, mut player, mut predictor, peer) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, 20, &idle);
            let sample = history_position(&predictor, 20);
            let mut auth = state_from_player(peer, 20, &player, &world);
            auth.position = [sample.x, sample.y + 0.8, sample.z];
            auth.velocity = [0.0, 0.0, 0.0];
            auth.grounded = false;
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(1), vec![auth]), peer);
            predictor
                .step_frame(&idle, PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            assert_eq!(predictor.stats().snapped, 1, "vertical support mismatch snaps");
            assert_eq!(predictor.stats().smoothed, 0);
            assert!(!player.controller.player.grounded, "airborne support from authority");
            assert!(
                (player.controller.player.position.y - (sample.y + 0.8)).abs() < 0.05,
                "vertical pose follows authority: {:?}",
                player.controller.player.position
            );
        }
    }

    // ---- plan 66 I4: fresh mouse delta, replay timers, cursor replay, bounded resync ----

    fn quantized_angle(angle: f32) -> f32 {
        dequantize_angle_u16(quantize_angle_u16(angle))
    }

    #[test]
    fn fresh_mouse_look_survives_a_snap_and_a_translation_correction_frame() {
        let idle = PlayerInput::default();
        for offset in [0.5f32, 1.6] {
            let (mut world, mut player, mut predictor, peer) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, 5, &idle);
            // Fresh mouse delta applied by the app right before the correction frame.
            player.controller.look(140.0, -60.0);
            let expected_yaw = player.controller.player.yaw;
            let expected_pitch = player.controller.player.pitch;
            let sample = history_position(&predictor, 5);
            let mut auth = state_from_player(peer, 5, &player, &world);
            auth.position = [sample.x + offset, sample.y, sample.z];
            auth.yaw = 0.0; // stale orientation restored by the reconcile
            auth.pitch = 0.0;
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(1), vec![auth]), peer);
            predictor
                .step_frame(&idle, PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            let want_yaw = quantized_angle(expected_yaw);
            let want_pitch = quantized_angle(expected_pitch);
            assert!(
                wrap_angle(player.controller.player.yaw - want_yaw).abs() < 2.0e-3,
                "offset {offset}: fresh yaw kept in a correction frame: got {}, want {want_yaw} (stale auth yaw was 0)",
                player.controller.player.yaw
            );
            assert!(
                (player.controller.player.pitch - want_pitch).abs() < 2.0e-3,
                "offset {offset}: fresh pitch kept: got {}, want {want_pitch}",
                player.controller.player.pitch
            );
            let last_cmd = predictor
                .pending
                .back()
                .expect("generated command in the correction frame");
            assert!(
                wrap_angle(last_cmd.yaw - want_yaw).abs() < 2.0e-3,
                "offset {offset}: the generated command uses the fresh yaw: {} vs {want_yaw}",
                last_cmd.yaw
            );
        }
    }

    fn run_jump_replay_scenario(inject_snap: bool) -> (Vec<Vec3>, u32) {
        let (mut world, mut player, mut predictor, peer) = synced_client();
        let mut positions = Vec::new();
        let mut launches = 0u32;
        let mut previous_vy = 0.0f32;
        for frame in 0..120 {
            let frame_input = if frame == 20 || frame == 54 {
                input(0.0, 0.0, false, true)
            } else {
                input(0.0, 0.0, false, false)
            };
            if inject_snap && frame == 55 {
                // Ack 54 is the sample before the buffered second jump press (command 55):
                // the restore + replay must keep the client-model jump timer semantics.
                let sample = history_position(&predictor, 54);
                let mut auth = state_from_player(peer, 54, &player, &world);
                auth.position = [sample.x + 3.0, sample.y, sample.z];
                predictor.on_states(&PlayerStatesPacket::new(Tick::new(100), vec![auth]), peer);
            }
            predictor
                .step_frame(&frame_input, PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
            if inject_snap && frame == 55 {
                assert_eq!(
                    predictor.stats().snapped,
                    1,
                    "the injected correction snapped: {:?}",
                    predictor.stats()
                );
            }
            let position = player.controller.player.position;
            positions.push(position);
            let vy = player.controller.player.velocity.y;
            if vy > 1.0 && previous_vy <= 0.5 {
                launches += 1;
            }
            previous_vy = vy;
        }
        (positions, launches)
    }

    #[test]
    fn jump_buffer_survives_snap_replay_and_reproduces_the_landing_jump() {
        let (reference, reference_launches) = run_jump_replay_scenario(false);
        let (snapped, snapped_launches) = run_jump_replay_scenario(true);
        assert_eq!(reference_launches, 2, "reference: initial jump + buffered landing jump");
        assert_eq!(
            snapped_launches, 2,
            "snap + replay reproduces both jumps (jump buffer restored from the client model)"
        );
        let mut max_vertical_diff = 0.0f32;
        for frame in 55..120 {
            let r = reference[frame];
            let s = snapped[frame];
            max_vertical_diff = max_vertical_diff.max((r.y - s.y).abs());
            assert!(
                (r.z - s.z).abs() < 0.06,
                "frame {frame}: lateral trajectory matches the reference ({:?} vs {:?})",
                s,
                r
            );
        }
        assert!(
            max_vertical_diff < 0.06,
            "replayed jump trajectory matches the reference vertically: max diff {max_vertical_diff} m"
        );
        let horizontal_offset = snapped[119].x - reference[119].x;
        assert!(
            (horizontal_offset - 3.0).abs() < 0.08,
            "the snap offset is the only difference: {horizontal_offset} m"
        );
        println!(
            "I4 jump replay: launches ref/snapped {reference_launches}/{snapped_launches}, max vertical diff {max_vertical_diff:.4} m, horizontal offset {horizontal_offset:.3} m"
        );
    }

    #[test]
    fn jump_phases_snap_replays_hold_from_ack_and_refreshes_pending_samples() {
        let (mut world, mut player, mut predictor, peer) = synced_client();
        player.controller.enable_charged_jump();
        let idle = PlayerInput::default();
        run_frames(&mut world, &mut player, &mut predictor, 20, &idle);
        run_frames(&mut world, &mut player, &mut predictor, 1, &input(0., 0., false, true));
        let hold = PlayerInput { jump_held: true, ..idle };
        run_frames(&mut world, &mut player, &mut predictor, 4, &hold);
        assert_eq!(player.controller.jump_hold_ticks(), 4);
        // ACK 24 was itself rewritten by the correction at ACK 22.
        for (ack, expected) in [(22, 5), (24, 6)] {
            let sample = history_position(&predictor, ack);
            let mut auth = state_from_player(peer, ack, &player, &world);
            auth.position = [sample.x + 3., sample.y, sample.z];
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(ack.into()), vec![auth]), peer);
            run_frames(&mut world, &mut player, &mut predictor, 1, &hold);
            assert_eq!(player.controller.jump_hold_ticks(), expected);
            assert!(player.controller.player.grounded);
        }
        assert_eq!(predictor.stats().snapped, 2);
        let release = PlayerInput { jump_release: true, ..idle };
        run_frames(&mut world, &mut player, &mut predictor, 1, &release);
        assert_eq!(player.controller.last_jump_ticks(), Some(6));
        assert!(!player.controller.player.grounded);
    }

    #[test]
    fn edge_grace_timer_is_snapshotted_in_the_client_prediction_history() {
        let (mut world, mut player, mut predictor, _) = synced_client();
        let idle = PlayerInput::default();
        run_frames(&mut world, &mut player, &mut predictor, 20, &idle);
        let grounded = predictor
            .history
            .iter()
            .rev()
            .find(|s| s.seq == 15)
            .copied()
            .expect("sample 15");
        assert!(
            (grounded.edge_grace - EDGE_GRACE_SECS).abs() < 1.0e-4,
            "grounded prediction sample keeps the full coyote timer: {} vs {EDGE_GRACE_SECS}",
            grounded.edge_grace
        );
        assert_eq!(grounded.jump_buffer, 0.0);
        // Jump and step a few airborne ticks: the airport sample keeps the remaining timer.
        let jump = input(0.0, 0.0, false, true);
        predictor
            .step_frame(&jump, PLAYER_DT, false, &mut player, Some(&mut world))
            .unwrap();
        let after_jump = predictor.history.back().copied().unwrap();
        assert!(after_jump.edge_grace < EDGE_GRACE_SECS);
        assert!(after_jump.position.y > grounded.position.y, "jump lifted the capsule");
    }

    #[test]
    fn replay_cursor_is_linear_in_pending_and_resync_bounds_overflow() {
        let idle = PlayerInput::default();
        let mut numbers = Vec::new();
        for &pending in &[0usize, 16, 128, 256] {
            let (mut world, mut player, mut predictor, peer) = synced_client();
            run_frames(&mut world, &mut player, &mut predictor, pending, &idle);
            assert_eq!(predictor.pending_len(), pending);
            let sample = history_position(&predictor, 0);
            let mut auth = state_from_player(peer, 0, &player, &world);
            auth.position = [sample.x + 3.0, sample.y, sample.z];
            predictor.on_states(&PlayerStatesPacket::new(Tick::new(1000), vec![auth]), peer);
            let before = predictor.stats();
            predictor
                .step_frame(&idle, PLAYER_DT, true, &mut player, Some(&mut world))
                .unwrap();
            let after = predictor.stats();
            let replay_steps = after.replay_steps - before.replay_steps;
            let visits = after.history_visits - before.history_visits;
            let elapsed_s = after.reconcile_seconds - before.reconcile_seconds;
            assert_eq!(
                replay_steps, pending as u64,
                "one physics call per pending command at {pending}"
            );
            assert!(
                visits <= 2 * pending as u64 + 16,
                "history cursor is linear (visits {visits} for {pending} pending; old quadratic was ~{})",
                pending * (pending + 1) / 2
            );
            assert!(
                elapsed_s < 0.05,
                "reconcile at {pending} pending took {elapsed_s} s"
            );
            assert!(
                (player.controller.player.position.x - (sample.x + 3.0)).abs() < 0.05,
                "snap + replay lands on the authoritative offset at {pending} pending: {:?}",
                player.controller.player.position
            );
            numbers.push((pending, replay_steps, visits, elapsed_s));
        }
        println!(
            "I4 replay scaling (pending, physics calls, history visits, reconcile s): {numbers:?}"
        );

        // Overflow past the working window: explicit bounded resync instead of silent drops.
        let (mut world, mut player, mut predictor, peer) = synced_client();
        let start = player.controller.player.position;
        let forward = input(1.0, 0.0, true, false);
        for _ in 0..MAX_PENDING_COMMANDS {
            predictor
                .step_frame(&forward, PLAYER_DT, false, &mut player, Some(&mut world))
                .unwrap();
        }
        assert_eq!(predictor.pending_len(), MAX_PENDING_COMMANDS);
        assert_eq!(predictor.stats().resyncs, 0);
        let seq_before = predictor.next_seq();
        let before = predictor.stats();
        let started = Instant::now();
        let steps = predictor
            .step_frame(&forward, PLAYER_DT, false, &mut player, Some(&mut world))
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(steps, 1);
        assert_eq!(
            predictor.stats().resyncs - before.resyncs,
            1,
            "overflow triggers an explicit resync"
        );
        assert_eq!(
            predictor.next_seq(),
            seq_before.wrapping_add(1).max(1),
            "input numbering continues across the resync"
        );
        assert!(
            predictor.pending_len() <= 1,
            "abandoned pending commands cleared: {}",
            predictor.pending_len()
        );
        assert_eq!(
            predictor.stats().replay_steps - before.replay_steps,
            0,
            "resync does not replay pending commands"
        );
        let resync_seconds = predictor.stats().resync_seconds - before.resync_seconds;
        assert!(resync_seconds < 0.05, "resync time bounded: {resync_seconds} s");
        assert!(elapsed.as_secs_f64() < 0.1);
        let from_start = (player.controller.player.position - start).length();
        assert!(
            from_start < 0.5,
            "resync restores the authoritative baseline once ({from_start} m)"
        );
        println!(
            "I4 resync: {resync_seconds} s, replay physics calls 0, elapsed {elapsed:?}, moved {from_start} m"
        );
        let _ = peer;
    }

    // ---- plan 69 I1: whole-queue selection of one `InputPacket` -------------------------

    /// Pending queue of `len` commands numbered from `first_seq` like the predictor does
    /// (through the `u32::MAX` wrap), with one-shot actions (`jump` and a two-bit `buttons`
    /// mask) at the given queue positions.
    fn predictor_with_pending(len: usize, first_seq: u32, actions: &[usize]) -> ClientPredictor {
        let mut predictor = ClientPredictor::new();
        let mut seq = first_seq;
        for index in 0..len {
            let action = actions.contains(&index);
            predictor.pending.push_back(InputCommand {
                tick: Tick::new(index as u64),
                seq,
                axes: [if action { 1.0 } else { 0.5 }, 0.0],
                yaw: 0.0,
                pitch: 0.0,
                buttons: if action { 2 } else { 0 },
                jump: action,
                run: false,
                sprint: false,
            });
            seq = seq_next(seq);
        }
        predictor.dirty = true;
        predictor
    }

    /// `(seq, jump, buttons)` of every command of a packet (the full identity of a command).
    fn packet_identities(packet: &InputPacket) -> Vec<(u32, bool, u32)> {
        packet
            .commands
            .iter()
            .map(|c| (c.seq, c.jump, c.buttons))
            .collect()
    }

    fn pending_identities(predictor: &ClientPredictor) -> Vec<(u32, bool, u32)> {
        predictor
            .pending
            .iter()
            .map(|c| (c.seq, c.jump, c.buttons))
            .collect()
    }

    #[test]
    fn input_packet_window_lengths_31_32_33_256_keep_queue_order() {
        for len in [31usize, 32, 33, 64, 256] {
            let mut predictor = predictor_with_pending(len, 1, &[]);
            let pending = pending_identities(&predictor);
            let packet = predictor.input_packet(0).expect("packet due");
            let sent = packet_identities(&packet);
            assert!(sent.len() <= MAX_INPUT_COMMANDS, "len {len}: {}", sent.len());
            assert_eq!(sent.len(), len.min(MAX_INPUT_COMMANDS), "len {len}");
            assert_eq!(
                sent,
                pending[pending.len() - sent.len()..].to_vec(),
                "len {len}: the packet is the newest window in queue order"
            );
        }
    }

    #[test]
    fn input_packet_keeps_every_action_across_the_whole_queue() {
        // Plan 69 I1: 75 pending commands with jumps at positions 2 and 44. The old window
        // search kept 2 and dropped 44; both must travel now.
        let mut predictor = predictor_with_pending(75, 1, &[2, 44]);
        let pending = pending_identities(&predictor);
        let packet = predictor.input_packet(0).expect("packet due");
        let sent = packet_identities(&packet);
        assert_eq!(sent.len(), MAX_INPUT_COMMANDS);
        let expected: Vec<_> = pending.iter().copied().filter(|c| sent.contains(c)).collect();
        assert_eq!(sent, expected, "queue order, never sorted by the raw number");
        for index in [2usize, 44] {
            assert!(
                sent.contains(&pending[index]),
                "one-shot action at queue position {index} carried: {sent:?}"
            );
        }
        assert_eq!(sent.last().copied(), pending.last().copied(), "newest command");
        // Position 2 is outside the plain newest-32 window (43..75), position 44 is inside it.
        assert_eq!(predictor.stats().action_resends, 1, "only the action outside the window is carried twice");

        // The two-bit `buttons` mask of an old action travels unchanged.
        let mut predictor = predictor_with_pending(50, 1, &[3]);
        predictor.pending[3].buttons = 3;
        predictor.dirty = true;
        let packet = predictor.input_packet(999).expect("packet due");
        let masked = packet.commands.iter().find(|c| c.seq == 4).expect("action 4 carried");
        assert_eq!(masked.buttons, 3, "buttons mask kept");

        // More actions than the budget: the newest actions win, the older ones are left
        // behind (the newest command is always kept).
        let actions: Vec<usize> = (0..=34).collect();
        let mut predictor = predictor_with_pending(50, 1, &actions);
        let packet = predictor.input_packet(0).expect("packet due");
        let sent: Vec<u32> = packet.commands.iter().map(|c| c.seq).collect();
        assert_eq!(sent.len(), MAX_INPUT_COMMANDS);
        assert!(sent.contains(&50), "newest command kept: {sent:?}");
        for index in 4..=34usize {
            assert!(
                sent.contains(&(index as u32 + 1)),
                "action at queue position {index} kept: {sent:?}"
            );
        }
        for index in 0..=3usize {
            assert!(
                !sent.contains(&(index as u32 + 1)),
                "older action at queue position {index} dropped: {sent:?}"
            );
        }
    }

    #[test]
    fn input_packet_selection_is_wrap_safe_and_repeatable() {
        // The queue crosses u32::MAX (… u32::MAX, 1, 2 …): the packet keeps the queue order
        // (generation order) and is never sorted by the raw sequence number.
        let mut predictor = predictor_with_pending(75, u32::MAX - 20, &[5, 40]);
        let pending = pending_identities(&predictor);
        assert_eq!(pending.first().unwrap().0, u32::MAX - 20);
        assert!(
            pending.iter().any(|c| c.0 == 1),
            "the queue wraps through zero: {pending:?}"
        );
        let packet = predictor.input_packet(0).expect("packet due");
        let sent = packet_identities(&packet);
        let expected: Vec<_> = pending.iter().copied().filter(|c| sent.contains(c)).collect();
        assert_eq!(sent, expected, "the wrapped queue keeps its order");
        let mut raw_sorted = sent.clone();
        raw_sorted.sort_unstable_by_key(|c| c.0);
        assert_ne!(
            raw_sorted, sent,
            "a sort by the raw number would reorder the wrapped packet"
        );
        assert_eq!(sent.last().copied(), pending.last().copied(), "newest command");
        for index in [5usize, 40] {
            assert!(
                sent.contains(&pending[index]),
                "action at queue position {index} carried across the wrap: {sent:?}"
            );
        }

        // A repeated packet (resend interval, nothing new generated) selects exactly the
        // same commands, and nothing is due before the interval.
        let resent = predictor.input_packet(INPUT_RESEND_MS).expect("resend due");
        assert_eq!(
            packet_identities(&resent),
            sent,
            "the repeated packet carries the same selection"
        );
        assert!(
            predictor.input_packet(INPUT_RESEND_MS + 1).is_none(),
            "not due again before the resend interval"
        );
    }

    // ---- plan 69 I2: the explicit "control disabled" transition --------------------------

    fn horizontal_speed_of(state: &gwe_net::PlayerState) -> f32 {
        (state.velocity[0] * state.velocity[0] + state.velocity[2] * state.velocity[2]).sqrt()
    }

    /// One server peer running forward with a full queue and a carried jump + buttons pair
    /// (the overflow drops the jump and the buttons command onto the carry).
    fn server_peer_running_with_full_queue() -> (ServerPlayers, PeerId) {
        let mut server = server_players();
        let peer = PeerId::new(1);
        server.add_peer(peer).unwrap();
        // 1..=20 run forward and are applied at once (the queue drains, no TTL collapse).
        let running: Vec<InputCommand> = (1..=20u32)
            .map(|seq| {
                let mut command = wire_cmd(seq, 1.0, 0.0, false);
                command.run = true;
                command
            })
            .collect();
        assert_eq!(server.handle_input(peer, &InputPacket::new(running)), 20);
        server.step_n(20);
        assert_eq!(server.acked_seq(peer), 20);
        assert_eq!(server.queued_commands(peer), 0);
        // 21 jumps and 22 has a buttons mask; 23..=86 release the stick. Pushing 85 and 86
        // overflows the full queue and drops 21 (jump) and 22 (buttons) onto the carry.
        let queued: Vec<InputCommand> = (21..=86u32)
            .map(|seq| match seq {
                21 => wire_cmd(seq, 0.0, 0.0, true),
                22 => {
                    let mut command = wire_cmd(seq, 0.0, 0.0, false);
                    command.buttons = 2;
                    command
                }
                _ => wire_cmd(seq, 0.0, 0.0, false),
            })
            .collect();
        assert_eq!(server.handle_input(peer, &InputPacket::new(queued)), 66);
        {
            let entry = &server.peers[&peer];
            assert_eq!(entry.queue.len(), MAX_INPUT_QUEUE, "queue filled to the bound");
            assert!(entry.carry_jump, "the overflow carried the jump");
            assert_eq!(entry.carry_buttons, 2, "the overflow carried the buttons mask");
        }
        assert_eq!(server.accepted_seq(peer), Some(86));
        let state = server.state_of(peer).unwrap();
        assert!(
            horizontal_speed_of(&state) > 2.0,
            "the peer is running before the departure: {:?}",
            state.velocity
        );
        assert!(state.position[1] < 0.2, "the running peer is on the ground");
        (server, peer)
    }

    #[test]
    fn disabled_control_keeps_the_peer_neutral_for_0_1_3_10_54_ticks() {
        for wait_ticks in [0u32, 1, 3, 10, 54] {
            for new_id in [false, true] {
                let (mut server, old_peer) = server_peer_running_with_full_queue();
                let boundary = server.disable_control(old_peer).expect("known peer");
                assert_eq!(boundary.applied_seq, 20, "last processed number stays the boundary");
                assert_eq!(boundary.accepted_seq, 86, "accepted boundary reported");
                assert_eq!(boundary.dropped_queued, 64, "queued commands discarded");
                // The same transport id (return to the same number) or a new one (owner
                // change): both keep the disabled state.
                let peer = if new_id {
                    let moved = PeerId::new(0x8002);
                    assert!(server.move_peer(old_peer, moved), "owner change moves the state");
                    moved
                } else {
                    old_peer
                };
                {
                    let entry = &server.peers[&peer];
                    assert!(
                        entry.queue.is_empty() && entry.queue_ticks.is_empty(),
                        "queue cleared"
                    );
                    assert_eq!(entry.held_input, PlayerInput::default(), "axes cleared");
                    assert_eq!(entry.gap_ticks, INPUT_HOLD_TICKS, "hold window finished");
                    assert!(
                        !entry.carry_jump && entry.carry_buttons == 0,
                        "carried actions cleared"
                    );
                }
                let state = server.state_of(peer).unwrap();
                assert_eq!(state.acked_seq, 20, "last processed number announced");
                assert_eq!(server.accepted_seq(peer), Some(20), "accepted boundary on applied");
                let ground = state.position[1];
                let mut speed = horizontal_speed_of(&state);
                // Wait `wait_ticks` without input, then always the whole hold window: the
                // physics keeps running (coasting decelerates) but nothing accelerates or
                // lifts the peer and no discarded command is executed.
                for tick in 0..wait_ticks + INPUT_HOLD_TICKS {
                    server.step();
                    let state = server.state_of(peer).unwrap();
                    let next = horizontal_speed_of(&state);
                    assert!(
                        next <= speed + 1.0e-3,
                        "wait {wait_ticks} new_id {new_id} tick {tick}: no input accelerates the held peer ({speed} -> {next})"
                    );
                    assert!(
                        state.position[1] <= ground + 0.05 && state.velocity[1] <= 1.0e-3,
                        "wait {wait_ticks} new_id {new_id} tick {tick}: the discarded jump never fires (y {})",
                        state.position[1]
                    );
                    assert_eq!(
                        server.acked_seq(peer),
                        20,
                        "wait {wait_ticks} new_id {new_id} tick {tick}: no discarded command executed"
                    );
                    speed = next;
                }
                // Fresh input after the wait: the numbering continues after the boundary and
                // the peer moves and jumps again.
                let mut fresh = wire_cmd(21, 1.0, 0.0, true);
                fresh.run = true;
                assert_eq!(
                    server.handle_input(peer, &InputPacket::new(vec![fresh])),
                    1,
                    "the continued input after the boundary is accepted"
                );
                server.step_n(10);
                let state = server.state_of(peer).unwrap();
                assert_eq!(server.acked_seq(peer), 21, "the fresh command is applied");
                assert!(
                    horizontal_speed_of(&state) > 0.5,
                    "fresh input moves the peer again: {:?}",
                    state.velocity
                );
                assert!(
                    state.position[1] > ground + 0.05,
                    "a fresh jump after the transition lifts the peer (y {})",
                    state.position[1]
                );
            }
        }
    }

    #[test]
    fn restore_state_starts_restored_peers_with_control_disabled() {
        use crate::net_app::server_save::{SavedPeer, SavedPlayers};
        let mut server = server_players();
        let peer = PeerId::new(1);
        let resting = [12.0f32, 0.05, -7.0];
        let saved = SavedPlayers {
            tick: 42,
            host: None,
            peers: vec![SavedPeer {
                peer,
                state: gwe_net::PlayerState {
                    gait_phase: None,
                    peer,
                    acked_seq: 7,
                    position: resting,
                    velocity: [0.0, 0.0, -3.0],
                    yaw: 0.0,
                    pitch: 0.0,
                    grounded: true,
                    flags: PLAYER_FLAG_ALIVE | PLAYER_FLAG_GROUNDED,
                },
                last_accepted_seq: Some(10),
                last_applied_seq: 7,
                commands_applied: 7,
                queue: vec![
                    wire_cmd(8, 1.0, 0.0, true),
                    wire_cmd(9, 1.0, 0.0, false),
                    wire_cmd(10, 1.0, 0.0, false),
                ],
            }],
        };
        server.restore_state(&saved).expect("saved peer restores");
        assert_eq!(
            server.queued_commands(peer),
            0,
            "the saved queue of the broken connection is dropped on load"
        );
        assert_eq!(server.accepted_seq(peer), Some(7), "accepted boundary on applied");
        assert_eq!(server.acked_seq(peer), 7, "last processed number kept");
        assert_eq!(server.state_of(peer).unwrap().acked_seq, 7);
        {
            let entry = &server.peers[&peer];
            assert_eq!(entry.held_input, PlayerInput::default(), "no held axes after a load");
            assert_eq!(entry.gap_ticks, INPUT_HOLD_TICKS, "hold window finished");
            assert!(!entry.carry_jump && entry.carry_buttons == 0);
        }
        let ground = server.state_of(peer).unwrap().position[1];
        let mut speed = horizontal_speed_of(&server.state_of(peer).unwrap());
        for tick in 0..INPUT_HOLD_TICKS + 2 {
            server.step();
            let state = server.state_of(peer).unwrap();
            let next = horizontal_speed_of(&state);
            assert!(next <= speed + 1.0e-3, "tick {tick}: coasting only ({speed} -> {next})");
            assert!(
                state.position[1] <= ground + 0.05,
                "tick {tick}: the saved jump never fires (y {})",
                state.position[1]
            );
            assert_eq!(server.acked_seq(peer), 7, "tick {tick}: no saved command executed");
            speed = next;
        }
        let mut fresh = wire_cmd(8, 1.0, 0.0, true);
        fresh.run = true;
        assert_eq!(server.handle_input(peer, &InputPacket::new(vec![fresh])), 1);
        server.step_n(10);
        let state = server.state_of(peer).unwrap();
        assert_eq!(server.acked_seq(peer), 8, "the fresh command applied after the load");
        assert!(
            horizontal_speed_of(&state) > 0.5,
            "fresh input moves the loaded peer: {:?}",
            state.velocity
        );
        assert!(
            state.position[1] > ground + 0.05,
            "a fresh jump works after the load (y {})",
            state.position[1]
        );
    }
}
