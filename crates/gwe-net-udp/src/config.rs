//! Transport configuration: wire layout constants, limits, timers and simulated link faults.
//!
//! The wire layout constants are fixed by the protocol: a datagram never exceeds
//! [`MAX_DATAGRAM_LEN`] (`1200` bytes, matching [`gwe_net::DEFAULT_MAX_PAYLOAD`]) including the
//! packet header and the frame headers, so a datagram fits into a 1500-byte Ethernet MTU with
//! UDP/IPv4 overhead.

use gwe_net::{DEFAULT_MAX_PAYLOAD, MAX_CLIENTS};

/// Two-byte magic that starts every datagram.
pub const WIRE_MAGIC: [u8; 2] = *b"GW";
/// Wire format version (bumped on any incompatible layout change).
pub const WIRE_VERSION: u8 = 1;
/// Maximum size of one UDP datagram (header + frames), in bytes.
pub const MAX_DATAGRAM_LEN: usize = DEFAULT_MAX_PAYLOAD;
/// Packet header size, in bytes: magic (2) + version (1) + kind/flags (1) + seq (4) + ack (4) +
/// ack_bits (4) + frame_count (2).
pub const PACKET_HEADER_LEN: usize = 18;
/// Frame header size of an unfragmented frame, in bytes: channel (1) + flags (1) + message_id (4)
/// + len (2).
pub const FRAME_HEADER_LEN: usize = 8;
/// Extra frame header bytes of a fragmented frame: frag_index (2) + frag_count (2).
pub const FRAGMENT_HEADER_EXTRA: usize = 4;
/// Largest payload that fits into one datagram as a single unfragmented frame.
pub const MAX_FRAME_PAYLOAD: usize = MAX_DATAGRAM_LEN - PACKET_HEADER_LEN - FRAME_HEADER_LEN;
/// Largest payload of one fragment: `1200 - 18 - 8 - 4 = 1170` bytes.
pub const MAX_FRAGMENT_PAYLOAD: usize =
    MAX_DATAGRAM_LEN - PACKET_HEADER_LEN - FRAME_HEADER_LEN - FRAGMENT_HEADER_EXTRA;

