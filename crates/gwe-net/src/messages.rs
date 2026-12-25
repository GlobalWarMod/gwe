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
//! | 6 | [`InputPacket`] | client -> server | newest [`InputCommand`] + up to 8 recent ones |
//! | 7 | [`SnapshotDelta`] | server -> client | world snapshot delta (see [`crate::delta`]) |
//! | 8 | [`SnapshotRequest`] | client -> server | "I lost the base, send a full snapshot" |
//! | 9 | [`RpcCall`] | both | named call with opaque argument bytes (Lua) |
//! | 10 | [`Disconnect`] | both | clean disconnect with a reason |
//! | 11 | [`SnapshotAck`](crate::replication::SnapshotAck) | client -> server | last applied snapshot tick (delta baseline acknowledgement) |
//!
//! Snapshot lifecycle records (`spawns`/`despawns`) travel inside [`SnapshotDelta`] (see
//! [`crate::replication`]), so a delta packet is atomic relative to its base tick.

use crate::codec::{
    dequantize_angle_u16, dequantize_axis, quantize_angle_u16, quantize_axis, NetReader, NetWriter,
};
use crate::delta::SnapshotDelta;
use crate::error::NetError;
use crate::replication::SnapshotAck;
use crate::types::{PeerId, Tick, PROTOCOL_VERSION};

/// Maximum byte length of a string field (level name, player name, RPC name, reject reason).
pub const MAX_STRING_BYTES: usize = 1024;
/// Maximum byte length of [`RpcCall::args`].
pub const MAX_RPC_ARGS: usize = 32 * 1024;
/// Maximum number of [`InputCommand`]s in one [`InputPacket`] (newest last).
pub const MAX_INPUT_COMMANDS: usize = 8;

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

/// One player input sample (D27).
///
/// `axes[0]` is forward/back, `axes[1]` is right/left, both in `-1.0..=1.0` and quantized to
/// `u16` (error ≤ 3.1e-5); `yaw`/`pitch` are quantized to `u16` over a full turn (error
/// ≤ 4.79e-5 rad).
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
    /// Button bitmask (game-defined; e.g. fire/reload/use/crouch/sprint).
    pub buttons: u32,
    /// Jump intent.
    pub jump: bool,
}

impl InputCommand {
    fn encode(&self, w: &mut NetWriter) {
        w.write_varint_u64(self.tick.raw());
        w.write_varint_u32(self.seq);
        w.write_u16_le(quantize_axis(self.axes[0]));
        w.write_u16_le(quantize_axis(self.axes[1]));
        w.write_u16_le(quantize_angle_u16(self.yaw));
        w.write_u16_le(quantize_angle_u16(self.pitch));
        w.write_varint_u32(self.buttons);
        w.write_bool(self.jump);
    }

    fn decode(r: &mut NetReader<'_>) -> Result<Self, NetError> {
        Ok(Self {
            tick: Tick::new(r.read_varint_u64()?),
            seq: r.read_varint_u32()?,
            axes: [
                dequantize_axis(r.read_u16_le()?),
                dequantize_axis(r.read_u16_le()?),
            ],
            yaw: dequantize_angle_u16(r.read_u16_le()?),
            pitch: dequantize_angle_u16(r.read_u16_le()?),
            buttons: r.read_varint_u32()?,
            jump: r.read_bool()?,
        })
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

/// `Disconnect`: clean disconnect notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Disconnect {
    /// Human-readable reason (logs).
    pub reason: String,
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
    /// Remote procedure call (both directions).
    Rpc(RpcCall),
    /// Clean disconnect.
    Disconnect(Disconnect),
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
            NetMessage::Rpc(_) => TAG_RPC,
            NetMessage::Disconnect(_) => TAG_DISCONNECT,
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
            NetMessage::Rpc(message) => {
                w.write_str(&message.name);
                w.write_bytes(&message.args);
            }
            NetMessage::Disconnect(message) => w.write_str(&message.reason),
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
            TAG_RPC => Ok(NetMessage::Rpc(RpcCall {
                name: r.read_string("rpc name", MAX_STRING_BYTES)?,
                args: r.read_bytes("rpc args", MAX_RPC_ARGS)?.to_vec(),
            })),
            TAG_DISCONNECT => Ok(NetMessage::Disconnect(Disconnect {
                reason: r.read_string("disconnect reason", MAX_STRING_BYTES)?,
            })),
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
        }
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
        assert_eq!(tags, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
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
        let history: Vec<InputCommand> = (0..12u32).map(|i| sample_input(i as u64, i)).collect();
        let packet = InputPacket::from_history(&history);
        assert_eq!(packet.commands.len(), MAX_INPUT_COMMANDS);
        assert_eq!(packet.latest().unwrap().seq, 11);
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
                assert_eq!(packet.latest().unwrap().seq, 11);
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
}
