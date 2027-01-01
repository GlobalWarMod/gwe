//! Protocol messages (D27, wave 21A): handshake, keep-alive, player input, snapshot deltas,
//! snapshot requests, RPC envelopes and clean disconnect.
//!
//! Every message is encoded as `tag: u8` followed by its payload; [`NetMessage::encode_envelope`]
//! prefixes the packet with [`PROTOCOL_VERSION`] as a varint so a build mismatch is rejected
//! before any payload is parsed ([`NetError::UnsupportedProtocol`]).
//!
//! # Message list
//!
//! | tag | message | direction | purpose |
//! |---|---|---|---|
//! | 1 | [`ClientHello`] | client -> server | protocol/level/config compatibility fingerprint |
//! | 2 | [`ServerWelcome`] | server -> client | assigned [`PeerId`], server tick, limits |
//! | 3 | [`ServerReject`] | server -> client | handshake refused (code + reason) |
//! | 4 | [`Ping`] | both | RTT probe (echoed tick) |
//! | 5 | [`Pong`] | both | RTT reply |
//! | 6 | [`InputPacket`] | client -> server | newest [`InputCommand`] + up to 32 recent ones |
//! | 7 | [`SnapshotDelta`] | server -> client | world snapshot delta (see [`crate::delta`]) |
//! | 8 | [`SnapshotRequest`] | client -> server | "I lost the base, send a full snapshot" |
//! | 9 | [`RpcCall`] | both | named call with opaque argument bytes (Lua) |
//! | 10 | [`Disconnect`] | both | clean disconnect with a reason |
//! | 11 | [`SnapshotAck`](crate::replication::SnapshotAck) | client -> server | last applied snapshot tick (delta baseline acknowledgement) |
//! | 12 | [`PlayerStatesPacket`] | server -> client | authoritative per-peer player state (ack seq, position, velocity, angles, flags) |
//! | 13 | [`IntentPacket`](crate::intents::IntentPacket) | client -> server | one validated gameplay intent (`Fire`, `Reload`, `Interact`, `Use`, `Pickup`; wave 22C) |
//! | 14 | [`GameEventPacket`](crate::intents::GameEventPacket) | server -> client | authoritative gameplay events (`Damage`, `Death`, `ItemPicked`, `Sound`, `AnimEvent`; wave 22C) |
//! | 15 | [`IntentReject`](crate::intents::IntentReject) | server -> client | refusal of an intent (seq, kind, code, reason; wave 22C) |
//! | 16 | [`ResumeHello`] | client -> server | optional session-resume capability/token (wave 23C; `0` = request a token) |
//! | 17 | [`SessionToken`] | server -> client | issued resume token (fresh join) or resume confirmation (reconnect, wave 23C) |
//! | 18 | [`SnapshotPart`] | server -> client | one part of a split full snapshot (plan 53 N2: build id, index/count, total bytes/spawns, checksum) |
//! | 19 | [`RagdollDelta`] | server -> client | NPC ragdoll pose changes and removals |
//!
//! Snapshot lifecycle records (`spawns`/`despawns`) travel inside [`SnapshotDelta`] (see
//! [`crate::replication`]), so a delta packet is atomic relative to its base tick.
//!
//! # Channels and cadence (wave 22B, implemented by `gwe-app`)
//!
//! * `Input` — client -> server, `Unreliable`, sent at the client fixed 60 Hz cadence (and
//!   re-sent every ~50 ms while a command is unacknowledged). Carries up to
//!   [`MAX_INPUT_COMMANDS`] unacknowledged commands (oldest first); the server dedupes by seq
//!   and consumes at most one command per 60 Hz tick.
//! * `PlayerStates` — server -> client, `Unreliable`, broadcast at 30 Hz (every second server
//!   tick) and immediately on join/leave. The packet is a complete list of every player peer
//!   (`PeerId::SERVER` for the host player when it exists, plus every joined client); each
//!   entry acknowledges `acked_seq` — the last input command the server applied for that peer.

use crate::codec::{
    dequantize_angle_u16, dequantize_axis, quantize_angle_u16, quantize_axis, NetReader, NetWriter,
};
use crate::delta::SnapshotDelta;
use crate::error::NetError;
use crate::ragdolls::RagdollDelta;
use crate::replication::{SnapshotAck, SpawnRecord};
use crate::types::{PeerId, Tick, PROTOCOL_VERSION};
use crate::intents::{GameEventPacket, IntentPacket, IntentReject};

/// Maximum byte length of a string field (level name, player name, RPC name, reject reason).
pub const MAX_STRING_BYTES: usize = 1024;
/// Maximum byte length of [`RpcCall::args`].
pub const MAX_RPC_ARGS: usize = 32 * 1024;
/// Maximum number of [`InputCommand`]s in one [`InputPacket`] (newest last).
pub const MAX_INPUT_COMMANDS: usize = 32;
/// Maximum number of [`PlayerState`] entries in one [`PlayerStatesPacket`] (host + 64 clients).
pub const MAX_PLAYER_STATES: usize = 65;
/// Highest client peer id accepted in a [`PlayerState`] (`PeerId(0)` is the host player).
const MAX_PLAYER_PEER_RAW: u16 = 0xFFFE;
/// Flags byte of [`InputCommand`]: jump bit.
const INPUT_FLAG_JUMP: u8 = 1 << 0;
/// Flags byte of [`InputCommand`]: run (Shift) bit.
const INPUT_FLAG_RUN: u8 = 1 << 1;
/// Flags byte of [`InputCommand`]: sprint (Shift + Crouch) bit.
const INPUT_FLAG_SPRINT: u8 = 1 << 2;
/// Every defined bit of the [`InputCommand`] flags byte.
const INPUT_FLAGS_ALL: u8 = INPUT_FLAG_JUMP | INPUT_FLAG_RUN | INPUT_FLAG_SPRINT;
/// Maximum accepted flags byte (`7`).
pub const INPUT_FLAGS_MAX: u8 = INPUT_FLAGS_ALL;

const TAG_CLIENT_HELLO: u8 = 1;
const TAG_SERVER_WELCOME: u8 = 2;
const TAG_SERVER_REJECT: u8 = 3;
const TAG_PING: u8 = 4;
const TAG_PONG: u8 = 5;
const TAG_INPUT: u8 = 6;
const TAG_DELTA: u8 = 7;
const TAG_SNAPSHOT_REQUEST: u8 = 8;
const TAG_RPC: u8 = 9;
const TAG_DISCONNECT: u8 = 10;
const TAG_SNAPSHOT_ACK: u8 = 11;
const TAG_PLAYER_STATES: u8 = 12;
const TAG_INTENT: u8 = 13;
const TAG_GAME_EVENTS: u8 = 14;
const TAG_INTENT_REJECT: u8 = 15;
const TAG_RESUME_HELLO: u8 = 16;
const TAG_SESSION_TOKEN: u8 = 17;
const TAG_SNAPSHOT_PART: u8 = 18;
const TAG_RAGDOLL_DELTA: u8 = 19;

/// Maximum number of [`SnapshotPart`] messages of one split full snapshot (plan 53 N2).
pub const MAX_SNAPSHOT_PARTS: u32 = 1024;
/// Maximum total wire bytes of one split full snapshot (`4 MiB`; bounds client assembly).
pub const MAX_SNAPSHOT_TOTAL_BYTES: usize = 4 * 1024 * 1024;

// ---------------------------------------------------------------------------------------------
// Handshake
// ---------------------------------------------------------------------------------------------

/// The level/config identity a server expects from its clients.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelFingerprint {
    /// Level name (e.g. `"factory"`).
    pub level: String,
    /// Hash of the key VFS config files.
    pub configs_hash: u64,
    /// Hash of `level.geom`.
    pub geom_hash: u64,
    /// Hash of `level.cform`.
    pub cform_hash: u64,
}

/// `ClientHello`: the first message a client sends; carries the compatibility fingerprint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientHello {
    /// [`PROTOCOL_VERSION`] the client speaks.
    pub protocol: u32,
    /// Level name (e.g. `"factory"`).
    pub level: String,
    /// Hash of the key VFS config files.
    pub configs_hash: u64,
    /// Hash of `level.geom`.
    pub geom_hash: u64,
    /// Hash of `level.cform`.
    pub cform_hash: u64,
    /// Player name (display only).
    pub name: String,
}

impl ClientHello {
    /// The fingerprint the server compares with its own level.
    pub fn fingerprint(&self) -> LevelFingerprint {
        LevelFingerprint {
            level: self.level.clone(),
            configs_hash: self.configs_hash,
            geom_hash: self.geom_hash,
            cform_hash: self.cform_hash,
        }
    }