/// Upper bound of [`TransportConfig::max_fragments`] (bounds per-peer memory).
pub const MAX_FRAGMENTS_LIMIT: usize = 255;
/// Default maximum number of connected peers (clients) on a server.
pub const DEFAULT_MAX_PEERS: usize = 64;
/// Default maximum number of fragments per message (`32 * 1170 = 37440` bytes).
pub const DEFAULT_MAX_FRAGMENTS: usize = 32;
/// Default maximum number of concurrent fragment reassemblies per peer.
pub const DEFAULT_MAX_REASSEMBLIES: usize = 16;
/// Default byte budget of incomplete fragment reassemblies per peer (`512 KiB`).
pub const DEFAULT_MAX_REASSEMBLY_BYTES: usize = 512 * 1024;
/// Default lifetime of an incomplete reassembly, in milliseconds.
pub const DEFAULT_REASSEMBLY_TTL_MS: u64 = 5_000;
/// Default base retransmit interval, in milliseconds.
pub const DEFAULT_RETRANSMIT_MS: u64 = 100;
/// Multiplier of [`TransportConfig::retransmit_ms`] used while no RTT sample exists yet, so
/// the first reliable exchange is not retransmitted before its acknowledgement can arrive
/// (default `5` → `500 ms` initial RTO with the default `100 ms` base).
pub const INITIAL_RTO_FACTOR: u64 = 5;
/// Maximum number of doublings of the retransmit interval after consecutive timeouts
/// (bounded exponential backoff: at most `4x` the base interval, default).
pub const RTO_BACKOFF_MAX_SHIFT: u32 = 2;
/// Default maximum number of retransmission attempts of one frame before the peer is dropped.
pub const DEFAULT_MAX_RETRANSMITS: u32 = 32;
/// Default upper bound of reliable datagrams in flight per peer. The peer acknowledges one
/// `ack` datagram number plus a 32-bit `ack_bits` bitmap (33 numbers), and this window (32)
/// keeps every outstanding reliable datagram inside that bitmap; the receiver also sends an
/// intermediate acknowledgement before a received-but-unreported number would fall out.
pub const DEFAULT_SEND_WINDOW_DATAGRAMS: usize = 32;
/// Portion of [`TransportConfig::max_pending_bytes`] kept free for unreliable/input traffic so
/// a large reliable backlog cannot take the whole outgoing queue.
pub const DEFAULT_RESERVED_SEND_BYTES: usize = 32 * 1024;
/// Default keep-alive interval, in milliseconds.
pub const DEFAULT_HEARTBEAT_MS: u64 = 500;
/// Default peer timeout (no datagrams received), in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// Default connect handshake retry interval, in milliseconds.
pub const DEFAULT_CONNECT_RETRY_MS: u64 = 100;
/// Default limit of messages buffered out of order on a `ReliableOrdered` channel.
pub const DEFAULT_MAX_ORDERED_MESSAGES: usize = 1024;
/// Default byte budget of the `ReliableOrdered` reorder buffer per peer (`512 KiB`).
pub const DEFAULT_MAX_ORDERED_BYTES: usize = 512 * 1024;
/// Default byte budget of the outgoing frame queue per peer (`256 KiB`).
pub const DEFAULT_MAX_PENDING_BYTES: usize = 256 * 1024;
/// Default maximum number of half-open (not yet confirmed) `Connect` handshakes on a server.
pub const DEFAULT_MAX_HALF_OPEN: usize = 8;
/// Default lifetime of a half-open handshake entry, in milliseconds.
pub const DEFAULT_HALF_OPEN_TIMEOUT_MS: u64 = 1_000;
/// Default global limit of new `Connect` handshakes accepted per second on a server
/// (`0` disables the limit).
pub const DEFAULT_CONNECT_RATE_LIMIT_PPS: u32 = 32;
/// Default per-peer rate limit, packets per second (`0` disables the limit).
pub const DEFAULT_RATE_LIMIT_PPS: u32 = 0;
/// Default delay of a duplicated datagram produced by [`LinkFaults::duplicate`], in milliseconds.
pub const DEFAULT_DUPLICATE_DELAY_MS: u32 = 10;
/// Default seed of the simulated fault generator.
pub const DEFAULT_FAULT_SEED: u64 = 0x4757_5544_0000_0001;

/// Simulated link faults applied to outgoing datagrams (tests and demos only).
///
/// Defaults are clean: no loss, no duplication, no extra delay. Faults are deterministic for a
/// given [`LinkFaults::seed`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkFaults {
    /// Probability that an outgoing datagram is dropped (`0.0..=1.0`).
    pub loss: f32,
    /// Probability that an outgoing datagram is sent twice (`0.0..=1.0`).
    pub duplicate: f32,
    /// Minimum extra delay of every outgoing datagram, in milliseconds.
    pub delay_min_ms: u32,
    /// Maximum extra delay of every outgoing datagram, in milliseconds (`>= delay_min_ms`; the
    /// spread reorders packets).
    pub delay_max_ms: u32,
    /// Extra delay of the duplicated copy, in milliseconds.
    pub duplicate_delay_ms: u32,
    /// Seed of the deterministic fault generator.
    pub seed: u64,
}

impl Default for LinkFaults {
    fn default() -> Self {
        Self {
            loss: 0.0,
            duplicate: 0.0,
            delay_min_ms: 0,
            delay_max_ms: 0,
            duplicate_delay_ms: DEFAULT_DUPLICATE_DELAY_MS,
            seed: DEFAULT_FAULT_SEED,
        }
    }
}

impl LinkFaults {
    /// Clean link (same as [`LinkFaults::default`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the outgoing drop probability (clamped to `0.0..=1.0`).
    pub fn with_loss(mut self, loss: f32) -> Self {
        self.loss = clamp01(loss);
        self
    }

    /// Sets the outgoing duplication probability (clamped to `0.0..=1.0`).
    pub fn with_duplicate(mut self, duplicate: f32) -> Self {
        self.duplicate = clamp01(duplicate);
        self
    }

