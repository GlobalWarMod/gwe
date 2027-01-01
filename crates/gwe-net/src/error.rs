//! Error types of the network contract: codec/protocol errors ([`NetError`]) and transport errors
//! ([`TransportError`]).

use std::fmt;

use crate::types::PeerId;

/// Codec and protocol errors returned by [`NetReader`](crate::NetReader),
/// [`NetMessage::decode`](crate::messages::NetMessage::decode) and the delta helpers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetError {
    /// A read ran past the end of the buffer.
    UnexpectedEof {
        /// Bytes required for the read.
        needed: usize,
        /// Bytes left in the buffer.
        available: usize,
    },
    /// A LEB128 varint did not terminate within the maximum number of bytes (`5` for `u32`, `10`
    /// for `u64`) or its last byte overflowed the target type.
    VarintOverflow,
    /// A boolean byte was neither `0` nor `1`.
    InvalidBool(u8),
    /// An unknown [`Channel`](crate::Channel) discriminant.
    InvalidChannel(u8),
    /// An unknown message tag.
    UnknownMessageTag(u8),
    /// An unknown [`RejectCode`](crate::messages::RejectCode) discriminant.
    InvalidRejectCode(u8),
    /// A [`NetFieldMask`](crate::delta::NetFieldMask) had bits outside [`NetFieldMask::ALL`](crate::delta::NetFieldMask::ALL).
    InvalidFieldMask(u16),
    /// An NPC presentation field was outside its wire domain.
    InvalidNpcPresentation,
    /// A ragdoll pose includes an invalid transform, tick or repeated identity.
    InvalidRagdollPose,
    /// A string was not valid UTF-8.
    InvalidUtf8,
    /// The packet protocol version differs from [`PROTOCOL_VERSION`](crate::PROTOCOL_VERSION).
    UnsupportedProtocol {
        /// Version found in the packet.
        found: u32,
        /// Version supported by this build.
        supported: u32,
    },
    /// A length-prefixed field exceeds the decoder limit.
    LengthLimit {
        /// What was being read.
        what: &'static str,
        /// Length stored in the input.
        len: usize,
        /// Maximum accepted length.
        max: usize,
    },
    /// An array count exceeds the decoder limit.
    CountLimit {
        /// What was being read.
        what: &'static str,
        /// Count stored in the input.
        count: usize,
        /// Maximum accepted count.
        max: usize,
    },
    /// An object id is reserved (`0`, `0xFFFF` or `0xFFFF_FFFF`).
    InvalidObjectId(u32),
    /// A player state carried an invalid peer id (`PeerId::NONE` or outside the client range).
    InvalidPeerId(u16),
    /// A [`PlayerStates`](crate::PlayerStatesPacket) listed the same peer twice.
    DuplicatePlayerPeer(u16),
    /// An [`InputCommand`](crate::InputCommand) flags byte had reserved bits set.
    InvalidInputFlags(u8),
    /// An intent kind byte is unknown (`gwe-net` wave 22C [`crate::intents::IntentKind`]).
    InvalidIntentKind(u8),
    /// An interact context byte is unknown ([`crate::intents::InteractContext`]).
    InvalidIntentContext(u8),
    /// An intent carries a field outside its wire domain (non-finite aim, stray target/context).
    InvalidIntentField {
        /// Offending field.
        what: &'static str,
    },
    /// A gameplay event kind byte is unknown ([`crate::intents::GameEvent`]).
    InvalidGameEventKind(u8),
    /// A gameplay event carries an out-of-domain field (amount, radius, phase, kind).
    InvalidGameEventField {
        /// Offending field.
        what: &'static str,
    },
    /// An RPC name is empty, too long or contains characters outside `[A-Za-z0-9_.:-]`.
    InvalidRpcName,
    /// An RPC numeric argument is `NaN` or infinite.
    InvalidRpcValue,
    /// An RPC payload value tag is unknown.
    InvalidRpcValueTag(u8),
    /// A delta cannot be applied on top of the replica state: the base snapshot is missing or a
    /// different one. The caller requests a full snapshot (`SnapshotRequest`, `base_tick == 0`).
    MissingBase {
        /// `header.base_tick` of the delta.
        tick: u64,
        /// Replica tick the delta can be applied on.
        expected: u64,
    },
    /// Bytes are left after a complete decode.
    TrailingBytes {
        /// Number of unconsumed bytes.
        count: usize,
    },
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            NetError::UnexpectedEof { needed, available } => write!(
                f,
                "unexpected end of input: needed {needed} bytes, {available} available"
            ),
            NetError::VarintOverflow => f.write_str("malformed varint (too long or overflows)"),
            NetError::InvalidBool(raw) => write!(f, "invalid boolean byte {raw}"),
            NetError::InvalidChannel(raw) => write!(f, "unknown channel {raw}"),
            NetError::UnknownMessageTag(raw) => write!(f, "unknown message tag {raw}"),
            NetError::InvalidRejectCode(raw) => write!(f, "unknown reject code {raw}"),
            NetError::InvalidRagdollPose => write!(f, "invalid ragdoll pose"),
            NetError::InvalidNpcPresentation => write!(f, "invalid NPC presentation"),
            NetError::InvalidFieldMask(raw) => write!(f, "invalid field mask {raw:#06x}"),
            NetError::InvalidUtf8 => f.write_str("invalid UTF-8 string"),
            NetError::UnsupportedProtocol { found, supported } => write!(
                f,
                "unsupported protocol version {found} (this build speaks {supported})"
            ),
            NetError::LengthLimit { what, len, max } => {
                write!(f, "{what} length {len} exceeds the limit {max}")
            }
            NetError::CountLimit { what, count, max } => {
                write!(f, "{what} count {count} exceeds the limit {max}")
            }
            NetError::InvalidPeerId(raw) => write!(f, "invalid player peer id {raw}"),
            NetError::DuplicatePlayerPeer(raw) => write!(f, "duplicate player peer id {raw}"),
            NetError::InvalidInputFlags(raw) => write!(f, "invalid input flags {raw:#04x}"),
            NetError::InvalidIntentKind(raw) => write!(f, "unknown intent kind {raw}"),
            NetError::InvalidIntentContext(raw) => write!(f, "unknown interact context {raw}"),
            NetError::InvalidIntentField { what } => write!(f, "invalid intent field ({what})"),
            NetError::InvalidGameEventKind(raw) => write!(f, "unknown game event kind {raw}"),
            NetError::InvalidGameEventField { what } => {
                write!(f, "invalid game event field ({what})")
            }
            NetError::InvalidRpcName => f.write_str("invalid rpc name"),
            NetError::InvalidRpcValue => f.write_str("invalid rpc value (non-finite number)"),
            NetError::InvalidRpcValueTag(raw) => write!(f, "unknown rpc value tag {raw}"),
            NetError::InvalidObjectId(raw) => write!(f, "invalid object id {raw}"),
            NetError::MissingBase { tick, expected } => write!(
                f,
                "delta base {tick} does not match the replica tick {expected}"
            ),
            NetError::TrailingBytes { count } => write!(f, "{count} trailing bytes after decode"),
        }
    }
}