    /// Checks the hello against the server protocol version and level fingerprint.
    ///
    /// Returns a [`ServerReject`] with the first mismatch found (protocol, level, configs,
    /// geom, cform) — the session layer sends that reject back and drops the peer.
    pub fn check_against(
        &self,
        server_protocol: u32,
        expected: &LevelFingerprint,
    ) -> Result<(), ServerReject> {
        if self.protocol != server_protocol {
            return Err(ServerReject::new(
                RejectCode::ProtocolVersion,
                format!(
                    "protocol mismatch: client {}, server {}",
                    self.protocol, server_protocol
                ),
            ));
        }
        if self.level != expected.level {
            return Err(ServerReject::new(
                RejectCode::LevelMismatch,
                format!(
                    "level mismatch: client '{}', server '{}'",
                    self.level, expected.level
                ),
            ));
        }
        if self.configs_hash != expected.configs_hash {
            return Err(ServerReject::new(
                RejectCode::ConfigsMismatch,
                format!(
                    "configs hash mismatch: client {:#018x}, server {:#018x}",
                    self.configs_hash, expected.configs_hash
                ),
            ));
        }
        if self.geom_hash != expected.geom_hash {
            return Err(ServerReject::new(
                RejectCode::GeomMismatch,
                format!(
                    "level.geom hash mismatch: client {:#018x}, server {:#018x}",
                    self.geom_hash, expected.geom_hash
                ),
            ));
        }
        if self.cform_hash != expected.cform_hash {
            return Err(ServerReject::new(
                RejectCode::CformMismatch,
                format!(
                    "level.cform hash mismatch: client {:#018x}, server {:#018x}",
                    self.cform_hash, expected.cform_hash
                ),
            ));
        }
        Ok(())
    }

    fn encode(&self, w: &mut NetWriter) {
        w.write_varint_u32(self.protocol);
        w.write_str(&self.level);
        w.write_u64_le(self.configs_hash);
        w.write_u64_le(self.geom_hash);
        w.write_u64_le(self.cform_hash);
        w.write_str(&self.name);
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(Self {
            protocol: r.read_varint_u32()?,
            level: r.read_string("level", MAX_STRING_BYTES)?,
            configs_hash: r.read_u64_le()?,
            geom_hash: r.read_u64_le()?,
            cform_hash: r.read_u64_le()?,
            name: r.read_string("name", MAX_STRING_BYTES)?,
        })
    }
}

/// Machine-readable reason of a handshake rejection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RejectCode {
    /// Anything not covered by the specific codes.
    Other = 0,
    /// [`PROTOCOL_VERSION`] differs.
    ProtocolVersion = 1,
    /// Level names differ.
    LevelMismatch = 2,
    /// Config hashes differ.
    ConfigsMismatch = 3,
    /// `level.geom` hashes differ.
    GeomMismatch = 4,
    /// `level.cform` hashes differ.
    CformMismatch = 5,
    /// The server has no free client slot.
    ServerFull = 6,
    /// The client did not finish the handshake in time.
    Timeout = 7,
}

impl RejectCode {
    /// Wire discriminant.
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire discriminant.
    pub const fn from_u8(raw: u8) -> Option<RejectCode> {
        match raw {
            0 => Some(RejectCode::Other),
            1 => Some(RejectCode::ProtocolVersion),
            2 => Some(RejectCode::LevelMismatch),
            3 => Some(RejectCode::ConfigsMismatch),
            4 => Some(RejectCode::GeomMismatch),
            5 => Some(RejectCode::CformMismatch),
            6 => Some(RejectCode::ServerFull),
            7 => Some(RejectCode::Timeout),
            _ => None,
        }
    }
}

/// `ServerReject`: the handshake was refused; `reason` is a human-readable diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerReject {
    /// Machine-readable reason.
    pub code: RejectCode,
    /// Diagnostic text (logs / connection screen).
    pub reason: String,
}

impl ServerReject {
    /// Creates a reject with a code and a reason string.
    pub fn new(code: RejectCode, reason: String) -> Self {
        Self { code, reason }
    }

    fn encode(&self, w: &mut NetWriter) {
        w.write_u8(self.code.as_u8());
        w.write_str(&self.reason);
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let raw = r.read_u8()?;
        let code = RejectCode::from_u8(raw).ok_or(NetError::InvalidRejectCode(raw))?;
        Ok(Self {
            code,
            reason: r.read_string("reject reason", MAX_STRING_BYTES)?,
        })
    }
}

/// `ServerWelcome`: sent by the server after a successful handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerWelcome {
    /// Protocol version of the server ([`PROTOCOL_VERSION`]).
    pub protocol: u32,
    /// Peer id assigned to the client ([`PeerId::FIRST_CLIENT`]..`= PeerId::LAST_CLIENT`).
    pub peer: PeerId,
    /// Current server tick; the initial full snapshot starts at this tick.
    pub tick: Tick,
    /// Maximum number of clients the server accepts.
    pub max_clients: u16,
    /// Server display name.
    pub server_name: String,
}

impl ServerWelcome {
    fn encode(&self, w: &mut NetWriter) {
        w.write_varint_u32(self.protocol);
        w.write_u16_le(self.peer.raw());
        w.write_varint_u64(self.tick.raw());
        w.write_u16_le(self.max_clients);
        w.write_str(&self.server_name);
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(Self {
            protocol: r.read_varint_u32()?,
            peer: PeerId::new(r.read_u16_le()?),
            tick: Tick::new(r.read_varint_u64()?),
            max_clients: r.read_u16_le()?,
            server_name: r.read_string("server name", MAX_STRING_BYTES)?,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Keep-alive
// ---------------------------------------------------------------------------------------------

/// `Ping`: RTT probe; `tick` is echoed back in the [`Pong`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ping {
    /// Sender tick (or any monotonic marker) to measure the round-trip time against.
    pub tick: Tick,
}

/// `Pong`: echo of a [`Ping`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pong {
    /// The tick echoed from the [`Ping`].
    pub tick: Tick,
}

// ---------------------------------------------------------------------------------------------
// Player input
// ---------------------------------------------------------------------------------------------

/// One player input sample (D27, wave 22B).
///
/// `axes[0]` is forward/back, `axes[1]` is right/left, both in `-1.0..=1.0` and quantized to
/// `u16` (error ≤ 3.1e-5); `yaw`/`pitch` are quantized to `u16` over a full turn (error
/// ≤ 4.79e-5 rad). `jump`/`run`/`sprint` travel in one flags byte whose reserved bits are
/// rejected on decode ([`NetError::InvalidInputFlags`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InputCommand {
    /// Client simulation tick the command was generated for.
    pub tick: Tick,
    /// Monotonic sequence number (`0..`), used for ack/reconciliation.
    pub seq: u32,
    /// Movement axes `[forward, right]`, each `-1.0..=1.0`.
    pub axes: [f32; 2],
    /// View yaw in radians.
    pub yaw: f32,
    /// View pitch in radians.
    pub pitch: f32,
    /// Button bitmask (game-defined; e.g. fire/reload/use).
    pub buttons: u32,
    /// Jump intent.
    pub jump: bool,
    /// Run modifier (Shift): `run_speed`.
    pub run: bool,
    /// Sprint modifier (Shift + Crouch): `sprint_speed`.
    pub sprint: bool,
}

impl InputCommand {
    /// Packs the movement flags (`jump`/`run`/`sprint`) into the wire flags byte.
    pub fn flags(&self) -> u8 {
        (if self.jump { INPUT_FLAG_JUMP } else { 0 })
            | (if self.run { INPUT_FLAG_RUN } else { 0 })
            | (if self.sprint { INPUT_FLAG_SPRINT } else { 0 })
    }

    /// Replaces the movement flags from a wire flags byte; reserved bits are rejected.
    pub fn set_flags(&mut self, flags: u8) -> Result<(), NetError> {
        if flags & !INPUT_FLAGS_ALL != 0 {
            return Err(NetError::InvalidInputFlags(flags));
        }
        self.jump = flags & INPUT_FLAG_JUMP != 0;
        self.run = flags & INPUT_FLAG_RUN != 0;
        self.sprint = flags & INPUT_FLAG_SPRINT != 0;
        Ok(())
    }

    /// Clamps/normalizes the command fields into the legal wire domain (axes `-1..=1`,
    /// `NaN` axes to `0`, non-finite angles to `0`) so a locally built command matches what
    /// the server decodes.
    pub fn sanitized(mut self) -> Self {
        for axis in &mut self.axes {
            *axis = if axis.is_nan() { 0.0 } else { axis.clamp(-1.0, 1.0) };
        }
        if !self.yaw.is_finite() {
            self.yaw = 0.0;
        }
        if !self.pitch.is_finite() {
            self.pitch = 0.0;
        }
        self
    }

    fn encode(&self, w: &mut NetWriter) {
        w.write_varint_u64(self.tick.raw());
        w.write_varint_u32(self.seq);
        w.write_u16_le(quantize_axis(self.axes[0]));
        w.write_u16_le(quantize_axis(self.axes[1]));
        w.write_u16_le(quantize_angle_u16(self.yaw));
        w.write_u16_le(quantize_angle_u16(self.pitch));
        w.write_varint_u32(self.buttons);
        w.write_u8(self.flags());
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let tick = Tick::new(r.read_varint_u64()?);
        let seq = r.read_varint_u32()?;
        let axes = [
            dequantize_axis(r.read_u16_le()?),
            dequantize_axis(r.read_u16_le()?),
        ];
        let yaw = dequantize_angle_u16(r.read_u16_le()?);
        let pitch = dequantize_angle_u16(r.read_u16_le()?);
        let buttons = r.read_varint_u32()?;
        let flags = r.read_u8()?;
        let mut command = Self {
            tick,
            seq,
            axes,
            yaw,
            pitch,
            buttons,
            jump: false,
            run: false,
            sprint: false,
        };
        command.set_flags(flags)?;
        Ok(command)
    }
}

/// `InputPacket`: the newest [`InputCommand`] plus up to [`MAX_INPUT_COMMANDS`] recent commands
/// repeated for redundancy against packet loss (oldest first, newest last).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct InputPacket {
    /// Commands, oldest first; the newest one is last ([`InputPacket::latest`]).
    pub commands: Vec<InputCommand>,
}

