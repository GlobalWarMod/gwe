//! Transport statistics: aggregate [`TransportStats`] and per-peer [`PeerStats`].
//!
//! Accounting has a single path: every datagram is counted exactly once either in the
//! [`PeerStats`] of a live peer or in the transport-wide [`Counters`] (handshake datagrams that
//! are not associated with a connected peer, datagram-level drops before a peer is resolved, and
//! the final statistics of peers that were already removed). [`crate::UdpTransport::stats`]
//! simply adds the counters and the live peers, so nothing is ever counted twice.

/// Aggregate statistics of a [`crate::UdpTransport`].
///
/// Byte counts are the sizes of the transport datagrams (headers included), not only payloads.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TransportStats {
    /// Datagrams handed to the socket (data, handshake, keep-alive).
    pub packets_sent: u64,
    /// Valid datagrams received from peers (fresh, non-duplicate datagrams only).
    pub packets_recv: u64,
    /// Total bytes sent.
    pub bytes_sent: u64,
    /// Total bytes received.
    pub bytes_recv: u64,
    /// Datagrams sent as retransmissions (a packet containing at least one resent frame).
    pub retransmits: u64,
    /// Datagrams/messages dropped: malformed or unknown-address datagrams, duplicate and stale
    /// packets, duplicates, rate-limited packets, expired/evicted reassemblies, simulated link
    /// loss and receive errors.
    pub dropped: u64,
    /// Round-trip time estimate in milliseconds (EMA over acknowledged packets), `0.0` when no
    /// sample has been taken yet.
    pub rtt_ms_estimate: f32,
    /// Number of connected peers (server: connected clients; client: `1` when connected).
    pub peers: usize,
}

/// Statistics of one peer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PeerStats {
    /// Datagrams sent to this peer.
    pub packets_sent: u64,
    /// Valid fresh datagrams received from this peer.
    pub packets_recv: u64,
    /// Total bytes sent to this peer.
    pub bytes_sent: u64,
    /// Total bytes received from this peer.
    pub bytes_recv: u64,
    /// Datagrams sent as retransmissions to this peer.
    pub retransmits: u64,
    /// Packets/messages dropped for this peer (duplicates, stale, malformed frames, rate limit,
    /// expired or evicted reassemblies, simulated link loss).
    pub dropped: u64,
    /// Round-trip time estimate in milliseconds (EMA over acknowledged packets).
    pub rtt_ms_estimate: f32,
    /// Messages accepted by [`gwe_net::Transport::send`] for this peer.
    pub messages_sent: u64,
    /// Messages delivered for this peer (after ordering/dedup/reassembly).
    pub messages_recv: u64,
    /// Frames sent to this peer (fragments included).
    pub fragments_sent: u64,
    /// Frames received from this peer (fragments included).
    pub fragments_recv: u64,
}

/// Transport-wide counters that do not belong to a live peer: half-open handshake datagrams,
/// datagram-level drops, and the final statistics of removed peers (folded on removal).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counters {
    pub packets_sent: u64,
    pub packets_recv: u64,
    pub bytes_sent: u64,
    pub bytes_recv: u64,
    pub retransmits: u64,
    pub dropped: u64,
    pub half_open_drops: u64,
}

impl Counters {
    /// Folds the final statistics of a removed peer into the transport-wide counters.
    pub fn fold_peer(&mut self, stats: PeerStats) {
        self.packets_sent += stats.packets_sent;
        self.packets_recv += stats.packets_recv;
        self.bytes_sent += stats.bytes_sent;
        self.bytes_recv += stats.bytes_recv;
        self.retransmits += stats.retransmits;
        self.dropped += stats.dropped;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_zero() {
        let stats = TransportStats::default();
        assert_eq!(stats.packets_sent, 0);
        assert_eq!(stats.peers, 0);
        assert_eq!(stats.rtt_ms_estimate, 0.0);
        let peer = PeerStats::default();
        assert_eq!(peer.messages_recv, 0);
        assert_eq!(Counters::default().dropped, 0);
    }

    #[test]
    fn folding_a_removed_peer_adds_every_counter() {
        let mut counters = Counters::default();
        counters.fold_peer(PeerStats {
            packets_sent: 2,
            packets_recv: 3,
            bytes_sent: 40,
            bytes_recv: 60,
            retransmits: 1,
            dropped: 4,
            rtt_ms_estimate: 1.0,
            messages_sent: 5,
            messages_recv: 6,
            fragments_sent: 7,
            fragments_recv: 8,
        });
        assert_eq!(counters.packets_sent, 2);
        assert_eq!(counters.packets_recv, 3);
        assert_eq!(counters.bytes_sent, 40);
        assert_eq!(counters.bytes_recv, 60);
        assert_eq!(counters.retransmits, 1);
        assert_eq!(counters.dropped, 4);
    }
}
