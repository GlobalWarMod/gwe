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
use gwe_physics::PhysicsWorld;
use gwe_physics_rapier::RapierPhysicsWorld;
use gwe_render::ViewFocus;

use crate::player::{PlayerConfig, PlayerInput, PlayerSystem, SpawnReserve};
use crate::player_clock::{FixedClock, FIXED_DT};
use crate::water_field::WaterField;

/// Fixed simulation step of the server player tick (60 Hz, same as the client / game).
pub const PLAYER_DT: f32 = FIXED_DT;
/// Maximum queued unapplied commands per server peer (older ones are dropped when full).
pub const MAX_INPUT_QUEUE: usize = 64;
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
pub const REMOTE_SAMPLES: usize = 3;
/// `PlayerState::flags` bit: the player is alive.
pub const PLAYER_FLAG_ALIVE: u32 = 1 << 0;
/// `PlayerState::flags` bit: the capsule is grounded.
pub const PLAYER_FLAG_GROUNDED: u32 = 1 << 1;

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
            buttons: 0,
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
    queue: VecDeque<InputCommand>,
    last_accepted_seq: Option<u32>,
    last_applied_seq: u32,
    last_state: PlayerState,
    commands_applied: u64,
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
    /// Commands dropped because the peer queue was full.
    pub inputs_dropped: u64,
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
    host_state: Option<PlayerState>,
    tick: u64,
    stats: ServerPlayerStats,
    /// Spawn slots reserved by the live peers (plan 55/C6): a capsule created
    /// in the shared world is only visible to the physics queries after the
    /// next world step, so the server keeps its own authoritative reservation
    /// table to give two peers joining in the same tick different slots.
    spawn_reserve: SpawnReserve,
}

impl ServerPlayers {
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
            host_state: None,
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
        self.peers.insert(
            peer,
            ServerPeer {
                system,
                queue: VecDeque::new(),
                last_accepted_seq: None,
                last_applied_seq: 0,
                last_state: state,
                commands_applied: 0,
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

    /// Wave 23C: re-keys a simulated peer to a new peer id, keeping its controller, queued
    /// input, input sequence watermark and authoritative state (session resume). Returns
    /// `true` when `old` existed (or, for `old == new`, is present); a collision with an
    /// existing `new` peer leaves both untouched and returns `false`.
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
    }

    /// Enqueues input commands of `packet` for `peer`: stale/duplicate `seq` values are dropped,
    /// the queue is bounded by [`MAX_INPUT_QUEUE`] (drops the oldest unapplied command when
    /// full). Returns the number of newly accepted commands.
    pub fn handle_input(&mut self, peer: PeerId, packet: &InputPacket) -> usize {
        let Some(peer_state) = self.peers.get_mut(&peer) else {
            return 0;
        };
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
                peer_state.queue.pop_front();
                self.stats.inputs_dropped += 1;
            }
            peer_state.last_accepted_seq = Some(command.seq);
            peer_state.queue.push_back(command);
            accepted += 1;
            self.stats.inputs_accepted += 1;
        }
        accepted
    }

    /// Advances the server player simulation by one 60 Hz tick: every peer with a queued command
    /// consumes exactly one command and steps its controller; peers without input stay frozen.
    pub fn step(&mut self) {
        let started = std::time::Instant::now();
        let Self {
            world,
            config,
            peers,
            stats,
            ..
        } = self;
        for (&peer, peer_state) in peers.iter_mut() {
            let Some(command) = peer_state.queue.pop_front() else {
                continue;
            };
            peer_state.system.controller.player.yaw = command.yaw;
            peer_state.system.controller.player.pitch =
                crate::player::clamp_pitch(command.pitch, config.max_pitch);
            let input = input_from_command(&command);
            match peer_state
                .system
                .apply(&input, PLAYER_DT, Some(world))
            {
                Ok(_) => {
                    peer_state.last_applied_seq = command.seq;
                    peer_state.commands_applied += 1;
                    stats.inputs_applied += 1;
                }
                Err(error) => {
                    log::warn!(
                        "net: server player step failed for peer {}: {error}",
                        peer.raw()
                    );
                }
            }
            peer_state.last_state =
                state_from_player(peer, peer_state.last_applied_seq, &peer_state.system, world);
        }
        self.tick = self.tick.wrapping_add(1);
        self.stats.ticks += 1;
        let elapsed = started.elapsed().as_secs_f64();
        self.stats.step_seconds += elapsed;
        if elapsed > self.stats.worst_tick_seconds {
            self.stats.worst_tick_seconds = elapsed;
        }
    }

    /// Plan 66 C2: prepares the input stream of `peer` for a resumed connection.
    ///
    /// Commands accepted for the previous connection but not applied yet are discarded
    /// (their sender is gone and the client will resynchronise from the authoritative
    /// state), which moves the accepted boundary back onto the applied boundary
    /// (`PlayerState.acked_seq`). Returns both boundaries and the number of dropped
    /// queued commands; `None` for an unknown peer.
    pub fn resume_input_stream(&mut self, peer: PeerId) -> Option<InputBoundary> {
        let entry = self.peers.get_mut(&peer)?;
        let applied_seq = entry.last_applied_seq;
        let accepted_seq = entry.last_accepted_seq.unwrap_or(applied_seq);
        let dropped_queued = entry.queue.len();
        entry.queue.clear();
        entry.last_accepted_seq = if entry.last_accepted_seq.is_some() {
            Some(applied_seq)
        } else {
            None
        };
        // Announce exactly the applied boundary in the next authoritative state: the client
        // continues its numbering from `acked_seq + 1`.
        entry.last_state.acked_seq = applied_seq;
        Some(InputBoundary {
            applied_seq,
            accepted_seq,
            dropped_queued,
        })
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
            self.peers.insert(
                saved_peer.peer,
                ServerPeer {
                    system,
                    queue: saved_peer.queue.iter().copied().collect(),
                    last_accepted_seq: saved_peer.last_accepted_seq,
                    last_applied_seq: saved_peer.last_applied_seq,
                    last_state,
                    commands_applied: saved_peer.commands_applied,
                },
            );
        }
        self.tick = saved.tick;
        Ok(())
    }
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
    /// Authoritative local states processed.
    pub acks_received: u64,
    /// Acks whose error was below [`PREDICT_IGNORE_M`] (no correction).
    pub ignored: u64,
    /// Acks corrected smoothly (residual nudged into the capsule).
    pub smoothed: u64,
    /// Acks that snapped to the authoritative state.
    pub snapped: u64,
    /// Last measured prediction error at an acknowledged sequence (m).
    pub last_error_m: f32,
    /// Worst measured prediction error (m).
    pub max_error_m: f32,
    /// Worst measured vertical error (m).
    pub max_vertical_error_m: f32,
    /// Pending (unacknowledged) commands at the last check.
    pub pending: usize,
    /// Commands replayed after a snap (CPU cost indicator).
    pub replay_steps: u64,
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