impl InputPacket {
    /// Wraps a list of commands (oldest first).
    pub fn new(commands: Vec<InputCommand>) -> Self {
        Self { commands }
    }

    /// Builds a packet from a command history, keeping only the newest
    /// [`MAX_INPUT_COMMANDS`] commands.
    pub fn from_history(history: &[InputCommand]) -> Self {
        let start = history.len().saturating_sub(MAX_INPUT_COMMANDS);
        Self {
            commands: history[start..].to_vec(),
        }
    }

    /// The newest command in the packet.
    pub fn latest(&self) -> Option<&InputCommand> {
        self.commands.last()
    }

    fn encode(&self, w: &mut NetWriter) {
        // Only the newest MAX_INPUT_COMMANDS commands are written; the decoder enforces the cap.
        let start = self.commands.len().saturating_sub(MAX_INPUT_COMMANDS);
        let commands = &self.commands[start..];
        w.write_varint_u32(commands.len() as u32);
        for command in commands {
            command.encode(w);
        }
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let count = r.read_varint_u32()? as usize;
        if count > MAX_INPUT_COMMANDS {
            return Err(NetError::CountLimit {
                what: "input commands",
                count,
                max: MAX_INPUT_COMMANDS,
            });
        }
        let mut commands = Vec::with_capacity(count);
        for _ in 0..count {
            commands.push(InputCommand::decode(r)?);
        }
        Ok(Self { commands })
    }
}

// ---------------------------------------------------------------------------------------------
// Authoritative player state (wave 22B)
// ---------------------------------------------------------------------------------------------

/// Authoritative simulation state of one player peer (D27, wave 22B).
///
/// Produced by the server-side `PlayerController` of the peer and sent in
/// [`PlayerStatesPacket`]. `acked_seq` acknowledges every [`InputCommand`] with `seq <= acked_seq`
/// (the server applied it); the client removes those from its pending input list and reconciles
/// its prediction against `position`/`velocity`/`grounded`.
///
/// Wire precision: `gait_phase` is a Q16.16 cycle counter (u32 LE), with
/// `u32::MAX` reserved for unavailable phase data.
/// `position` is the codec position (1/128 m, worst-case error 3.9 mm); `yaw` and
/// `pitch` are `u16` per full turn (≤ 4.79e-5 rad); `velocity` is 3 × f32 LE; `grounded` one byte
/// (`0`/`1`); `flags` a varint `u32`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlayerState {
    /// Authoritative grounded gait cycles, in units of 1/65536 cycle.
    pub gait_phase: Option<u32>,
    /// Player peer (`PeerId::SERVER` = the host player, `1..=0xFFFE` = clients).
    pub peer: PeerId,
    /// Last input command sequence number applied by the server for this peer (`0` = none yet).
    pub acked_seq: u32,
    /// Feet (capsule bottom) position in meters.
    pub position: [f32; 3],
    /// Movement velocity in m/s: `[horizontal.x, vertical, horizontal.z]`.
    pub velocity: [f32; 3],
    /// View yaw in radians.
    pub yaw: f32,
    /// View pitch in radians.
    pub pitch: f32,
    /// Whether the capsule rests on walkable ground.
    pub grounded: bool,
    /// Game-defined state flags.
    pub flags: u32,
}

impl PlayerState {
    /// Validates the peer id (`SERVER` or `1..=0xFFFE`; `NONE` and `0xFFFF` are rejected).
    pub fn validate_peer(peer: PeerId) -> Result<(), NetError> {
        let raw = peer.raw();
        if raw == PeerId::NONE.raw() || raw > MAX_PLAYER_PEER_RAW {
            return Err(NetError::InvalidPeerId(raw));
        }
        Ok(())
    }

    /// Clamps/normalizes the numeric fields to the wire domain (non-finite coordinates zeroed).
    pub fn sanitized(mut self) -> Self {
        for value in self.position.iter_mut().chain(self.velocity.iter_mut()) {
            if !value.is_finite() {
                *value = 0.0;
            }
        }
        if !self.yaw.is_finite() {
            self.yaw = 0.0;
        }
        if !self.pitch.is_finite() {
            self.pitch = 0.0;
        }
        self
    }

    fn encode(&self, w: &mut NetWriter) {
        w.write_u16_le(self.peer.raw());
        w.write_varint_u32(self.acked_seq);
        w.write_pos(self.position);
        w.write_f32(self.velocity[0]);
        w.write_f32(self.velocity[1]);
        w.write_f32(self.velocity[2]);
        w.write_angle(self.yaw);
        w.write_angle(self.pitch);
        w.write_bool(self.grounded);
        w.write_varint_u32(self.flags);
        w.write_u32_le(self.gait_phase.unwrap_or(u32::MAX));
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let peer = PeerId::new(r.read_u16_le()?);
        Self::validate_peer(peer)?;
        let acked_seq = r.read_varint_u32()?;
        let position = r.read_pos()?;
        let velocity = [r.read_f32()?, r.read_f32()?, r.read_f32()?];
        let yaw = r.read_angle()?;
        let pitch = r.read_angle()?;
        let grounded = r.read_bool()?;
        let flags = r.read_varint_u32()?;
        let gait_phase = r.read_u32_le()?;
        Ok(Self {
            gait_phase: (gait_phase != u32::MAX).then_some(gait_phase),
            peer,
            acked_seq,
            position,
            velocity,
            yaw,
            pitch,
            grounded,
            flags,
        })
    }
}

/// `PlayerStates`: complete authoritative player list broadcast by the server (tag 12).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayerStatesPacket {
    /// Server tick the states were sampled at.
    pub tick: Tick,
    /// One entry per player peer, ascending by peer id.
    pub states: Vec<PlayerState>,
}

impl PlayerStatesPacket {
    /// Wraps the states of `tick` (sorted ascending by peer id, duplicates keep the last entry).
    pub fn new(tick: Tick, mut states: Vec<PlayerState>) -> Self {
        states.sort_by_key(|state| state.peer.raw());
        let mut out: Vec<PlayerState> = Vec::with_capacity(states.len());
        for state in states {
            if let Some(last) = out.last_mut() {
                if last.peer == state.peer {
                    *last = state;
                    continue;
                }
            }
            out.push(state);
        }
        Self { tick, states: out }
    }

    /// State of `peer`, if present.
    pub fn player(&self, peer: PeerId) -> Option<&PlayerState> {
        self.states.iter().find(|state| state.peer == peer)
    }

    /// Validates every peer id and rejects duplicate peers; returns the checked list.
    pub fn validate(&self) -> Result<(), NetError> {
        if self.states.len() > MAX_PLAYER_STATES {
            return Err(NetError::CountLimit {
                what: "player states",
                count: self.states.len(),
                max: MAX_PLAYER_STATES,
            });
        }
        for (index, state) in self.states.iter().enumerate() {
            PlayerState::validate_peer(state.peer)?;
            if self.states[..index]
                .iter()
                .any(|other| other.peer == state.peer)
            {
                return Err(NetError::DuplicatePlayerPeer(state.peer.raw()));
            }
        }
        Ok(())
    }

    fn encode(&self, w: &mut NetWriter) {
        w.write_varint_u64(self.tick.raw());
        let count = self.states.len().min(MAX_PLAYER_STATES);
        w.write_varint_u32(count as u32);
        for state in &self.states[..count] {
            state.encode(w);
        }
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let tick = Tick::new(r.read_varint_u64()?);
        let count = r.read_varint_u32()? as usize;
        if count > MAX_PLAYER_STATES {
            return Err(NetError::CountLimit {
                what: "player states",
                count,
                max: MAX_PLAYER_STATES,
            });
        }
        let mut states = Vec::with_capacity(count);
        for _ in 0..count {
            states.push(PlayerState::decode(r)?);
        }
        let packet = Self { tick, states };
        packet.validate()?;
        Ok(packet)
    }
}

// ---------------------------------------------------------------------------------------------
// Misc
// ---------------------------------------------------------------------------------------------

/// `SnapshotRequest`: the client lost (or never had) the delta base and asks for a full snapshot
/// (`SnapshotDelta` with `header.base_tick == 0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotRequest {
    /// Tick of the last snapshot the client has (`Tick::ZERO` when it has none).
    pub tick: Tick,
}

/// `RpcCall`: a named call with opaque argument bytes (encoded on the Lua side with
/// [`NetWriter`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RpcCall {
    /// Function name (`<= MAX_STRING_BYTES` bytes).
    pub name: String,
    /// Argument payload (`<= MAX_RPC_ARGS` bytes).
    pub args: Vec<u8>,
}

