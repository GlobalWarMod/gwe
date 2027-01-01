//! `gwe-net`: the network contract crate of GlobalWar Engine (D27, wave 21A).
//!
//! Pure Rust contract — **no I/O, no threads, no dependencies beyond `std`** (and
//! `#![forbid(unsafe_code)]`). It defines everything the transport adapters (`gwe-net-udp`, wave
//! 21B) and the session layer (`gwe-app`, wave 21C; replication, wave 22A) program against:
//!
//! | module | contents |
//! |---|---|
//! | [`types`] | [`PROTOCOL_VERSION`], [`PeerId`], [`Tick`], [`Channel`] |
//! | [`error`] | [`NetError`] (codec/protocol), [`TransportError`] (transport) |
//! | [`codec`] | [`NetWriter`] / [`NetReader`]: LEB128 varints, zigzag, floats, bytes/strings, position/angle/axis/unit quantization |
//! | [`transport`] | [`Transport`] trait, [`NetEvent`] (`Connected`, `Disconnected`, `Data`) |
//! | [`memory`] | [`MemoryNetwork`], [`MemoryNode`], [`NetPair`], [`FaultConfig`]: deterministic in-memory transport with fault injection |
//! | [`rng`] | [`SplitMix64`] deterministic PRNG |
//! | [`messages`] | [`NetMessage`] and the message structs (handshake, ping, input + redundancy, authoritative `PlayerStates`, RPC, ...) |
//! | [`delta`] | [`DeltaHeader`], [`NetFieldMask`], [`ObjectState`], [`DeltaWriter`]/[`DeltaReader`], [`SnapshotDelta`], [`DeltaReplica`] |
//! | [`replication`] | [`SpawnRecord`], [`SnapshotAck`], [`diff_mask`], [`InterestSet`] (wave 22A) |
//!
//! | [`registry`] | [`NetRegistries`]: owner-tagged message/RPC/event/RNG-stream registries (plan 45 API-2b) |
//! # Protocol version
//!
//! [`PROTOCOL_VERSION`] is exchanged in [`ClientHello::protocol`] (checked by
//! [`ClientHello::check_against`], which returns a [`ServerReject`]) and prefixed to every packet
//! by [`NetMessage::encode_envelope`]; a mismatch fails with
//! [`NetError::UnsupportedProtocol`].
//!
//! # Quick tour
//!
//! ```
//! use gwe_net::{
//!     Channel, ClientHello, DeltaHeader, DeltaReplica, DeltaWriter, MemoryNetwork, NetEvent,
//!     NetFieldMask, NetMessage, NetWriter, ObjectDelta, ObjectState, PeerId, SnapshotDelta, Tick,
//!     Transport, PROTOCOL_VERSION,
//! };
//!
//! // Two nodes on a lossless in-memory network (`a` = server peer 0, `b` = client peer 1).
//! let mut pair = MemoryNetwork::new(1).pair();
//! let _ = pair.step(0); // drain Connected events
//!
//! // Handshake: hello -> welcome.
//! let hello = NetMessage::ClientHello(ClientHello {
//!     protocol: PROTOCOL_VERSION,
//!     level: "factory".into(),
//!     configs_hash: 11,
//!     geom_hash: 22,
//!     cform_hash: 33,
//!     name: "ruut".into(),
//! });
//! let bytes = hello.encode_envelope();
//! let b_peer = pair.b.peer();
//! pair.a.send(b_peer, Channel::ReliableOrdered, &bytes).unwrap();
//! let (_, client_events) = pair.step(0);
//! assert!(matches!(&client_events[0], NetEvent::Data { peer, .. } if *peer == PeerId::SERVER));
//! ```
//!
//! # Object ids
//!
//! `gwe-net` is dependency-free, so deltas carry the **raw** `ObjectId` value (`u32`): the number
//! from `gwe_core::ObjectId::raw()` (`gwe_core::ObjectId` is the newtype over `u32` with the
//! legacy/dynamic ranges). The reserved values `0`, `0xFFFF` and `0xFFFF_FFFF` are rejected on
//! decode with [`NetError::InvalidObjectId`].
//!
//! # Quantization numbers (D27)
//!
//! * position — fixed point `1/128 m`, range `±1024 m`: worst-case error **3.9 mm** (≤ 1 cm), at
//!   most 9 bytes per object;
//! * yaw/pitch — `u16` over a full turn: error **≤ 4.79e-5 rad** (≈ 0.0027°), 2 bytes each;
//! * input axes — `u16` over `-1..=1`: error ≤ 3.1e-5;
//! * HP — varint in 0.1 HP units, saturating at 6553.5 HP;
//! * a full common object record is at most 38 bytes, a position-only delta 10
//!   bytes (1 mask byte + ≤ 9 position bytes).

