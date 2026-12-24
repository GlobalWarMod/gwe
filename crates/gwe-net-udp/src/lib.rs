//! `gwe-net-udp`: the UDP transport adapter of GlobalWar Engine (D27, wave 21B).
//!
//! [`UdpTransport`] implements [`gwe_net::Transport`] over a non-blocking `std::net::UdpSocket`.
//! The crate depends on `std` plus the `gwe-net` contract only (`#![forbid(unsafe_code)]`, no
//! external crates, no threads, no blocking calls).
//!
//! | module | contents |
//! |---|---|
//! | [`config`] | [`TransportConfig`], [`LinkFaults`] (limits, timers, simulated link faults), wire layout constants |
//! | [`stats`] | [`TransportStats`], [`PeerStats`] |
//! | `packet` | wire format: 18-byte packet header, frames (channel + message id + optional fragment header + payload) |
//! | `channels` | per-channel receive state: ordering, dedup window, sequenced staleness |
//! | `reassembly` | fragment reassembly with TTL and count/size limits |
//! | `peer` | per-peer state: send queue, ack/retransmit/RTT bookkeeping, timers |
//! | `socket` | `DatagramSocket`: non-blocking UDP I/O plus optional simulated faults (loss/delay/duplicate) |
//! | `transport` | [`UdpTransport`]: role (server/client), handshake, [`gwe_net::NetEvent`] production |
//!
//! # Wire format
//!
//! One datagram never exceeds [`config::MAX_DATAGRAM_LEN`] (`1200` bytes, matching
//! [`gwe_net::DEFAULT_MAX_PAYLOAD`]). Little-endian integers everywhere.
//!
//! ```text
//! packet header (18 bytes)
//!   0..2   magic "GW"
//!   2      wire version (1)
//!   3      low nibble: kind (0 Data, 1 Connect, 2 ConnectAck, 3 KeepAlive, 4 Disconnect)
//!          high nibble: flags (reserved, 0)
//!   4..8   seq u32           per-direction datagram sequence number
//!   8..12  ack u32           highest received seq from the remote side
//!   12..16 ack_bits u32      bit i = datagram (ack - 1 - i) received (32-packet window)
//!   16..18 frame_count u16   number of frames that follow (Data only)
//! frame (Data packets; 8-byte header, 12 bytes when fragmented)
//!   channel u8               gwe_net::Channel discriminant (0..=3)
//!   flags u8                 bit 0 = fragmented
//!   message_id u32           per-channel message sequence number (send order)
//!   frag_index u16           present when fragmented
//!   frag_count u16           present when fragmented (>= 2)
//!   len u16                  payload length
//!   payload [u8; len]
//! control tail
//!   ConnectAck: assigned peer id u16 (2 bytes); Connect/KeepAlive/Disconnect: empty
//! ```
//!
//! # Channels
//!
//! * `Unreliable` — sent once, delivered once per arriving copy (may be lost/duplicated/reordered).
//! * `UnreliableSequenced` — as above, but a message whose `message_id` is older than the last
//!   delivered one is dropped.
//! * `ReliableUnordered` — retransmitted until acked; duplicates removed with a 256-entry sliding
//!   dedup window; delivered as soon as complete.
//! * `ReliableOrdered` — retransmitted until acked; delivered strictly in `message_id` order via a
//!   bounded reorder buffer (`TransportConfig::max_ordered_messages`).
//!
//! Reliable delivery is packet-level: every sent datagram carries a `seq`; the peer acknowledges
//! it with `ack`/`ack_bits`. Unacknowledged reliable frames are re-queued after
//! `max(retransmit_ms, 2 * rtt_estimate)` and resent in a fresh datagram (up to
//! `max_retransmits` attempts, then the peer is disconnected). Fragmented messages are split at
//! the frame level and reassembled per peer with a TTL and count limits.
//!
//! # Example
//!
//! ```no_run
//! use gwe_net_udp::UdpTransport;
//! use gwe_net::{Channel, NetEvent, PeerId, Transport};
//!
//! let mut server = UdpTransport::bind("127.0.0.1:0").unwrap();
//! let addr = server.local_addr().unwrap();
//! let mut client = UdpTransport::connect(&addr).unwrap();
//! let mut events = Vec::new();
//! // poll both sides until the handshake completes, then exchange data
//! server.poll(&mut events);
//! client.poll(&mut events);
//! ```

#![forbid(unsafe_code)]

pub mod config;
mod channels;
mod packet;
mod peer;
mod reassembly;
mod socket;
pub mod stats;
mod transport;

pub use config::{LinkFaults, TransportConfig};
pub use stats::{PeerStats, TransportStats};
pub use transport::UdpTransport;
