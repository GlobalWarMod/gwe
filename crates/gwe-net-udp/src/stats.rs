//! Transport statistics: aggregate [`TransportStats`] and per-peer [`PeerStats`].

/// Aggregate statistics of a [`crate::UdpTransport`].
///
/// Byte counts are the sizes of the transport datagrams (headers included), not only payloads.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TransportStats {
    /// Datagrams handed to the socket (data, handshake, keep-alive).
    pub packets_sent: u64,
    /// Valid datagrams received from peers.
    pub packets_recv: u64,
    /// Total bytes sent.
    pub bytes_sent: u64,
    /// Total bytes received.
    pub bytes_recv: u64,
    /// Datagrams sent as retransmissions (a packet containing at least one resent frame).
    pub retransmits: u64,
    /// Datagrams/messages dropped: malformed or unknown-address datagrams, duplicate and stale
    /// packets, duplicates, rate-limited packets, expired reassemblies, simulated link loss.
    pub dropped: u64,
    /// Round-trip time estimate in milliseconds (EMA over acknowledged packets), `0.0` when no
    /// sample has been taken yet.
    pub rtt_ms_estimate: f32,
    /// Number of connected peers (server: connected clients; client: `1` when connected).
    pub peers: usize,
}

/// Statistics of one connected peer.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PeerStats {
    /// Datagrams sent to this peer.
    pub packets_sent: u64,
    /// Valid datagrams received from this peer.
    pub packets_recv: u64,
    /// Total bytes sent to this peer.
    pub bytes_sent: u64,
    /// Total bytes received from this peer.
    pub bytes_recv: u64,
    /// Datagrams sent as retransmissions to this peer.
    pub retransmits: u64,
    /// Packets/messages dropped for this peer (duplicates, stale, malformed frames, rate limit,
    /// expired reassemblies).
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

/// Internal counters that do not belong to a single peer (handshake/control packets, globally
/// dropped datagrams).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Counters {
    pub control_packets_sent: u64,
    pub control_bytes_sent: u64,
    pub dropped: u64,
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
}