    /// Sets the outgoing delay range (ms); packets with different delays may be reordered.
    pub fn with_delay(mut self, min_ms: u32, max_ms: u32) -> Self {
        self.delay_min_ms = min_ms;
        self.delay_max_ms = max_ms.max(min_ms);
        self
    }

    /// Sets the seed of the deterministic fault generator.
    pub fn with_seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// `true` when no fault is enabled.
    pub fn is_clean(&self) -> bool {
        self.loss <= 0.0 && self.duplicate <= 0.0 && self.delay_max_ms == 0
    }
}

fn clamp01(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

/// Limits, timers and simulated faults of a [`crate::UdpTransport`].
///
/// The defaults are tuned for a 60 Hz listen server on a LAN/WAN: 100 ms base retransmit, 500 ms
/// keep-alive, 5 s peer timeout, up to 64 connected clients, up to 37 440-byte messages, 512 KiB
/// out-of-order and reassembly budgets per peer, 256 KiB outgoing queue per peer, and a
/// half-open handshake cap of 8 entries refreshed within 1 s at no more than 32 new `Connect`
/// handshakes per second.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportConfig {
    /// Maximum number of connected peers on a server (`1..=MAX_CLIENTS`, default 64).
    pub max_peers: usize,
    /// Maximum number of fragments per message (`1..=255`, default 32); a message is at most
    /// `max_fragments * 1170` bytes.
    pub max_fragments: usize,
    /// Maximum number of concurrent fragment reassemblies per peer (default 16).
    pub max_reassemblies: usize,
    /// Byte budget of incomplete fragment reassemblies per peer (default 512 KiB). When a new
    /// fragment would exceed either limit, the oldest incomplete assembly is evicted.
    pub max_reassembly_bytes: usize,
    /// Lifetime of an incomplete reassembly, in milliseconds (default 5000).
    pub reassembly_ttl_ms: u64,
    /// Base retransmit interval of unacknowledged reliable datagrams, in milliseconds
    /// (default 100). The effective interval is `max(retransmit_ms, 2 * rtt_ms_estimate)`,
    /// multiplied by `INITIAL_RTO_FACTOR` while no RTT sample exists yet and doubled per
    /// timeout up to `2^RTO_BACKOFF_MAX_SHIFT` times the base (bounded backoff).
    pub retransmit_ms: u64,
    /// Maximum retransmission attempts of one frame before the peer is disconnected
    /// (default 32). Retransmissions reuse the datagram sequence number while the peer's
    /// acknowledgement window can still name it, so a late acknowledgement of any attempt
    /// closes the frame instead of consuming the budget.
    pub max_retransmits: u32,
    /// Keep-alive interval, in milliseconds (default 500).
    pub heartbeat_ms: u64,
    /// Peer timeout: no fresh datagrams received for this long → `Disconnected { reason: "timeout" }`
    /// (default 5000). Duplicate/stale datagrams do not refresh it.
    pub timeout_ms: u64,
    /// Connect handshake retry interval of a client, in milliseconds (default 100).
    pub connect_retry_ms: u64,
    /// Limit of messages buffered out of order on a `ReliableOrdered` channel (default 1024).
    pub max_ordered_messages: usize,
    /// Byte budget of the `ReliableOrdered` reorder buffer per peer (default 512 KiB). Exceeding
    /// either this or [`TransportConfig::max_ordered_messages`] disconnects the peer with
    /// `reason: "ordered buffer overflow"`.
    pub max_ordered_bytes: usize,
    /// Byte budget of the outgoing frame queue per peer (default 256 KiB, wire bytes). While
    /// `rate_limit_pps` paces outgoing datagrams, further sends that would exceed this budget
    /// fail with [`crate::SEND_QUEUE_FULL`] (`TransportError::Other`).
    pub max_pending_bytes: usize,
    /// Per-peer packet rate, packets per second (`0` = disabled, default 0). Applies to **both
    /// directions**: incoming datagrams above the limit are dropped (counted, the peer stays
    /// connected) and outgoing datagrams are paced (excess frames stay queued, bounded by
    /// [`TransportConfig::max_pending_bytes`]).
    pub rate_limit_pps: u32,
    /// Maximum number of half-open server handshakes (addresses that sent `Connect` and got a
    /// `ConnectAck`, but have not yet confirmed the assigned id). Default 8, clamped to
    /// `max_peers`. When full, new `Connect` requests are dropped.
    pub max_half_open: usize,
    /// Lifetime of a half-open server handshake entry, in milliseconds (default 1000): entries
    /// that are not confirmed (or refreshed by a repeated `Connect`) within this time are
    /// discarded without emitting `Connected`.
    pub half_open_timeout_ms: u64,
    /// Global limit of **new** server handshakes accepted per second (`0` = disabled, default
    /// 32). Repeated `Connect` datagrams for an existing half-open entry do not consume budget.
    pub connect_rate_limit_pps: u32,
    /// Maximum number of reliable datagrams in flight per peer (default 32). Further reliable
    /// frames stay queued in `pending` until acknowledgements free a slot; unreliable frames
    /// keep flowing even while the window is full. The peer's acknowledgement bitmap names 33
    /// datagram numbers (`ack` plus 32 `ack_bits`), so a full window always fits it.
    pub send_window_datagrams: usize,
    /// Part of [`TransportConfig::max_pending_bytes`] reserved for unreliable/input frames: the
    /// reliable+in-flight queue may only grow up to `max_pending_bytes - reserved_send_bytes`
    /// (unless a single reliable message does not fit that smaller limit at all), so a large
    /// reliable backlog cannot block input. Default 32 KiB.
    pub reserved_send_bytes: usize,
    /// Simulated outgoing link faults (default: clean link).
    pub faults: LinkFaults,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_peers: DEFAULT_MAX_PEERS,
            max_fragments: DEFAULT_MAX_FRAGMENTS,
            max_reassemblies: DEFAULT_MAX_REASSEMBLIES,
            max_reassembly_bytes: DEFAULT_MAX_REASSEMBLY_BYTES,
            reassembly_ttl_ms: DEFAULT_REASSEMBLY_TTL_MS,
            retransmit_ms: DEFAULT_RETRANSMIT_MS,
            max_retransmits: DEFAULT_MAX_RETRANSMITS,
            heartbeat_ms: DEFAULT_HEARTBEAT_MS,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            connect_retry_ms: DEFAULT_CONNECT_RETRY_MS,
            max_ordered_messages: DEFAULT_MAX_ORDERED_MESSAGES,
            max_ordered_bytes: DEFAULT_MAX_ORDERED_BYTES,
            max_pending_bytes: DEFAULT_MAX_PENDING_BYTES,
            rate_limit_pps: DEFAULT_RATE_LIMIT_PPS,
            max_half_open: DEFAULT_MAX_HALF_OPEN,
            half_open_timeout_ms: DEFAULT_HALF_OPEN_TIMEOUT_MS,
            connect_rate_limit_pps: DEFAULT_CONNECT_RATE_LIMIT_PPS,
            send_window_datagrams: DEFAULT_SEND_WINDOW_DATAGRAMS,
            reserved_send_bytes: DEFAULT_RESERVED_SEND_BYTES,
            faults: LinkFaults::default(),
        }
    }
}

