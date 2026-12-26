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
//! | `reassembly` | fragment reassembly with TTL, count and byte budgets (oldest eviction) |
//! | `peer` | per-peer state: send queue, ack/retransmit/RTT bookkeeping, handshake phase, timers |
//! | `socket` | `DatagramSocket`: non-blocking UDP I/O plus optional simulated faults (loss/delay/duplicate) |
//! | `transport` | [`UdpTransport`]: role (server/client), handshake, [`gwe_net::NetEvent`] production |
//!
//! # Handshake
//!
//! ```text
//! client                                   server
//!   Connect []            ------------>    unknown address: rate/capacity check,
//!                                          half-open entry (addr, reserved id), start timer
//!   ConnectAck [id]       <------------    (no Connected event yet)
//!   Connect [id]          ------------>    id matches the half-open entry: promote to a peer,
//!                                          emit Connected { peer: id }
//!   ConnectAck [id]       <------------    confirm-ack (fresh seq, idempotent)
//!   Connected { SERVER }  <--- emitted only on the confirm-ack
//! ```
//!
//! * The client starts in `Connecting` and retries `Connect []` every
//!   [`TransportConfig::connect_retry_ms`]; a valid `ConnectAck` (tail: exactly 2 bytes with an
//!   assigned id in `1..=MAX_CLIENTS`) stores [`UdpTransport::local_peer`] and moves it to
//!   `Confirming`, where it retries `Connect [assigned]` until a `ConnectAck` whose `ack`
//!   field actually names one of those `Connect [assigned]` datagrams arrives (a real server
//!   sets it when it promotes the peer). `Connected { peer: PeerId::SERVER }` is emitted only
//!   after that round trip, so a lost `ConnectAck` still yields a valid connection, while a
//!   duplicate or late *preliminary* `ConnectAck` (`ack == 0`) can never complete the handshake
//!   from the client side alone. `Data`/`KeepAlive` datagrams from the server address are
//!   ignored until the handshake completes.
//! * The server never creates a peer from a bare `Connect`: it records a **half-open** entry
//!   (capped by [`TransportConfig::max_half_open`], sharing [`TransportConfig::max_peers`]
//!   capacity, expiring after [`TransportConfig::half_open_timeout_ms`], created only while the
//!   global budget [`TransportConfig::connect_rate_limit_pps`] allows). `Connected` is emitted
//!   only when the address echoes the assigned id (`Connect [id]`), proving it received the
//!   `ConnectAck`. Spoofed `Connect` floods therefore cannot fill the peer table or produce
//!   phantom `Connected` events.
//! * Repeated `Connect` / `Connect [id]` datagrams from a known peer refresh its liveness and are
//!   answered with another `ConnectAck` (idempotent, handles lost acks).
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
//!   ConnectAck:    assigned peer id u16 (2 bytes)
//!   Connect:       empty (request) or assigned peer id u16 (confirmation)
//!   KeepAlive / Disconnect: empty
//! ```
//!
//! # Channels
//!
//! * `Unreliable` — sent once, delivered once per arriving copy (may be lost/duplicated/reordered).
//! * `UnreliableSequenced` — as above, but a message whose `message_id` is older than the last
//!   delivered one is dropped.
//! * `ReliableUnordered` — retransmitted until acked; duplicates removed with a 256-entry sliding
//!   dedup window; delivered as soon as complete. The sender bounds the span of unacknowledged
//!   `message_id`s to 255 ids ahead of the oldest unacknowledged one (`DEDUP_WINDOW - 1`), so a
//!   delayed message can never fall out of the receiver's window before its retransmission
//!   arrives; a send beyond that window fails with [`SEND_QUEUE_FULL`].
//! * `ReliableOrdered` — retransmitted until acked; delivered strictly in `message_id` order via a
//!   bounded reorder buffer (`TransportConfig::max_ordered_messages` **and**
//!   `TransportConfig::max_ordered_bytes`; exceeding either disconnects the peer with
//!   `reason: "ordered buffer overflow"`). The same reliable message window applies.
//!
//! All sequence comparisons (datagram `seq`, channel `message_id`) use unsigned wrapping
//! arithmetic: distances of half the `u32` range (`0x8000_0000`) are ambiguous and treated as old
//! / duplicate. No input can overflow or panic.
//!
//! Reliable delivery is packet-level: every sent datagram carries a `seq`; the peer acknowledges
//! it with `ack`/`ack_bits` (one `ack` number plus a 32-datagram bitmap). No more than
//! [`TransportConfig::send_window_datagrams`] reliable datagrams (default 32) are kept in flight,
//! so every outstanding reliable datagram fits the peer's 33-number bitmap; the receiver also
//! sends an intermediate `KeepAlive` acknowledgement before a received-but-not-yet-reported
//! datagram number would fall out of that bitmap (reliable frames beyond the window stay queued
//! while unreliable input/control frames keep flowing). Unacknowledged reliable datagrams are
//! retransmitted under the **same** `seq` after `max(retransmit_ms, 2 * rtt_estimate)`
//! (multiplied by `INITIAL_RTO_FACTOR` while no RTT sample exists yet, and doubled per timeout
//! up to `2^RTO_BACKOFF_MAX_SHIFT` times the base), so an acknowledgement of any attempt closes
//! the frames; only when the peer's 32-datagram bitmap can no longer name the old `seq` are the
//! frames resent under a fresh number. A frame exceeding `max_retransmits` attempts disconnects
//! the peer with `Disconnected { reason: "retransmit limit" }`. Datagrams that were
//! retransmitted do not provide RTT samples (Karn), and stale/duplicate acknowledgements only
//! confirm the datagram numbers they actually name.
//!
//! Fragmented messages are split at the frame level and reassembled per peer with a TTL, count
//! and byte budget. A datagram acknowledgement only proves that one fragment arrived, so the
//! reassembly table reserves the worst-case size of a message (`frag_count * 1170` bytes) at
//! admission, re-checks the bytes before every unique fragment, pins the assemblies of reliable
//! channels (they are never evicted; only unreliable assemblies are evicted, oldest first) and
//! releases the reservation on completion, eviction, expiry or when the peer leaves. A reliable
//! assembly that cannot be admitted or continued within the budget, or that makes no progress
//! within `reassembly_ttl_ms`, disconnects the peer with an explicit channel error
//! (`"fragment reassembly failed"` / `"fragment reassembly timeout"`) instead of silently losing
//! confirmed fragments and stalling an ordered stream.
//!
//! # Limits, backpressure and accounting
//!
//! * `rate_limit_pps` plays two roles: incoming datagrams above the per-peer limit are dropped
//!   (counted in `dropped`, the peer stays connected), and outgoing datagrams are paced. The
//!   total outgoing queue (`pending + in_flight`, including frames waiting for a retransmit) is
//!   bounded by `TransportConfig::max_pending_bytes`; reliable messages may only use the part
//!   above `reserved_send_bytes` (default 32 KiB, at most half the budget), leaving room for
//!   unreliable input/control traffic. A send that would exceed the budget (or the reliable
//!   message window) returns `TransportError::Other("send queue is full")` ([`SEND_QUEUE_FULL`])
//!   without consuming the message id or counters.
//! * `send` validates the payload size and queue budget **before** consuming a `message_id`,
//!   incrementing `messages_sent` or touching the frame queue.
//! * Duplicate/stale datagrams are counted in `dropped`; they never refresh the peer's liveness
//!   (`timeout_ms`) or `packets_recv`.
//! * Statistics have one accounting path: every datagram is counted exactly once, either in the
//!   live peer's [`PeerStats`] or in transport-wide counters (half-open handshake datagrams,
//!   datagram-level drops, and the folded totals of removed peers). [`UdpTransport::stats`] sums
//!   both, so totals never double count and survive peer removal.
//! * Receive errors other than `WouldBlock` (for example Windows `ConnectionReset` after an ICMP
//!   port-unreachable) are counted in `dropped` and do not stop the receive loop; `Interrupted` is
//!   retried internally.
//!
//! # Client state after timeout
//!
//! When the server stops answering, the client emits
//! `Disconnected { peer: PeerId::SERVER, reason: "timeout" }` and removes its only peer. It does
//! **not** reconnect automatically: `send` then returns `NotConnected(SERVER)`. Reconnecting is
//! the session layer's responsibility (create a new [`UdpTransport::connect`]).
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
pub use peer::SEND_QUEUE_FULL;
pub use stats::{PeerStats, TransportStats};
pub use transport::UdpTransport;
