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
/// Default lifetime of an incomplete reassembly, in milliseconds.
pub const DEFAULT_REASSEMBLY_TTL_MS: u64 = 5_000;
/// Default base retransmit interval, in milliseconds.
pub const DEFAULT_RETRANSMIT_MS: u64 = 100;
/// Default maximum number of retransmission attempts of one frame before the peer is dropped.
pub const DEFAULT_MAX_RETRANSMITS: u32 = 32;
/// Default keep-alive interval, in milliseconds.
pub const DEFAULT_HEARTBEAT_MS: u64 = 500;
/// Default peer timeout (no datagrams received), in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// Default connect handshake retry interval, in milliseconds.
pub const DEFAULT_CONNECT_RETRY_MS: u64 = 100;
/// Default limit of messages buffered out of order on a `ReliableOrdered` channel.
pub const DEFAULT_MAX_ORDERED_MESSAGES: usize = 1024;
/// Default receive rate limit per peer, packets per second (`0` disables the limit).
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
/// keep-alive, 5 s peer timeout, up to 64 connected clients, up to 37 440-byte messages.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TransportConfig {
    /// Maximum number of connected peers on a server (`1..=MAX_CLIENTS`, default 64).
    pub max_peers: usize,
    /// Maximum number of fragments per message (`1..=255`, default 32); a message is at most
    /// `max_fragments * 1170` bytes.
    pub max_fragments: usize,
    /// Maximum number of concurrent fragment reassemblies per peer (default 16).
    pub max_reassemblies: usize,
    /// Lifetime of an incomplete reassembly, in milliseconds (default 5000).
    pub reassembly_ttl_ms: u64,
    /// Base retransmit interval of unacknowledged reliable frames, in milliseconds (default 100).
    /// The effective interval is `max(retransmit_ms, 2 * rtt_ms_estimate)`.
    pub retransmit_ms: u64,
    /// Maximum retransmission attempts of one frame before the peer is disconnected (default 32).
    pub max_retransmits: u32,
    /// Keep-alive interval, in milliseconds (default 500).
    pub heartbeat_ms: u64,
    /// Peer timeout: no datagrams received for this long → `Disconnected { reason: "timeout" }`
    /// (default 5000).
    pub timeout_ms: u64,
    /// Connect handshake retry interval of a client, in milliseconds (default 100).
    pub connect_retry_ms: u64,
    /// Limit of messages buffered out of order on a `ReliableOrdered` channel (default 1024).
    pub max_ordered_messages: usize,
    /// Per-peer receive rate limit, packets per second (`0` = disabled, default 0).
    pub rate_limit_pps: u32,
    /// Simulated outgoing link faults (default: clean link).
    pub faults: LinkFaults,
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            max_peers: DEFAULT_MAX_PEERS,
            max_fragments: DEFAULT_MAX_FRAGMENTS,
            max_reassemblies: DEFAULT_MAX_REASSEMBLIES,
            reassembly_ttl_ms: DEFAULT_REASSEMBLY_TTL_MS,
            retransmit_ms: DEFAULT_RETRANSMIT_MS,
            max_retransmits: DEFAULT_MAX_RETRANSMITS,
            heartbeat_ms: DEFAULT_HEARTBEAT_MS,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            connect_retry_ms: DEFAULT_CONNECT_RETRY_MS,
            max_ordered_messages: DEFAULT_MAX_ORDERED_MESSAGES,
            rate_limit_pps: DEFAULT_RATE_LIMIT_PPS,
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

    /// Sets the per-peer receive rate limit, packets per second (`0` disables it).
    pub fn with_rate_limit_pps(mut self, rate_limit_pps: u32) -> Self {
        self.rate_limit_pps = rate_limit_pps;
        self
    }

    /// Sets the maximum number of retransmission attempts of one frame.
    pub fn with_max_retransmits(mut self, max_retransmits: u32) -> Self {
        self.max_retransmits = max_retransmits;
        self
    }

    /// Sets the simulated outgoing link faults.
    pub fn with_faults(mut self, faults: LinkFaults) -> Self {
        self.faults = faults;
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
        assert!(config.faults.is_clean());
        assert!(config.faults.duplicate_delay_ms > 0);
    }

    #[test]
    fn clamps_and_builders() {
        let config = TransportConfig::new()
            .with_max_peers(0)
            .with_max_fragments(100_000)
            .with_timeouts(20, 30, 40)
            .with_rate_limit_pps(7);
        assert_eq!(config.max_peers_clamped(), 1);
        assert_eq!(config.max_fragments_clamped(), MAX_FRAGMENTS_LIMIT);
        assert_eq!(config.max_payload(), MAX_FRAGMENTS_LIMIT * MAX_FRAGMENT_PAYLOAD);
        assert_eq!(config.retransmit_ms, 20);
        assert_eq!(config.heartbeat_ms, 30);
        assert_eq!(config.timeout_ms, 40);
        assert_eq!(config.rate_limit_pps, 7);
        assert_eq!(config.max_peers_clamped(), 1);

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