impl TransportConfig {
    /// Default configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the retransmit interval, the keep-alive interval and the peer timeout (milliseconds).
    pub fn with_timeouts(mut self, retransmit_ms: u64, heartbeat_ms: u64, timeout_ms: u64) -> Self {
        self.retransmit_ms = retransmit_ms;
        self.heartbeat_ms = heartbeat_ms;
        self.timeout_ms = timeout_ms;
        self
    }

    /// Sets the maximum number of connected peers.
    pub fn with_max_peers(mut self, max_peers: usize) -> Self {
        self.max_peers = max_peers;
        self
    }

    /// Sets the maximum number of fragments per message.
    pub fn with_max_fragments(mut self, max_fragments: usize) -> Self {
        self.max_fragments = max_fragments;
        self
    }

    /// Sets the per-peer rate limit, packets per second (`0` disables it). Applies to incoming
    /// drops and outgoing pacing alike.
    pub fn with_rate_limit_pps(mut self, rate_limit_pps: u32) -> Self {
        self.rate_limit_pps = rate_limit_pps;
        self
    }

    /// Sets the maximum number of retransmission attempts of one frame.
    pub fn with_max_retransmits(mut self, max_retransmits: u32) -> Self {
        self.max_retransmits = max_retransmits;
        self
    }