/// Predicted position recorded after a command was applied locally.
#[derive(Clone, Copy, Debug)]
struct PredictedSample {
    seq: u32,
    position: Vec3,
}

/// Client-side local player predictor + reconciler (see the [module docs](self)).
pub struct ClientPredictor {
    next_seq: u32,
    tick: u64,
    pending: VecDeque<InputCommand>,
    history: VecDeque<PredictedSample>,
    clock: FixedClock,
    pending_jump: bool,
    synced: bool,
    /// Latest authoritative state of the local peer (applied in the next step).
    auth: Option<PlayerState>,
    /// Smooth correction residual still to nudge into the capsule (m).
    correction: Vec3,
    /// Newest authoritative ack sequence already processed.
    last_ack: u32,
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
            synced: false,
            auth: None,
            correction: Vec3::ZERO,
            last_ack: 0,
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

    /// Residual smooth-correction offset still to apply (m).
    pub fn correction_len(&self) -> f32 {
        self.correction.length()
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
    pub fn on_states(&mut self, packet: &PlayerStatesPacket, local_peer: PeerId) {
        let Some(state) = packet.player(local_peer) else {
            return;
        };
        if let Some(current) = self.auth {
            if seq_after(current.acked_seq, state.acked_seq) {
                return;
            }
        }
        // Before the first sync `last_ack` is only a placeholder (`0`): the first
        // authoritative state of a resumed session may carry any boundary, including one
        // near the wrap (`u32::MAX`), which the wrap-aware order would call older than 0.
        if self.synced && seq_after(self.last_ack, state.acked_seq) {
            return;
        }
        self.auth = Some(*state);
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
        self.last_ack = auth.acked_seq;
        // Plan 66 C2: the first command of this connection continues after the boundary the
        // host acknowledged in the authoritative state (a resumed session keeps its stream
        // numbering; a fresh session starts at 1 because `acked_seq == 0`). Before the first
        // valid command the client sends nothing (`step_frame` returns 0 until `synced`).
        self.next_seq = seq_next(auth.acked_seq);
        self.pending.clear();
        self.history.clear();
        self.history.push_back(PredictedSample {
            seq: auth.acked_seq,
            position: player.controller.player.position,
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
        } else if input.jump {
            self.pending_jump = true;
        }
        self.reconcile(player, shared.as_deref_mut())?;
        let steps = self.clock.advance(frame_dt, paused);
        for index in 0..steps {
            let mut step_input = *input;
            step_input.jump = index == 0 && self.pending_jump;
            if index == 0 {
                self.pending_jump = false;
            }
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1).max(1);
            self.tick = self.tick.wrapping_add(1);
            let command = command_from_input(
                &step_input,
                player.controller.player.yaw,
                player.controller.player.pitch,
                seq,
                Tick::new(self.tick),
            );
            player.controller.player.yaw = command.yaw;
            player.controller.player.pitch = crate::player::clamp_pitch(
                command.pitch,
                player.controller.cfg.max_pitch,
            );
            let command_input = input_from_command(&command);
            player.apply(&command_input, PLAYER_DT, shared.as_deref_mut())?;
            // Smooth reconciliation residual: nudge the capsule a bounded slice per step so
            // the local input keeps driving the movement while the error decays.
            if self.correction.length_squared() > 1.0e-8 {
                let decay = 1.0 - (-CORRECTION_RATE * PLAYER_DT).exp();
                let mut delta = self.correction * decay;
                let max_step = CORRECTION_MAX_SPEED * PLAYER_DT;
                let len = delta.length();
                if len > max_step {
                    delta *= max_step / len;
                }
                if delta.length() > 1.0e-6 {
                    player.nudge_position(delta, shared.as_deref_mut())?;
                    self.correction -= delta;
                }
                if self.correction.length() < 1.0e-3 {
                    self.correction = Vec3::ZERO;
                }
            }
            self.pending.push_back(command);
            while self.pending.len() > MAX_PENDING_COMMANDS {
                self.pending.pop_front();
            }
            self.history.push_back(PredictedSample {
                seq,
                position: player.controller.player.position,
            });
            while self.history.len() > MAX_PENDING_COMMANDS + 8 {
                self.history.pop_front();
            }
            self.stats.commands_generated += 1;
            self.dirty = true;
        }
        if !paused {
            player.set_alpha(self.clock.alpha());
        }
        self.stats.pending = self.pending.len();
        Ok(steps as usize)
    }

    /// Reconciles the prediction against the latest authoritative local state (ack).
    fn reconcile(
        &mut self,
        player: &mut PlayerSystem,
        mut shared: Option<&mut RapierPhysicsWorld>,
    ) -> Result<(), String> {
        let Some(auth) = self.auth.take() else {
            self.prune_acked_pending(None);
            return Ok(());
        };
        if seq_after(self.last_ack, auth.acked_seq) {
            return Ok(());
        }
        let started = std::time::Instant::now();
        self.stats.acks_received += 1;
        let ack = auth.acked_seq;
        self.last_ack = ack;
        let predicted = self
            .history
            .iter()
            .rev()
            .find(|sample| sample.seq == ack)
            .map(|sample| sample.position);
        let Some(predicted) = predicted else {
            // No sample for that sequence (very old ack): just drop acked commands.
            self.prune_acked_pending(Some(ack));
            self.stats.reconcile_seconds += started.elapsed().as_secs_f64();
            return Ok(());
        };
        // The smooth correction residual is not applied instantly to the capsule, so the
        // effective prediction is `recorded position + remaining correction`: comparing the
        // authoritative state against that avoids re-correcting the same residual every ack
        // while it decays (no oscillation).
        let predicted_effective = predicted + self.correction;
        let auth_pos = Vec3::new(auth.position[0], auth.position[1], auth.position[2]);
        let error = auth_pos - predicted_effective;
        let horizontal = (error.x * error.x + error.z * error.z).sqrt();
        let vertical = error.y.abs();
        self.stats.last_error_m = error.length();
        if self.stats.last_error_m > self.stats.max_error_m {
            self.stats.max_error_m = self.stats.last_error_m;
        }
        if vertical > self.stats.max_vertical_error_m {
            self.stats.max_vertical_error_m = vertical;
        }
        if horizontal <= PREDICT_IGNORE_M && vertical <= PREDICT_IGNORE_M {
            self.stats.ignored += 1;
            self.prune_acked_pending(Some(ack));
            self.stats.reconcile_seconds += started.elapsed().as_secs_f64();
            return Ok(());
        }
        if horizontal > PREDICT_SNAP_M || vertical > PREDICT_SNAP_HALF_M {
            // Large error: restore the authoritative state and replay the pending commands.
            self.stats.snapped += 1;
            self.prune_history(ack);
            self.prune_acked_pending(Some(ack));
            let replay: Vec<InputCommand> = self.pending.iter().copied().collect();
            self.restore_from_auth(&auth, player, shared.as_deref_mut())?;
            self.correction = Vec3::ZERO;
            for command in &replay {
                apply_command_to_player(player, command, shared.as_deref_mut())?;
                if let Some(sample) = self
                    .history
                    .iter_mut()
                    .find(|sample| sample.seq == command.seq)
                {
                    sample.position = player.controller.player.position;
                } else {
                    self.history.push_back(PredictedSample {
                        seq: command.seq,
                        position: player.controller.player.position,
                    });
                }
                self.stats.replay_steps += 1;
            }
            if let Some(sample) = self
                .history
                .iter_mut()
                .find(|sample| sample.seq == ack)
            {
                sample.position = auth_pos;
            }
            self.stats.reconcile_seconds += started.elapsed().as_secs_f64();
            return Ok(());
        }
        // Medium error: remember the residual; the fixed steps nudge it into the capsule
        // (never snapping, never fighting the local input).
        self.stats.smoothed += 1;
        let residual = error;
        let max_residual = PREDICT_SNAP_M;
        let len = residual.length();
        let residual = if len > max_residual {
            residual * (max_residual / len)
        } else {
            residual
        };
        self.correction += residual;
        let total = self.correction.length();
        if total > max_residual {
            self.correction *= max_residual / total;
        }
        self.history.push_back(PredictedSample {
            seq: ack,
            position: auth_pos,
        });
        self.prune_acked_pending(Some(ack));
        self.prune_history(ack);
        self.stats.reconcile_seconds += started.elapsed().as_secs_f64();
        Ok(())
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

    /// Builds the `InputPacket` to send now: up to [`MAX_INPUT_COMMANDS`] newest unacknowledged
    /// commands (oldest first). Sent when new commands were generated or every
    /// [`INPUT_RESEND_MS`] while anything stays unacknowledged; `None` when nothing is due.
    pub fn input_packet(&mut self, now_ms: u64) -> Option<InputPacket> {
        if self.pending.is_empty() {
            return None;
        }
        let due = self.dirty || now_ms.saturating_sub(self.last_send_ms) >= INPUT_RESEND_MS;
        if !due {
            return None;
        }
        let start = self.pending.len().saturating_sub(MAX_INPUT_COMMANDS);
        let commands: Vec<InputCommand> = self.pending.iter().skip(start).copied().collect();
        self.last_send_ms = now_ms;
        self.dirty = false;
        self.stats.input_packets += 1;
        self.stats.commands_sent += commands.len() as u64;
        Some(InputPacket::new(commands))
    }
}

impl Default for ClientPredictor {
    fn default() -> Self {
        Self::new()
    }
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
    player.apply(&input, PLAYER_DT, shared).map(|_| ())
}

// ---------------------------------------------------------------------------------------------
// Remote player interpolation / extrapolation
// ---------------------------------------------------------------------------------------------

/// One buffered remote state sample.
#[derive(Clone, Copy, Debug)]
struct RemoteSample {
    at_ms: u64,
    state: PlayerState,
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
            samples.push_back(RemoteSample {
                at_ms: now_ms,
                state: state.sanitized(),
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
        if target <= samples.front()?.at_ms as f64 {
            let first = samples.front()?;
            view = view_from_state(peer, &first.state);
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
                view.extrapolated_ms = extrap_ms;
            }
            return Some(view);
        }
        // Interpolate between the bracketing pair.
        let mut pair: Option<(&RemoteSample, &RemoteSample)> = None;
        for window in samples.iter().collect::<Vec<_>>().windows(2) {
            if window[0].at_ms as f64 <= target && target <= window[1].at_ms as f64 {
                pair = Some((window[0], window[1]));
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
        assert!(
            stats.max_error_m <= PREDICT_IGNORE_M + 0.01,
            "prediction error stays within the ignore band: {stats:?}"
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
        assert_eq!(players.buffered_samples(), REMOTE_SAMPLES);
        assert!(players.contains(remote));
        assert!(!players.contains(local), "local peer is never a remote actor");

        // Interpolation at now - 100 ms: now 250 -> target 150 -> between samples at 100/200.
        let mid = players.sample(remote, 250).unwrap();
        assert!((mid.position[0] - 1.5).abs() < 1e-4, "interpolated x {}", mid.position[0]);
        assert_eq!(mid.extrapolated_ms, 0.0);
        assert!(!mid.is_extrapolated());
        // Yaw interpolation takes the short way across the ±pi seam.
        assert!(mid.yaw.abs() > 2.9, "yaw across the seam: {}", mid.yaw);

        // Early sample (now 50 -> target 0, at the first sample): first sample held.
        let early = players.sample(remote, 50).unwrap();
        assert!((early.position[0] - 0.0).abs() < 1e-4);

        // Extrapolation: now 350 -> target 250, newest sample at 200 -> 50 ms extrapolated.
        let extrap = players.sample(remote, 350).unwrap();
        assert!((extrap.extrapolated_ms - 50.0).abs() < 1e-3, "{extrap:?}");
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
                stats.max_error_m <= 0.06,
                "{name} prediction error bounded: {stats:?}"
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
}
