//! Transport contract: [`Transport`] trait and [`NetEvent`].
//!
//! `MemoryTransport` ([`crate::memory`]) implements it for tests; `gwe-net-udp` (wave 21B)
//! implements it over `UdpSocket`. The signatures are fixed: 21B/21C code against them.

use crate::error::TransportError;
use crate::types::{Channel, PeerId};

/// Default maximum payload size of a single transport datagram, in bytes.
///
/// 1200 bytes leaves room for the protocol header inside a 1500-byte Ethernet MTU (IP + UDP
/// headers are 28 bytes on IPv4) and lets `gwe-net-udp` fragment larger messages.
pub const DEFAULT_MAX_PAYLOAD: usize = 1200;

/// Events produced by a transport for the session layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NetEvent {
    /// A peer connected (a new client completed the transport handshake on the server, or the
    /// server accepted the client).
    Connected {
        /// The peer that is now connected.
        peer: PeerId,
    },
    /// A peer disconnected (clean disconnect, timeout or transport error).
    Disconnected {
        /// The peer that is gone.
        peer: PeerId,
        /// Human-readable reason (diagnostics/logs).
        reason: String,
    },
    /// A datagram arrived on `channel` from `peer`.
    Data {
        /// The sender.
        peer: PeerId,
        /// The channel the datagram was sent on.
        channel: Channel,
        /// The payload bytes (already reassembled by the transport).
        payload: Vec<u8>,
    },
}

/// Transport contract implemented by `MemoryTransport` (tests) and `gwe-net-udp` (real sockets).
pub trait Transport {
    /// Human-readable local address (`"127.0.0.1:27015"`, `"memory://peer-0"`), if bound.
    fn local_addr(&self) -> Option<String> {
        None
    }

    /// Maximum payload size accepted by [`Transport::send`], in bytes.
    fn max_payload(&self) -> usize {
        DEFAULT_MAX_PAYLOAD
    }

    /// Sends a datagram on `channel` to `peer`.
    ///
    /// Returns [`TransportError::PayloadTooLarge`] when `payload.len() > max_payload()` and
    /// [`TransportError::NotConnected`] when the peer is unknown or not connected.
    fn send(&mut self, peer: PeerId, channel: Channel, payload: &[u8]) -> Result<(), TransportError>;

    /// Appends every pending event to `events` (the caller's vector is not cleared).
    fn poll(&mut self, events: &mut Vec<NetEvent>);

    /// Closes the connection to `peer` (a no-op when not connected). The local side receives a
    /// [`NetEvent::Disconnected`] event for `peer` on the next [`Transport::poll`].
    fn disconnect(&mut self, _peer: PeerId) {}
}