impl std::error::Error for NetError {}

/// Errors returned by [`Transport::send`](crate::Transport::send) and the memory transport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// The payload exceeds the transport's maximum payload size.
    PayloadTooLarge {
        /// Payload length in bytes.
        len: usize,
        /// Maximum accepted payload length.
        max: usize,
    },
    /// The peer is unknown or no longer connected.
    NotConnected(PeerId),
    /// The transport (or node) is shut down.
    Closed,
    /// Transport-specific failure described as text (I/O errors of `gwe-net-udp`).
    Other(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::PayloadTooLarge { len, max } => {
                write!(f, "payload of {len} bytes exceeds the {max} byte limit")
            }
            TransportError::NotConnected(peer) => write!(f, "peer {peer} is not connected"),
            TransportError::Closed => f.write_str("transport is closed"),
            TransportError::Other(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for TransportError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_display_and_are_std_errors() {
        let errors = [
            NetError::UnexpectedEof {
                needed: 4,
                available: 1,
            },
            NetError::VarintOverflow,
            NetError::InvalidBool(2),
            NetError::InvalidChannel(9),
            NetError::UnknownMessageTag(200),
            NetError::InvalidRejectCode(99),
            NetError::InvalidFieldMask(0xFFFF),
            NetError::InvalidUtf8,
            NetError::UnsupportedProtocol {
                found: 2,
                supported: 1,
            },
            NetError::LengthLimit {
                what: "string",
                len: 9999,
                max: 1024,
            },
            NetError::CountLimit {
                what: "input commands",
                count: 99,
                max: 8,
            },
            NetError::InvalidObjectId(0),
            NetError::InvalidPeerId(0xFFFF),
            NetError::DuplicatePlayerPeer(3),
            NetError::InvalidInputFlags(0x80),
            NetError::MissingBase {
                tick: 10,
                expected: 12,
            },
            NetError::TrailingBytes { count: 3 },
        ];
        for error in errors {
            let text = error.to_string();
            assert!(!text.is_empty());
            let _: &dyn std::error::Error = &error;
        }
        assert!(NetError::UnsupportedProtocol {
            found: 2,
            supported: 1
        }
        .to_string()
        .contains("2"));
    }

    #[test]
    fn transport_errors_display_and_are_std_errors() {
        let errors = [
            TransportError::PayloadTooLarge { len: 2000, max: 1200 },
            TransportError::NotConnected(PeerId::new(3)),
            TransportError::Closed,
            TransportError::Other("socket error".to_owned()),
        ];
        for error in errors {
            assert!(!error.to_string().is_empty());
            let _: &dyn std::error::Error = &error;
        }
        assert!(TransportError::NotConnected(PeerId::new(3))
            .to_string()
            .contains("peer3"));
    }
}