/// `ResumeHello`: optional client capability/resume message sent before (or with) the
/// `ClientHello` on the reliable ordered channel (wave 23C).
///
/// * `token == 0` — the client supports session resume and asks the server to issue a token
///   for this connection (`SessionToken` follows `ServerWelcome`).
/// * `token != 0` — the client wants to resume its previous session within the server's
///   reconnect grace window. Unknown/expired tokens are treated as a fresh join (a new token
///   is issued), matching the v4 handshake behaviour of a brand new client.
///
/// Old protocol v4 peers never send this message, so the v4 handshake is unchanged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ResumeHello {
    /// Session resume token (`0` = request a token for a fresh session).
    pub token: u64,
}

/// `SessionToken`: server response to [`ResumeHello`] (reliable ordered, sent right after
/// `ServerWelcome`, wave 23C).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionToken {
    /// Session token to present on a reconnect (`ResumeHello::token`).
    pub token: u64,
    /// `true` when the previous session state was restored (resume), `false` for a fresh join.
    pub resumed: bool,
    /// Previous peer id when `resumed` (`PeerId::SERVER` otherwise).
    pub previous_peer: PeerId,
    /// Last intent consumed by authority, or zero to start at one. Only sent on resume.
    pub intent_boundary: u32,
}

impl SessionToken {
    fn encode(&self, w: &mut NetWriter) {
        w.write_u64_le(self.token);
        w.write_bool(self.resumed);
        w.write_u16_le(self.previous_peer.raw());
        if self.resumed {
            w.write_u32_le(self.intent_boundary);
        }
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let token = r.read_u64_le()?;
        let resumed = r.read_bool()?;
        let previous_peer = PeerId::new(r.read_u16_le()?);
        if previous_peer == PeerId::NONE {
            return Err(NetError::InvalidPeerId(previous_peer.raw()));
        }
        Ok(Self {
            token,
            resumed,
            previous_peer,
            intent_boundary: if resumed { r.read_u32_le()? } else { 0 },
        })
    }
}

/// `Disconnect`: clean disconnect notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disconnect {
    /// Human-readable reason (logs).
    pub reason: String,
}

/// One part of a split full snapshot (plan 53 N2, tag 18, server -> client).
///
/// A full snapshot that does not fit into one transport message is divided by the host into
/// `part_count` parts (`part_index` `0..part_count`). Every part carries the same `build_id`
/// (monotonic host counter, one value per full-snapshot build so stale parts are rejected),
/// `tick` (the tick the complete snapshot produces), `total_bytes` (sum of the encoded
/// envelopes of every part of the build), `total_spawns` (number of spawn records in the
/// complete snapshot) and `checksum` ([`crate::replication::spawns_checksum`] over the
/// complete spawn list). The client assembles parts away from the live replica and applies
/// the complete snapshot atomically only when all parts arrived and the totals and checksum
/// verify.
#[derive(Clone, Debug, PartialEq)]
pub struct SnapshotPart {
    /// Monotonic build identifier of the full snapshot this part belongs to.
    pub build_id: u64,
    /// Snapshot tick the completed build replaces the replica with.
    pub tick: Tick,
    /// Index of this part (`0..part_count`).
    pub part_index: u32,
    /// Number of parts in this build (`1..=MAX_SNAPSHOT_PARTS`).
    pub part_count: u32,
    /// Sum of the encoded envelope sizes of all parts of this build, in bytes.
    pub total_bytes: u32,
    /// Number of spawn records in the completed snapshot (`<= MAX_SPAWNS`).
    pub total_spawns: u32,
    /// Checksum of the completed spawn list ([`crate::replication::spawns_checksum`]).
    pub checksum: u64,
    /// Spawn records carried by this part (`object_id` ascending across parts).
    pub spawns: Vec<SpawnRecord>,
}