    /// Sets the byte budget of the `ReliableOrdered` reorder buffer per peer.
    pub fn with_max_ordered_bytes(mut self, max_ordered_bytes: usize) -> Self {
        self.max_ordered_bytes = max_ordered_bytes;
        self
    }

    /// Sets the byte budget of incomplete fragment reassemblies per peer.
    pub fn with_max_reassembly_bytes(mut self, max_reassembly_bytes: usize) -> Self {
        self.max_reassembly_bytes = max_reassembly_bytes;
        self
    }

    /// Sets the byte budget of the outgoing frame queue per peer.
    pub fn with_max_pending_bytes(mut self, max_pending_bytes: usize) -> Self {
        self.max_pending_bytes = max_pending_bytes;
        self
    }

    /// Sets the simulated outgoing link faults.
    pub fn with_faults(mut self, faults: LinkFaults) -> Self {
        self.faults = faults;
        self
    }

    /// Sets the maximum number of reliable datagrams in flight per peer.
    pub fn with_send_window_datagrams(mut self, send_window_datagrams: usize) -> Self {
        self.send_window_datagrams = send_window_datagrams;
        self
    }

    /// Sets the part of `max_pending_bytes` reserved for unreliable/input frames.
    pub fn with_reserved_send_bytes(mut self, reserved_send_bytes: usize) -> Self {
        self.reserved_send_bytes = reserved_send_bytes;
        self
    }

    /// Maximum number of fragments per message, clamped to `1..=255`.
    pub fn max_fragments_clamped(&self) -> usize {
        self.max_fragments.clamp(1, MAX_FRAGMENTS_LIMIT)
    }

    /// Maximum number of connected peers, clamped to `1..=MAX_CLIENTS`.
    pub fn max_peers_clamped(&self) -> usize {
        self.max_peers.clamp(1, MAX_CLIENTS as usize)
    }

    /// Maximum number of half-open handshakes, clamped to `1..=max_peers_clamped()`.
    pub fn max_half_open_clamped(&self) -> usize {
        self.max_half_open.clamp(1, self.max_peers_clamped())
    }

    /// Maximum number of reliable datagrams in flight, clamped to `1..=32` (the peer's
    /// acknowledgement bitmap names at most 33 datagram numbers).
    pub fn send_window_clamped(&self) -> usize {
        self.send_window_datagrams.clamp(1, 32)
    }

    /// Bytes of [`TransportConfig::max_pending_bytes`] kept for unreliable frames: at most half
    /// of the budget.
    pub fn reserved_send_bytes_clamped(&self) -> usize {
        self.reserved_send_bytes
            .min(self.max_pending_bytes.max(1) / 2)
    }