#![forbid(unsafe_code)]

pub mod codec;
pub mod delta;
pub mod error;
pub mod intents;
pub mod memory;
pub mod messages;
pub mod ragdolls;
pub mod replication;
pub mod rng;
pub mod transport;
pub mod types;
pub mod registry;
pub use registry::{
    net_event_value, net_message_value, rng_stream_value, rpc_value, validate_stream_name,
    NetEventDef, NetMessageDef, NetMessageDirection, NetRegistries, NetRegistryCounts,
    RecipientFilter, RngAlgorithm, RngStreamDef, RpcAuthority, RpcDef, BUILTIN_PROVIDER,
    MAX_STREAM_NAME_BYTES,
};
pub use intents::{
    decode_rpc_payload, encode_rpc_payload, validate_rpc_name, EventQueue, GameEvent,
    GameEventKind, GameEventPacket, Intent, IntentKind, IntentPacket, IntentReject,
    IntentRejectCode, InteractContext, RpcValue, MAX_DAMAGE_AMOUNT, MAX_EVENTS_PER_PACKET,
    MAX_EVENT_QUEUE, MAX_ITEM_SECTION_BYTES, MAX_REJECT_REASON_BYTES, MAX_RPC_NAME_BYTES,
    MAX_RPC_PAYLOAD_ARGS, MAX_RPC_STRING_BYTES, MAX_SOUND_KIND, MAX_SOUND_RADIUS,
};