impl SnapshotPart {
    fn encode(&self, w: &mut NetWriter) {
        w.write_u64_le(self.build_id);
        w.write_varint_u64(self.tick.raw());
        w.write_varint_u32(self.part_index);
        w.write_varint_u32(self.part_count);
        w.write_varint_u32(self.total_bytes);
        w.write_varint_u32(self.total_spawns);
        w.write_u64_le(self.checksum);
        w.write_varint_u32(self.spawns.len() as u32);
        for spawn in &self.spawns {
            spawn.encode(w);
        }
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        let build_id = r.read_u64_le()?;
        let tick = Tick::new(r.read_varint_u64()?);
        let part_index = r.read_varint_u32()?;
        let part_count = r.read_varint_u32()?;
        let total_bytes = r.read_varint_u32()?;
        let total_spawns = r.read_varint_u32()?;
        let checksum = r.read_u64_le()?;
        if part_count == 0 || part_count > MAX_SNAPSHOT_PARTS {
            return Err(NetError::CountLimit {
                what: "snapshot parts",
                count: part_count as usize,
                max: MAX_SNAPSHOT_PARTS as usize,
            });
        }
        if part_index >= part_count {
            return Err(NetError::CountLimit {
                what: "snapshot part index",
                count: part_index as usize,
                max: (part_count - 1) as usize,
            });
        }
        if total_spawns as usize > crate::replication::MAX_SPAWNS {
            return Err(NetError::CountLimit {
                what: "snapshot total spawns",
                count: total_spawns as usize,
                max: crate::replication::MAX_SPAWNS,
            });
        }
        if total_bytes as usize > MAX_SNAPSHOT_TOTAL_BYTES {
            return Err(NetError::LengthLimit {
                what: "snapshot total bytes",
                len: total_bytes as usize,
                max: MAX_SNAPSHOT_TOTAL_BYTES,
            });
        }
        let spawn_count = r.read_varint_u32()? as usize;
        if spawn_count > crate::replication::MAX_SPAWNS {
            return Err(NetError::CountLimit {
                what: "snapshot part spawns",
                count: spawn_count,
                max: crate::replication::MAX_SPAWNS,
            });
        }
        if spawn_count > total_spawns as usize {
            return Err(NetError::CountLimit {
                what: "snapshot part spawns",
                count: spawn_count,
                max: total_spawns as usize,
            });
        }
        let mut spawns = Vec::with_capacity(spawn_count);
        for _ in 0..spawn_count {
            spawns.push(SpawnRecord::decode(r)?);
        }
        Ok(Self {
            build_id,
            tick,
            part_index,
            part_count,
            total_bytes,
            total_spawns,
            checksum,
            spawns,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// NetMessage
// ---------------------------------------------------------------------------------------------

/// Every protocol message (see the [module docs](self) for the tag table).
#[derive(Clone, Debug, PartialEq)]
pub enum NetMessage {
    /// Handshake request (client -> server).
    ClientHello(ClientHello),
    /// Handshake accepted (server -> client).
    ServerWelcome(ServerWelcome),
    /// Handshake refused (server -> client).
    ServerReject(ServerReject),
    /// RTT probe.
    Ping(Ping),
    /// RTT reply.
    Pong(Pong),
    /// Player input (client -> server).
    Input(InputPacket),
    /// World snapshot delta (server -> client).
    Delta(SnapshotDelta),
    /// Full snapshot request (client -> server).
    SnapshotRequest(SnapshotRequest),
    /// Snapshot acknowledgement: last snapshot tick applied by the client (client -> server).
    SnapshotAck(SnapshotAck),
    /// Authoritative per-peer player states (server -> client, wave 22B).
    PlayerStates(PlayerStatesPacket),
    /// Remote procedure call (both directions).
    Rpc(RpcCall),
    /// Clean disconnect.
    Disconnect(Disconnect),
    /// One client gameplay intent (client -> server, wave 22C).
    Intent(IntentPacket),
    /// Authoritative gameplay events (server -> client, wave 22C).
    GameEvents(GameEventPacket),
    /// Intent refused by the server (server -> client, wave 22C).
    IntentReject(IntentReject),
    /// Optional session resume capability/token (client -> server, wave 23C).
    ResumeHello(ResumeHello),
    /// Issued session token / resume confirmation (server -> client, wave 23C).
    SessionToken(SessionToken),
    /// One part of a split full snapshot (server -> client, plan 53 N2).
    SnapshotPart(SnapshotPart),
    /// Updated and removed authoritative NPC ragdoll poses.
    RagdollDelta(RagdollDelta),
}

impl NetMessage {
    /// The message tag byte (first payload byte).
    pub fn tag(&self) -> u8 {
        match self {
            NetMessage::ClientHello(_) => TAG_CLIENT_HELLO,
            NetMessage::ServerWelcome(_) => TAG_SERVER_WELCOME,
            NetMessage::ServerReject(_) => TAG_SERVER_REJECT,
            NetMessage::Ping(_) => TAG_PING,
            NetMessage::Pong(_) => TAG_PONG,
            NetMessage::Input(_) => TAG_INPUT,
            NetMessage::Delta(_) => TAG_DELTA,
            NetMessage::SnapshotRequest(_) => TAG_SNAPSHOT_REQUEST,
            NetMessage::SnapshotAck(_) => TAG_SNAPSHOT_ACK,
            NetMessage::PlayerStates(_) => TAG_PLAYER_STATES,
            NetMessage::Rpc(_) => TAG_RPC,
            NetMessage::Disconnect(_) => TAG_DISCONNECT,
            NetMessage::Intent(_) => TAG_INTENT,
            NetMessage::GameEvents(_) => TAG_GAME_EVENTS,
            NetMessage::IntentReject(_) => TAG_INTENT_REJECT,
            NetMessage::ResumeHello(_) => TAG_RESUME_HELLO,
            NetMessage::SessionToken(_) => TAG_SESSION_TOKEN,
            NetMessage::SnapshotPart(_) => TAG_SNAPSHOT_PART,
            NetMessage::RagdollDelta(_) => TAG_RAGDOLL_DELTA,
        }
    }

    /// Writes `tag` + payload into `w` (no protocol version, no length prefix).
    pub fn encode(&self, w: &mut NetWriter) {
        w.write_u8(self.tag());
        match self {
            NetMessage::ClientHello(message) => message.encode(w),
            NetMessage::ServerWelcome(message) => message.encode(w),
            NetMessage::ServerReject(message) => message.encode(w),
            NetMessage::Ping(message) => w.write_varint_u64(message.tick.raw()),
            NetMessage::Pong(message) => w.write_varint_u64(message.tick.raw()),
            NetMessage::Input(message) => message.encode(w),
            NetMessage::Delta(message) => message.encode(w),
            NetMessage::SnapshotRequest(message) => w.write_varint_u64(message.tick.raw()),
            NetMessage::SnapshotAck(message) => w.write_varint_u64(message.tick.raw()),
            NetMessage::PlayerStates(message) => message.encode(w),
            NetMessage::Rpc(message) => {
                w.write_str(&message.name);
                w.write_bytes(&message.args);
            }
            NetMessage::Disconnect(message) => w.write_str(&message.reason),
            NetMessage::Intent(packet) => packet.intent.write_wire(w),
            NetMessage::GameEvents(packet) => packet.write_wire(w),
            NetMessage::IntentReject(reject) => reject.write_wire(w),
            NetMessage::ResumeHello(message) => w.write_u64_le(message.token),
            NetMessage::SessionToken(message) => message.encode(w),
            NetMessage::SnapshotPart(part) => part.encode(w),
            NetMessage::RagdollDelta(delta) => delta.encode(w),
        }
    }

    /// Reads a message written by [`NetMessage::encode`].
    pub fn decode(r: &mut NetReader<'_>) -> Result<NetMessage, NetError> {
        let tag = r.read_u8()?;
        match tag {
            TAG_CLIENT_HELLO => Ok(NetMessage::ClientHello(ClientHello::decode(r)?)),
            TAG_SERVER_WELCOME => Ok(NetMessage::ServerWelcome(ServerWelcome::decode(r)?)),
            TAG_SERVER_REJECT => Ok(NetMessage::ServerReject(ServerReject::decode(r)?)),
            TAG_PING => Ok(NetMessage::Ping(Ping {
                tick: Tick::new(r.read_varint_u64()?),
            })),
            TAG_PONG => Ok(NetMessage::Pong(Pong {
                tick: Tick::new(r.read_varint_u64()?),
            })),
            TAG_INPUT => Ok(NetMessage::Input(InputPacket::decode(r)?)),
            TAG_DELTA => Ok(NetMessage::Delta(SnapshotDelta::decode(r)?)),
            TAG_SNAPSHOT_REQUEST => Ok(NetMessage::SnapshotRequest(SnapshotRequest {
                tick: Tick::new(r.read_varint_u64()?),
            })),
            TAG_SNAPSHOT_ACK => Ok(NetMessage::SnapshotAck(SnapshotAck {
                tick: Tick::new(r.read_varint_u64()?),
            })),
            TAG_PLAYER_STATES => Ok(NetMessage::PlayerStates(PlayerStatesPacket::decode(r)?)),
            TAG_RPC => Ok(NetMessage::Rpc(RpcCall {
                name: r.read_string("rpc name", MAX_STRING_BYTES)?,
                args: r.read_bytes("rpc args", MAX_RPC_ARGS)?.to_vec(),
            })),
            TAG_DISCONNECT => Ok(NetMessage::Disconnect(Disconnect {
                reason: r.read_string("disconnect reason", MAX_STRING_BYTES)?,
            })),
            TAG_INTENT => Ok(NetMessage::Intent(IntentPacket::decode(r)?)),
            TAG_GAME_EVENTS => Ok(NetMessage::GameEvents(GameEventPacket::decode(r)?)),
            TAG_INTENT_REJECT => Ok(NetMessage::IntentReject(IntentReject::decode(r)?)),
            TAG_RESUME_HELLO => Ok(NetMessage::ResumeHello(ResumeHello {
                token: r.read_u64_le()?,
            })),
            TAG_SESSION_TOKEN => Ok(NetMessage::SessionToken(SessionToken::decode(r)?)),
            TAG_SNAPSHOT_PART => Ok(NetMessage::SnapshotPart(SnapshotPart::decode(r)?)),
            TAG_RAGDOLL_DELTA => Ok(NetMessage::RagdollDelta(RagdollDelta::decode(r)?)),
            other => Err(NetError::UnknownMessageTag(other)),
        }
    }

    /// Encodes a packet: `PROTOCOL_VERSION` varint + `tag` + payload.
    pub fn encode_envelope(&self) -> Vec<u8> {
        let mut w = NetWriter::with_capacity(64);
        w.write_varint_u32(PROTOCOL_VERSION);
        self.encode(&mut w);
        w.into_vec()
    }

    /// Decodes a packet written by [`NetMessage::encode_envelope`].
    ///
    /// A different protocol version fails with [`NetError::UnsupportedProtocol`], leftover bytes
    /// with [`NetError::TrailingBytes`].
    pub fn decode_envelope(bytes: &[u8]) -> Result<NetMessage, NetError> {
        let mut r = NetReader::new(bytes);
        let version = r.read_varint_u32()?;
        if version != PROTOCOL_VERSION {
            return Err(NetError::UnsupportedProtocol {
                found: version,
                supported: PROTOCOL_VERSION,
            });
        }
        let message = NetMessage::decode(&mut r)?;
        r.finish("packet")?;
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{dequantize_axis, quantize_axis};
    use crate::delta::{DeltaHeader, NetFieldMask, ObjectDelta, ObjectState};

    fn sample_hello() -> ClientHello {
        ClientHello {
            protocol: PROTOCOL_VERSION,
            level: "factory".to_owned(),
            configs_hash: 0x0123_4567_89AB_CDEF,
            geom_hash: 0xFEDC_BA98_7654_3210,
            cform_hash: 0x1111_2222_3333_4444,
            name: "Стрелок".to_owned(),
        }
    }

    fn sample_fingerprint() -> LevelFingerprint {
        LevelFingerprint {
            level: "factory".to_owned(),
            configs_hash: 0x0123_4567_89AB_CDEF,
            geom_hash: 0xFEDC_BA98_7654_3210,
            cform_hash: 0x1111_2222_3333_4444,
        }
    }

    fn sample_input(tick: u64, seq: u32) -> InputCommand {
        InputCommand {
            tick: Tick::new(tick),
            seq,
            axes: [
                dequantize_axis(quantize_axis(0.5)),
                dequantize_axis(quantize_axis(-0.25)),
            ],
            yaw: dequantize_angle_u16(quantize_angle_u16(1.1)),
            pitch: dequantize_angle_u16(quantize_angle_u16(-0.3)),
            buttons: 0b1010,
            jump: seq % 2 == 0,
            run: seq % 3 == 0,
            sprint: seq % 5 == 0,
        }
    }

    fn sample_player_state(peer: u16, seq: u32) -> PlayerState {
        PlayerState {
            gait_phase: Some(0x0001_C000),
            peer: PeerId::new(peer),
            acked_seq: seq,
            position: [
                crate::codec::dequantize_pos_component(crate::codec::quantize_pos_component(12.5)),
                crate::codec::dequantize_pos_component(crate::codec::quantize_pos_component(-1.25)),
                crate::codec::dequantize_pos_component(crate::codec::quantize_pos_component(40.0)),
            ],
            velocity: [1.5, -0.25, -3.0],
            yaw: dequantize_angle_u16(quantize_angle_u16(0.75)),
            pitch: dequantize_angle_u16(quantize_angle_u16(-0.1)),
            grounded: seq % 2 == 0,
            flags: 0x3,
        }
    }

    fn sample_player_states() -> PlayerStatesPacket {
        PlayerStatesPacket::new(
            Tick::new(500),
            vec![
                sample_player_state(1, 42),
                sample_player_state(2, 77),
                sample_player_state(0, 0),
            ],
        )
    }

    fn sample_state() -> ObjectState {
        ObjectState {
            position: [1.5, -2.25, 3.0],
            yaw: 0.75,
            pitch: -0.25,
            velocity: [0.5, 0.0, -0.5],
            anim_clip: 3,
            anim_phase: 0.25,
            hp: 80.0,
            flags: 0x5A,
            npc: None,
        }
    }

    fn sample_delta() -> SnapshotDelta {
        let mut writer = crate::delta::DeltaWriter::new();
        writer.write(&sample_state(), NetFieldMask::ALL);
        SnapshotDelta {
            tick: Tick::new(77),
            header: DeltaHeader {
                base_tick: Tick::new(70),
                acked_tick: Tick::new(77),
                ack_bits: 0x0F0F_0F0F,
            },
            objects: vec![ObjectDelta::new(42, writer.into_bytes())],
            spawns: Vec::new(),
            despawns: Vec::new(),
        }
    }

    fn sample_messages() -> Vec<NetMessage> {
        vec![
            NetMessage::ClientHello(sample_hello()),
            NetMessage::ServerWelcome(ServerWelcome {
                protocol: PROTOCOL_VERSION,
                peer: PeerId::new(2),
                tick: Tick::new(500),
                max_clients: 8,
                server_name: "ruut's host".to_owned(),
            }),
            NetMessage::ServerReject(ServerReject::new(
                RejectCode::LevelMismatch,
                "level mismatch: client 'escape', server 'factory'".to_owned(),
            )),
            NetMessage::Ping(Ping {
                tick: Tick::new(123456),
            }),
            NetMessage::Pong(Pong {
                tick: Tick::new(123456),
            }),
            NetMessage::Input(InputPacket::new(vec![
                sample_input(10, 1),
                sample_input(11, 2),
            ])),
            NetMessage::Delta(sample_delta()),
            NetMessage::SnapshotRequest(SnapshotRequest {
                tick: Tick::new(70),
            }),
            NetMessage::Rpc(RpcCall {
                name: "mp.spawn".to_owned(),
                args: vec![1, 2, 3, 4],
            }),
            NetMessage::Disconnect(Disconnect {
                reason: "host closed the session".to_owned(),
            }),
            NetMessage::SnapshotAck(SnapshotAck {
                tick: Tick::new(500),
            }),
            NetMessage::PlayerStates(sample_player_states()),
        ]
    }

    #[test]
    fn every_message_roundtrips_through_envelope() {
        let messages = sample_messages();
        for message in &messages {
            let bytes = message.encode_envelope();
            let decoded = NetMessage::decode_envelope(&bytes).unwrap();
            assert_eq!(&decoded, message, "roundtrip failed for tag {}", message.tag());
            assert_eq!(decoded.tag(), message.tag());
        }
        // Every tag in the table is covered by the sample list.
        let tags: Vec<u8> = messages.iter().map(|m| m.tag()).collect();
        assert_eq!(tags, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn snapshot_part_roundtrips_and_enforces_limits() {
        let spawns = vec![
            crate::replication::SpawnRecord::new(0x1_0000, 1, sample_state()),
            crate::replication::SpawnRecord::new(0x1_0001, 2, sample_state()),
        ];
        let part = SnapshotPart {
            build_id: 42,
            tick: Tick::new(77),
            part_index: 1,
            part_count: 3,
            total_bytes: 1234,
            total_spawns: 6,
            checksum: crate::replication::spawns_checksum(&spawns),
            spawns,
        };
        let message = NetMessage::SnapshotPart(part.clone());
        assert_eq!(message.tag(), 18);
        let bytes = message.encode_envelope();
        let decoded = NetMessage::decode_envelope(&bytes).unwrap();
        let NetMessage::SnapshotPart(decoded_part) = &decoded else {
            panic!("expected snapshot part");
        };
        // States are quantized on the wire; all header fields and records survive.
        assert_eq!(decoded_part.build_id, part.build_id);
        assert_eq!(decoded_part.tick, part.tick);
        assert_eq!(decoded_part.part_index, part.part_index);
        assert_eq!(decoded_part.part_count, part.part_count);
        assert_eq!(decoded_part.total_bytes, part.total_bytes);
        assert_eq!(decoded_part.total_spawns, part.total_spawns);
        assert_eq!(decoded_part.checksum, part.checksum);
        assert_eq!(decoded_part.spawns.len(), 2);
        assert_eq!(decoded_part.spawns[0].object_id, 0x1_0000);
        assert_eq!(decoded_part.spawns[1].object_id, 0x1_0001);
        assert_eq!(decoded_part.spawns[0].kind, 1);
        assert_eq!(decoded_part.spawns[1].kind, 2);
        assert_eq!(decoded.encode_envelope(), bytes, "canonical re-encode");

        // The previous NPC layout is rejected before payload decoding.
        let mut wrong = bytes.clone();
        wrong[0] = (PROTOCOL_VERSION - 1) as u8;
        assert_eq!(
            NetMessage::decode_envelope(&wrong),
            Err(NetError::UnsupportedProtocol {
                found: PROTOCOL_VERSION - 1,
                supported: PROTOCOL_VERSION,
            })
        );

        // Index outside the part count and zero/oversized part counts are rejected.
        let encode_bad = |part_count: u32, part_index: u32| {
            let mut w = NetWriter::new();
            w.write_varint_u32(PROTOCOL_VERSION);
            w.write_u8(18);
            w.write_u64_le(1);
            w.write_varint_u64(1);
            w.write_varint_u32(part_index);
            w.write_varint_u32(part_count);
            w.write_varint_u32(0);
            w.write_varint_u32(0);
            w.write_u64_le(0);
            w.write_varint_u32(0);
            w.into_vec()
        };
        assert!(matches!(
            NetMessage::decode_envelope(&encode_bad(0, 0)),
            Err(NetError::CountLimit { .. })
        ));
        assert!(matches!(
            NetMessage::decode_envelope(&encode_bad(MAX_SNAPSHOT_PARTS + 1, 0)),
            Err(NetError::CountLimit { .. })
        ));
        assert!(matches!(
            NetMessage::decode_envelope(&encode_bad(2, 2)),
            Err(NetError::CountLimit { .. })
        ));
        assert!(NetMessage::decode_envelope(&encode_bad(2, 1)).is_ok());
    }

    #[test]
    fn message_roundtrips_through_a_bare_reader() {
        for message in sample_messages() {
            let mut w = NetWriter::new();
            message.encode(&mut w);
            let bytes = w.into_vec();
            let mut r = NetReader::new(&bytes);
            assert_eq!(NetMessage::decode(&mut r).unwrap(), message);
            assert_eq!(r.remaining(), 0);
        }
    }

    #[test]
    fn ping_envelope_is_three_bytes() {
        let ping = NetMessage::Ping(Ping { tick: Tick::new(100) });
        let bytes = ping.encode_envelope();
        // version varint (1) + tag (1) + tick varint (1) = 3 bytes.
        assert_eq!(bytes.len(), 3);
        assert_eq!(bytes[0], PROTOCOL_VERSION as u8);
        assert_eq!(bytes[1], TAG_PING);
    }

    #[test]
    fn handshake_accepts_matching_fingerprint_and_rejects_mismatches() {
        let hello = sample_hello();
        let expected = sample_fingerprint();
        assert_eq!(hello.fingerprint(), expected);
        assert_eq!(hello.check_against(PROTOCOL_VERSION, &expected), Ok(()));

        let reject = hello
            .check_against(PROTOCOL_VERSION + 1, &expected)
            .unwrap_err();
        assert_eq!(reject.code, RejectCode::ProtocolVersion);
        assert!(reject.reason.contains("protocol"));

        let mut fp = expected.clone();
        fp.level = "escape".to_owned();
        assert_eq!(
            hello.check_against(PROTOCOL_VERSION, &fp).unwrap_err().code,
            RejectCode::LevelMismatch
        );

        let mut fp = expected.clone();
        fp.configs_hash ^= 1;
        assert_eq!(
            hello.check_against(PROTOCOL_VERSION, &fp).unwrap_err().code,
            RejectCode::ConfigsMismatch
        );

        let mut fp = expected.clone();
        fp.geom_hash ^= 1;
        assert_eq!(
            hello.check_against(PROTOCOL_VERSION, &fp).unwrap_err().code,
            RejectCode::GeomMismatch
        );

        let mut fp = expected;
        fp.cform_hash ^= 1;
        assert_eq!(
            hello.check_against(PROTOCOL_VERSION, &fp).unwrap_err().code,
            RejectCode::CformMismatch
        );
    }

    #[test]
    fn reject_codes_roundtrip() {
        for raw in 0..=7u8 {
            let code = RejectCode::from_u8(raw).unwrap();
            assert_eq!(code.as_u8(), raw);
        }
        assert_eq!(RejectCode::from_u8(8), None);
        let reject = NetMessage::ServerReject(ServerReject::new(
            RejectCode::ServerFull,
            "server is full".to_owned(),
        ));
        let bytes = reject.encode_envelope();
        assert_eq!(NetMessage::decode_envelope(&bytes).unwrap(), reject);
        // Unknown reject code in the payload.
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(TAG_SERVER_REJECT);
        w.write_u8(200);
        w.write_str("?");
        let bytes = w.into_vec();
        assert_eq!(
            NetMessage::decode_envelope(&bytes),
            Err(NetError::InvalidRejectCode(200))
        );
    }

    #[test]
    fn input_packet_keeps_only_the_newest_commands() {
        let total = MAX_INPUT_COMMANDS + 4;
        let history: Vec<InputCommand> = (0..total as u32)
            .map(|i| sample_input(i as u64, i))
            .collect();
        let packet = InputPacket::from_history(&history);
        assert_eq!(packet.commands.len(), MAX_INPUT_COMMANDS);
        assert_eq!(packet.latest().unwrap().seq, total as u32 - 1);
        assert_eq!(packet.commands[0].seq, 4);

        let bytes = NetMessage::Input(packet.clone()).encode_envelope();
        let decoded = NetMessage::decode_envelope(&bytes).unwrap();
        assert_eq!(decoded, NetMessage::Input(packet));

        // Encoding a longer list truncates to the newest MAX_INPUT_COMMANDS on the wire.
        let full = InputPacket::new(history.clone());
        let bytes = NetMessage::Input(full).encode_envelope();
        let decoded = NetMessage::decode_envelope(&bytes).unwrap();
        match decoded {
            NetMessage::Input(packet) => {
                assert_eq!(packet.commands.len(), MAX_INPUT_COMMANDS);
                assert_eq!(packet.latest().unwrap().seq, total as u32 - 1);
            }
            other => panic!("unexpected message {other:?}"),
        }
        assert_eq!(InputPacket::default().latest(), None);

        // Too many commands on the wire is rejected.
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(TAG_INPUT);
        w.write_varint_u32(MAX_INPUT_COMMANDS as u32 + 1);
        let bytes = w.into_vec();
        assert_eq!(
            NetMessage::decode_envelope(&bytes),
            Err(NetError::CountLimit {
                what: "input commands",
                count: MAX_INPUT_COMMANDS + 1,
                max: MAX_INPUT_COMMANDS,
            })
        );
    }

    #[test]
    fn input_command_quantization_error_is_bounded() {
        let command = InputCommand {
            tick: Tick::new(5),
            seq: 9,
            axes: [0.7, -0.35],
            yaw: 2.5,
            pitch: -1.25,
            buttons: 0x1_0000,
            jump: true,
            run: true,
            sprint: false,
        };
        let bytes = NetMessage::Input(InputPacket::new(vec![command])).encode_envelope();
        let decoded = NetMessage::decode_envelope(&bytes).unwrap();
        match decoded {
            NetMessage::Input(packet) => {
                let back = packet.latest().unwrap();
                assert_eq!(back.tick, command.tick);
                assert_eq!(back.seq, command.seq);
                assert_eq!(back.buttons, command.buttons);
                assert_eq!(back.jump, command.jump);
                assert_eq!(back.run, command.run);
                assert_eq!(back.sprint, command.sprint);
                for (a, b) in back.axes.iter().zip(command.axes.iter()) {
                    assert!((a - b).abs() <= 2.0 / 65_535.0 + 1e-6, "{a} vs {b}");
                }
                assert!((back.yaw - command.yaw).abs() <= 4.79e-5 + 1e-6);
                assert!((back.pitch - command.pitch).abs() <= 4.79e-5 + 1e-6);
            }
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[test]
    fn rpc_roundtrip_and_limits() {
        let rpc = NetMessage::Rpc(RpcCall {
            name: "mp.give_item".to_owned(),
            args: vec![0xDE, 0xAD, 0xBE, 0xEF],
        });
        let bytes = rpc.encode_envelope();
        assert_eq!(NetMessage::decode_envelope(&bytes).unwrap(), rpc);

        // Oversized args fail on decode with a length limit.
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(TAG_RPC);
        w.write_str("mp.big");
        w.write_bytes(&vec![0u8; MAX_RPC_ARGS + 1]);
        let bytes = w.into_vec();
        assert_eq!(
            NetMessage::decode_envelope(&bytes),
            Err(NetError::LengthLimit {
                what: "rpc args",
                len: MAX_RPC_ARGS + 1,
                max: MAX_RPC_ARGS,
            })
        );

        // Oversized names fail too.
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(TAG_RPC);
        w.write_str(&"n".repeat(MAX_STRING_BYTES + 1));
        let bytes = w.into_vec();
        assert_eq!(
            NetMessage::decode_envelope(&bytes),
            Err(NetError::LengthLimit {
                what: "rpc name",
                len: MAX_STRING_BYTES + 1,
                max: MAX_STRING_BYTES,
            })
        );
    }

    #[test]
    fn protocol_version_in_envelope_is_enforced() {
        let ping = NetMessage::Ping(Ping { tick: Tick::new(1) });
        let bytes = ping.encode_envelope();
        let mut wrong = NetWriter::new();
        wrong.write_varint_u32(PROTOCOL_VERSION + 1);
        wrong.write_u8(TAG_PING);
        wrong.write_varint_u64(1);
        let bytes_wrong = wrong.into_vec();
        assert_eq!(
            NetMessage::decode_envelope(&bytes_wrong),
            Err(NetError::UnsupportedProtocol {
                found: PROTOCOL_VERSION + 1,
                supported: PROTOCOL_VERSION,
            })
        );
        // A handshake with a different protocol is rejected by check_against (see above).
        assert!(NetMessage::decode_envelope(&bytes).is_ok());
    }

    #[test]
    fn unknown_tags_and_trailing_bytes_are_rejected() {
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(200);
        let bytes = w.into_vec();
        assert_eq!(
            NetMessage::decode_envelope(&bytes),
            Err(NetError::UnknownMessageTag(200))
        );

        let mut bytes = NetMessage::Ping(Ping { tick: Tick::new(1) }).encode_envelope();
        bytes.push(0);
        assert_eq!(
            NetMessage::decode_envelope(&bytes),
            Err(NetError::TrailingBytes { count: 1 })
        );

        // Truncated packet.
        assert_eq!(
            NetMessage::decode_envelope(&[]),
            Err(NetError::UnexpectedEof {
                needed: 1,
                available: 0
            })
        );
        let mut truncated = NetMessage::Ping(Ping { tick: Tick::new(1) }).encode_envelope();
        truncated.pop();
        assert_eq!(
            NetMessage::decode_envelope(&truncated),
            Err(NetError::UnexpectedEof {
                needed: 1,
                available: 0
            })
        );
    }

    #[test]
    fn envelope_sizes_stay_small() {
        // Hello with a 7-byte level and a 7-character name.
        let hello = sample_hello();
        let bytes = NetMessage::ClientHello(hello).encode_envelope();
        // 1 version + 1 tag + 1 protocol + (1+7) level + 24 hashes + (1+14) name = 50 bytes.
        assert_eq!(bytes.len(), 50);
        // A delta with one full object stays well under 80 bytes.
        let delta = NetMessage::Delta(sample_delta());
        let bytes = delta.encode_envelope();
        assert!(bytes.len() < 80, "delta envelope is {} bytes", bytes.len());
        // An input packet with 8 commands stays compact.
        let history: Vec<InputCommand> = (0..8u32).map(|i| sample_input(i as u64, i)).collect();
        let input = NetMessage::Input(InputPacket::from_history(&history));
        let bytes = input.encode_envelope();
        assert!(bytes.len() < 8 * 20, "input envelope is {} bytes", bytes.len());
    }

    #[test]
    fn input_flags_and_redundancy_are_validated() {
        // run/sprint/jump flags roundtrip and reserved bits are rejected.
        let mut command = sample_input(1, 1);
        command.jump = true;
        command.run = true;
        command.sprint = true;
        assert_eq!(command.flags(), 0x07);
        let bytes = NetMessage::Input(InputPacket::new(vec![command])).encode_envelope();
        match NetMessage::decode_envelope(&bytes).unwrap() {
            NetMessage::Input(packet) => {
                let back = packet.latest().unwrap();
                assert!(back.jump && back.run && back.sprint);
            }
            other => panic!("unexpected {other:?}"),
        }
        let clean = InputCommand {
            jump: false,
            run: false,
            sprint: false,
            ..command
        };
        assert_eq!(clean.flags(), 0);

        // Reserved flag bits fail decode with InvalidInputFlags.
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(TAG_INPUT);
        w.write_varint_u32(1);
        w.write_varint_u64(1);
        w.write_varint_u32(1);
        w.write_u16_le(quantize_axis(0.0));
        w.write_u16_le(quantize_axis(0.0));
        w.write_u16_le(quantize_angle_u16(0.0));
        w.write_u16_le(quantize_angle_u16(0.0));
        w.write_varint_u32(0);
        w.write_u8(0x80);
        let bytes = w.into_vec();
        assert_eq!(
            NetMessage::decode_envelope(&bytes),
            Err(NetError::InvalidInputFlags(0x80))
        );

        // Truncated command fails cleanly.
        let mut truncated = NetMessage::Input(InputPacket::new(vec![sample_input(1, 1)]))
            .encode_envelope();
        truncated.truncate(truncated.len() - 2);
        assert!(matches!(
            NetMessage::decode_envelope(&truncated),
            Err(NetError::UnexpectedEof { .. })
        ));

        // 32 commands fit one packet (redundancy budget).
        let history: Vec<InputCommand> = (0..MAX_INPUT_COMMANDS as u32)
            .map(|i| sample_input(i as u64 + 10, i + 100))
            .collect();
        let packet = InputPacket::from_history(&history);
        assert_eq!(packet.commands.len(), MAX_INPUT_COMMANDS);
        assert_eq!(packet.latest().unwrap().seq, 100 + MAX_INPUT_COMMANDS as u32 - 1);
        let bytes = NetMessage::Input(packet.clone()).encode_envelope();
        assert_eq!(
            NetMessage::decode_envelope(&bytes).unwrap(),
            NetMessage::Input(packet)
        );
    }

    #[test]
    fn player_states_roundtrip_and_limits() {
        let mut old_envelope = NetMessage::PlayerStates(sample_player_states()).encode_envelope();
        old_envelope[0] = 7;
        assert_eq!(
            NetMessage::decode_envelope(&old_envelope),
            Err(NetError::UnsupportedProtocol { found: 7, supported: PROTOCOL_VERSION }),
        );
        let packet = sample_player_states();
        assert_eq!(packet.states.len(), 3);
        // Sorted ascending by peer (host = 0 first).
        assert_eq!(
            packet.states.iter().map(|s| s.peer.raw()).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(packet.player(PeerId::new(1)).unwrap().acked_seq, 42);
        let message = NetMessage::PlayerStates(packet.clone());
        let bytes = message.encode_envelope();
        assert!(bytes.len() < 200, "player states envelope is {} bytes", bytes.len());
        let decoded = NetMessage::decode_envelope(&bytes).unwrap();
        assert_eq!(decoded, message);
        match decoded {
            NetMessage::PlayerStates(back) => {
                assert_eq!(back.tick, Tick::new(500));
                for (a, b) in back.states.iter().zip(packet.states.iter()) {
                    // The quantized fixture roundtrips exactly.
                    assert_eq!(a, b);
                }
            }
            other => panic!("unexpected {other:?}"),
        }
        // Position quantization error is bounded.
        let raw = PlayerState {
            gait_phase: None,
            peer: PeerId::new(3),
            acked_seq: 9,
            position: [1.2345, -7.65, 300.125],
            velocity: [0.5, 0.0, -1.0],
            yaw: 1.2345,
            pitch: -0.4321,
            grounded: true,
            flags: 7,
        };
        let bytes = NetMessage::PlayerStates(PlayerStatesPacket::new(Tick::new(1), vec![raw]))
            .encode_envelope();
        match NetMessage::decode_envelope(&bytes).unwrap() {
            NetMessage::PlayerStates(back) => {
                let s = back.states[0];
                for i in 0..3 {
                    assert!(
                        (s.position[i] - raw.position[i]).abs()
                            <= crate::codec::POS_MAX_ERROR_METERS + 1e-6
                    );
                }
                assert!(s.velocity == raw.velocity);
                assert!((s.yaw - raw.yaw).abs() <= crate::codec::ANGLE_MAX_ERROR_RADIANS + 1e-6);
                assert!((s.pitch - raw.pitch).abs() <= crate::codec::ANGLE_MAX_ERROR_RADIANS + 1e-6);
                assert_eq!(s.grounded, raw.grounded);
                assert_eq!(s.flags, raw.flags);
                assert_eq!(s.gait_phase, None);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Reserved / out-of-range peer ids are rejected.
        for bad in [0xFFFFu16] {
            let mut w = NetWriter::new();
            w.write_varint_u32(PROTOCOL_VERSION);
            w.write_u8(TAG_PLAYER_STATES);
            w.write_varint_u64(1);
            w.write_varint_u32(1);
            w.write_u16_le(bad);
            w.write_varint_u32(0);
            w.write_pos([0.0; 3]);
            for _ in 0..3 {
                w.write_f32(0.0);
            }
            w.write_angle(0.0);
            w.write_angle(0.0);
            w.write_bool(false);
            w.write_varint_u32(0);
            assert_eq!(
                NetMessage::decode_envelope(&w.into_vec()),
                Err(NetError::InvalidPeerId(bad))
            );
        }

        // Duplicate peers are rejected.
        let dup = PlayerStatesPacket {
            tick: Tick::new(1),
            states: vec![
                sample_player_state(1, 1),
                sample_player_state(1, 2),
            ],
        };
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(TAG_PLAYER_STATES);
        dup.encode(&mut w);
        assert_eq!(
            NetMessage::decode_envelope(&w.into_vec()),
            Err(NetError::DuplicatePlayerPeer(1))
        );

        // Count limit.
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(TAG_PLAYER_STATES);
        w.write_varint_u64(1);
        w.write_varint_u32(MAX_PLAYER_STATES as u32 + 1);
        let bytes = w.into_vec();
        assert_eq!(
            NetMessage::decode_envelope(&bytes),
            Err(NetError::CountLimit {
                what: "player states",
                count: MAX_PLAYER_STATES + 1,
                max: MAX_PLAYER_STATES,
            })
        );

        // Truncated packet.
        let mut truncated = NetMessage::PlayerStates(sample_player_states()).encode_envelope();
        truncated.truncate(truncated.len() - 3);
        assert!(matches!(
            NetMessage::decode_envelope(&truncated),
            Err(NetError::UnexpectedEof { .. })
        ));

        // `sanitized` zeroes non-finite values and keeps sane peers.
        let dirty = PlayerState {
            position: [f32::NAN, f32::INFINITY, 1.0],
            velocity: [f32::NEG_INFINITY, 0.0, f32::NAN],
            yaw: f32::NAN,
            pitch: f32::INFINITY,
            ..raw
        }
        .sanitized();
        assert_eq!(dirty.position, [0.0, 0.0, 1.0]);
        assert_eq!(dirty.velocity, [0.0, 0.0, 0.0]);
        assert_eq!(dirty.yaw, 0.0);
        assert_eq!(dirty.pitch, 0.0);
    }

    #[test]
    fn resume_messages_roundtrip_and_validate_peer() {
        for token in [0u64, 1, 0x0123_4567_89ab_cdef, u64::MAX] {
            let hello = NetMessage::ResumeHello(ResumeHello { token });
            let bytes = hello.encode_envelope();
            assert_eq!(bytes.len(), 10, "v4 envelope: 1 version + 1 tag + 8 token");
            assert_eq!(NetMessage::decode_envelope(&bytes).unwrap(), hello);
            assert_eq!(hello.tag(), 16);
        }
        let fresh = NetMessage::SessionToken(SessionToken {
            token: 0xfeed_face_cafe_beef,
            resumed: false,
            previous_peer: PeerId::SERVER,
            intent_boundary: 0,
        });
        assert_eq!(fresh.tag(), 17);
        let bytes = fresh.encode_envelope();
        assert_eq!(bytes.len(), 1 + 1 + 8 + 1 + 2);
        assert_eq!(NetMessage::decode_envelope(&bytes).unwrap(), fresh);
        let resumed = NetMessage::SessionToken(SessionToken {
            token: 7,
            resumed: true,
            previous_peer: PeerId::new(3),
            intent_boundary: u32::MAX,
        });
        let bytes = resumed.encode_envelope();
        assert_eq!(NetMessage::decode_envelope(&bytes).unwrap(), resumed);
        // The `NONE` sentinel is never a valid previous peer.
        let mut w = NetWriter::new();
        w.write_varint_u32(PROTOCOL_VERSION);
        w.write_u8(17);
        w.write_u64_le(7);
        w.write_bool(true);
        w.write_u16_le(PeerId::NONE.raw());
        assert_eq!(
            NetMessage::decode_envelope(&w.into_vec()),
            Err(NetError::InvalidPeerId(PeerId::NONE.raw()))
        );
    }

    #[test]
    fn resume_messages_reject_truncated_trailing_and_hostile_packets() {
        let mut samples = vec![
            NetMessage::ResumeHello(ResumeHello { token: 0x1122_3344_5566_7788 }),
            NetMessage::SessionToken(SessionToken {
                token: 0x99aa_bbcc_ddee_ff00,
                resumed: true,
                previous_peer: PeerId::new(0x1234),
                intent_boundary: 30,
            }),
        ];
        samples.push(NetMessage::ResumeHello(ResumeHello { token: 0 }));
        for message in samples {
            let bytes = message.encode_envelope();
            for cut in 0..bytes.len() {
                assert!(
                    NetMessage::decode_envelope(&bytes[..cut]).is_err(),
                    "truncated to {cut} bytes must fail"
                );
            }
            let mut trailing = bytes.clone();
            trailing.push(0);
            assert!(matches!(
                NetMessage::decode_envelope(&trailing),
                Err(NetError::TrailingBytes { count: 1 })
            ));
        }
        // Deterministic pseudo-random garbage on the new tags: never panics, only Err.
        let mut rng = crate::rng::SplitMix64::new(0x23c0_deed);
        for round in 0..1024u32 {
            let len = (round % 48) as usize;
            let mut w = NetWriter::new();
            w.write_varint_u32(PROTOCOL_VERSION);
            w.write_u8(if round % 2 == 0 { 16 } else { 17 });
            for _ in 0..len {
                w.write_u8((rng.next_u64() & 0xff) as u8);
            }
            let bytes = w.into_vec();
            let _ = NetMessage::decode_envelope(&bytes);
        }
    }
}