    /// Maximum message payload accepted by [`gwe_net::Transport::send`], in bytes:
    /// `max_fragments * 1170` (default `32 * 1170 = 37440`). Larger messages are fragmented into
    /// datagrams of at most [`MAX_DATAGRAM_LEN`] bytes.
    pub fn max_payload(&self) -> usize {
        self.max_fragments_clamped() * MAX_FRAGMENT_PAYLOAD
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_constants_add_up() {
        assert_eq!(MAX_DATAGRAM_LEN, 1200);
        assert_eq!(PACKET_HEADER_LEN, 18);
        assert_eq!(MAX_FRAME_PAYLOAD, 1174);
        assert_eq!(MAX_FRAGMENT_PAYLOAD, 1170);
        assert_eq!(
            PACKET_HEADER_LEN + FRAME_HEADER_LEN + FRAGMENT_HEADER_EXTRA + MAX_FRAGMENT_PAYLOAD,
            MAX_DATAGRAM_LEN
        );
        assert!(MAX_FRAGMENT_PAYLOAD < MAX_FRAME_PAYLOAD);
    }

    #[test]
    fn defaults_are_sane() {
        let config = TransportConfig::default();
        assert_eq!(config.max_peers, 64);
        assert_eq!(config.max_fragments, 32);
        assert_eq!(config.max_payload(), 32 * 1170);
        assert_eq!(config.retransmit_ms, 100);
        assert_eq!(config.heartbeat_ms, 500);
        assert_eq!(config.timeout_ms, 5000);
        assert_eq!(config.rate_limit_pps, 0);
        assert_eq!(config.max_ordered_messages, 1024);
        assert_eq!(config.max_ordered_bytes, 512 * 1024);
        assert_eq!(config.max_reassembly_bytes, 512 * 1024);
        assert_eq!(config.max_pending_bytes, 256 * 1024);
        assert_eq!(config.max_half_open, 8);
        assert_eq!(config.half_open_timeout_ms, 1000);
        assert_eq!(config.connect_rate_limit_pps, 32);
        assert_eq!(config.max_half_open_clamped(), 8);
        assert_eq!(config.send_window_datagrams, 32);
        assert_eq!(config.send_window_clamped(), 32);
        assert_eq!(config.reserved_send_bytes, 32 * 1024);
        assert_eq!(config.reserved_send_bytes_clamped(), 32 * 1024);
        assert!(config.faults.is_clean());
        assert!(config.faults.duplicate_delay_ms > 0);
    }

    #[test]
    fn clamps_and_builders() {
        let mut config = TransportConfig::new()
            .with_max_peers(0)
            .with_max_fragments(100_000)
            .with_timeouts(20, 30, 40)
            .with_rate_limit_pps(7)
            .with_max_ordered_bytes(1234)
            .with_max_reassembly_bytes(4321)
            .with_max_pending_bytes(999);
        assert_eq!(config.max_peers_clamped(), 1);
        assert_eq!(config.max_half_open_clamped(), 1);
        assert_eq!(config.max_fragments_clamped(), MAX_FRAGMENTS_LIMIT);
        assert_eq!(config.max_payload(), MAX_FRAGMENTS_LIMIT * MAX_FRAGMENT_PAYLOAD);
        assert_eq!(config.retransmit_ms, 20);
        assert_eq!(config.heartbeat_ms, 30);
        assert_eq!(config.timeout_ms, 40);
        assert_eq!(config.rate_limit_pps, 7);
        assert_eq!(config.max_ordered_bytes, 1234);
        assert_eq!(config.max_reassembly_bytes, 4321);
        assert_eq!(config.max_pending_bytes, 999);
        assert_eq!(config.send_window_clamped(), 32);
        assert_eq!(config.reserved_send_bytes_clamped(), 999 / 2);
        config.send_window_datagrams = 0;
        config.reserved_send_bytes = usize::MAX;
        assert_eq!(config.send_window_clamped(), 1);
        assert_eq!(config.reserved_send_bytes_clamped(), 999 / 2);
        let mut config = config
            .with_send_window_datagrams(64)
            .with_reserved_send_bytes(25);
        assert_eq!(config.send_window_clamped(), 32);
        assert_eq!(config.reserved_send_bytes_clamped(), 25);

        config.max_peers = 4;
        config.max_half_open = 100;
        assert_eq!(config.max_half_open_clamped(), 4);
        config.max_half_open = 0;
        assert_eq!(config.max_half_open_clamped(), 1);

        let faults = LinkFaults::new()
            .with_loss(5.0)
            .with_duplicate(f32::NAN)
            .with_delay(30, 10)
            .with_seed(99);
        assert_eq!(faults.loss, 1.0);
        assert_eq!(faults.duplicate, 0.0);
        assert_eq!(faults.delay_min_ms, 30);
        assert_eq!(faults.delay_max_ms, 30);
        assert_eq!(faults.seed, 99);
        assert!(!faults.is_clean());
        assert!(LinkFaults::new().is_clean());
    }
}