pub use codec::{
    dequantize_angle_u16, dequantize_axis, dequantize_pos_component, dequantize_unit_u16,
    quantize_angle_u16, quantize_axis, quantize_pos_component, quantize_unit_u16, zigzag_decode_i32,
    zigzag_decode_i64, zigzag_encode_i32, zigzag_encode_i64, NetReader, NetWriter,
    ANGLE_MAX_ERROR_RADIANS, ANGLE_STEPS, ANGLE_STEP_RADIANS, AXIS_STEPS, MAX_VARINT_U32_BYTES,
    MAX_VARINT_U64_BYTES, POS_MAX_ERROR_METERS, POS_MAX_METERS, POS_MAX_QUANT, POS_SCALE,
};
pub use delta::{
    build_ack_bits, dequantize_hp, quantize_hp, read_object_fields, write_object_fields,
    ApplyOutcome, DeltaHeader, DeltaReader, DeltaReplica, DeltaWriter, NetFieldMask, NpcCover,
    NpcPresentation, ObjectDelta, ObjectState, SnapshotDelta, HP_MAX, HP_SCALE, MAX_DELTA_OBJECTS,
    MAX_NPC_SLOTS, MAX_OBJECT_RECORD_BYTES, OBJECT_ID_INVALID, OBJECT_ID_NONE, OBJECT_ID_RESERVED,
};
pub use error::{NetError, TransportError};
pub use memory::{
    FaultConfig, MemoryNetwork, MemoryNode, NetPair, MEMORY_MAX_PAYLOAD, REASON_DISCONNECTED,
    REASON_LOCAL_DISCONNECT, REASON_PEER_DISCONNECT, REASON_PEER_SHUTDOWN,
};
pub use messages::{
    ClientHello, Disconnect, InputCommand, InputPacket, LevelFingerprint, NetMessage, Ping,
    PlayerState, PlayerStatesPacket, Pong, RejectCode, ResumeHello, RpcCall, ServerReject,
    ServerWelcome, SessionToken, SnapshotPart, SnapshotRequest, INPUT_FLAGS_MAX,
    MAX_INPUT_COMMANDS, MAX_PLAYER_STATES, MAX_RPC_ARGS, MAX_SNAPSHOT_PARTS,
    MAX_SNAPSHOT_TOTAL_BYTES, MAX_STRING_BYTES,
};
pub use ragdolls::{RagdollDelta, RagdollPart, RagdollPose, RagdollSnapshot, MAX_RAGDOLL_POSES, RAGDOLL_PARTS};
pub use replication::{
    diff_mask, spawns_checksum, InterestConfig, InterestDiff, InterestObject, InterestSet,
    SnapshotAck, SpawnRecord, MAX_DESPOWNS, MAX_SPAWNS,
};
pub use rng::SplitMix64;
pub use transport::{NetEvent, Transport, DEFAULT_MAX_PAYLOAD};
pub use types::{Channel, PeerId, Tick, MAX_CLIENTS, PROTOCOL_VERSION};

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end smoke test: handshake -> delta -> replica, over the in-memory transport with
    /// 30% packet loss and 50–150 ms latency.
    #[test]
    fn session_flow_over_lossy_memory_network() {
        let faults = FaultConfig::new()
            .with_latency(50, 150)
            .with_loss(0.3);
        let mut pair = NetPair::with_config(2026, faults);
        let _ = pair.step(0);

        // Sanity: the crate types are re-exported and usable from the root.
        assert_eq!(PROTOCOL_VERSION, 15);
        assert_eq!(Channel::ALL.len(), 4);

        // Handshake messages survive the wire (the transport itself is lossy, so the session
        // layer retries; here we just push the packets until the client gets one).
        let hello = NetMessage::ClientHello(ClientHello {
            protocol: PROTOCOL_VERSION,
            level: "factory".into(),
            configs_hash: 1,
            geom_hash: 2,
            cform_hash: 3,
            name: "ruut".into(),
        });
        let hello_bytes = hello.encode_envelope();
        let b_peer = pair.b.peer();
        let mut received = None;
        for _ in 0..64 {
            pair.a
                .send(b_peer, Channel::ReliableOrdered, &hello_bytes)
                .unwrap();
            let (_, client_events) = pair.step(50);
            for event in client_events {
                if let NetEvent::Data { payload, .. } = event {
                    received = Some(NetMessage::decode_envelope(&payload).unwrap());
                    break;
                }
            }
            if received.is_some() {
                break;
            }
        }
        assert_eq!(received, Some(hello));

        // Delta: full snapshot at tick 10, then a position-only delta at tick 11 applied on top.
        let mut base = ObjectState {
            position: [10.0, 0.0, -5.0],
            yaw: 0.5,
            pitch: 0.0,
            velocity: [0.0; 3],
            anim_clip: 1,
            anim_phase: 0.0,
            hp: 100.0,
            flags: 1,
            npc: None,
        };
        let mut writer = DeltaWriter::new();
        writer.write(&base, NetFieldMask::ALL);
        let full = SnapshotDelta {
            tick: Tick::new(10),
            header: DeltaHeader::default(),
            objects: vec![ObjectDelta::new(42, writer.into_bytes())],
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        let mut replica = DeltaReplica::new();
        let outcome = replica.apply(&full).unwrap();
        assert!(outcome.full);

        base.position = [12.5, 0.0, -5.0];
        let mut writer = DeltaWriter::new();
        writer.write(&base, NetFieldMask::POSITION);
        let delta = SnapshotDelta {
            tick: Tick::new(11),
            header: DeltaHeader {
                base_tick: Tick::new(10),
                acked_tick: Tick::new(11),
                ack_bits: 0,
            },
            objects: vec![ObjectDelta::new(42, writer.into_bytes())],
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        let outcome = replica.apply(&delta).unwrap();
        assert!(!outcome.full);
        assert_eq!(replica.tick(), Tick::new(11));
        let state = replica.object(42).unwrap();
        assert!((state.position[0] - 12.5).abs() <= POS_MAX_ERROR_METERS + 1e-6);
        assert!((state.hp - 100.0).abs() < 1e-3);
        assert_eq!(state.flags, 1);

        // A delta for a base the replica does not have asks for a full snapshot instead.
        let stale = SnapshotDelta {
            tick: Tick::new(12),
            header: DeltaHeader {
                base_tick: Tick::new(7),
                acked_tick: Tick::new(12),
                ack_bits: 0,
            },
            objects: Vec::new(),
            spawns: Vec::new(),
            despawns: Vec::new(),
        };
        assert_eq!(
            replica.apply(&stale),
            Err(NetError::MissingBase {
                tick: 7,
                expected: 11
            })
        );
        let request = NetMessage::SnapshotRequest(SnapshotRequest {
            tick: replica.tick(),
        });
        let bytes = request.encode_envelope();
        assert_eq!(NetMessage::decode_envelope(&bytes).unwrap(), request);
    }

    #[test]
    fn raw_writer_and_reader_are_usable_from_the_crate_root() {
        let mut w = NetWriter::new();
        w.write_varint_u32(300);
        w.write_pos([1.0, 2.0, 3.0]);
        let bytes = w.into_vec();
        let mut r = NetReader::new(&bytes);
        assert_eq!(r.read_varint_u32().unwrap(), 300);
        let pos = r.read_pos().unwrap();
        assert_eq!(pos, [1.0, 2.0, 3.0]);
    }
}
