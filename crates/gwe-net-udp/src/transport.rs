//! [`UdpTransport`]: [`gwe_net::Transport`] over a non-blocking UDP socket.
//!
//! * [`UdpTransport::bind`] starts a **server**: it listens on a port, answers `Connect`
//!   requests with a `ConnectAck` carrying an assigned peer id, accepts the peer (emitting
//!   `NetEvent::Connected`) only after the client proves liveness by echoing that id in a
//!   `Connect [id]` confirmation, and ignores datagrams from unknown addresses.
//! * [`UdpTransport::connect`] starts a **client**: it binds `0.0.0.0:0` (or `[::]:0`), remembers
//!   the server address, retries `Connect` every `connect_retry_ms` until a valid `ConnectAck`
//!   arrives, then retries `Connect [assigned]` until a `ConnectAck` whose `ack` field names one
//!   of those confirmation datagrams arrives (a duplicate or late preliminary `ConnectAck` with
//!   `ack == 0` never completes the handshake), and only then reports
//!   `Connected { peer: PeerId::SERVER }`. The client sees exactly one peer: [`PeerId::SERVER`].
//!
//! # Half-open server handshakes
//!
//! A `Connect` from an unknown address does not create a peer. The server records a **half-open**
//! entry (address, reserved peer id, timestamp) and replies with `ConnectAck`. Half-open entries:
//!
//! * are capped by [`TransportConfig::max_half_open`] (default 8) and share the
//!   [`TransportConfig::max_peers`] capacity with connected peers;
//! * expire after [`TransportConfig::half_open_timeout_ms`] (default 1 s) unless refreshed by a
//!   repeated `Connect` or confirmed;
//! * are created only while the global new-handshake budget
//!   [`TransportConfig::connect_rate_limit_pps`] (default 32/s) allows it.
//!
//! Internet-wide spoofed `Connect` floods therefore cannot fill the peer table or produce phantom
//! `Connected` events: an attacker that cannot receive the `ConnectAck` can never send the valid
//! `Connect [assigned]` confirmation.
//!
//! # Client state after timeout
//!
//! If the server stops answering, the client reports `Disconnected { peer: SERVER, reason:
//! "timeout" }` and removes its only peer; it does **not** reconnect automatically (`send` then
//! returns `NotConnected(SERVER)`). Establishing a new session is the session layer's job: create
//! a new [`UdpTransport::connect`] (or re-use the API from wave 21C).
//!
//! [`Transport::poll`] never blocks: it drains the socket (non-blocking receives, bounded per
//! call), processes datagrams, expires half-open entries, runs per-peer timers (retransmit,
//! handshake retry, keep-alive, timeout, reassembly TTL) and appends [`NetEvent`]s to the
//! caller's vector.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::Instant;

use gwe_net::{
    Channel, NetEvent, PeerId, Transport, TransportError, MAX_CLIENTS, REASON_LOCAL_DISCONNECT,
    REASON_PEER_DISCONNECT,
};

use crate::config::{TransportConfig, MAX_DATAGRAM_LEN};
use crate::packet::{self, DecodedPacket, PacketKind};
use crate::peer::{Handshake, PeerState, PeerTimer};
use crate::socket::{resolve_addr, DatagramSocket, RecvOutcome};
use crate::stats::{Counters, PeerStats, TransportStats};

/// Receive buffer: larger than a datagram so oversized datagrams are detected, not truncated.
const RECV_BUFFER_LEN: usize = 2048;
/// Upper bound of datagrams processed per [`Transport::poll`] call (avoids starving the caller).
const MAX_DATAGRAMS_PER_POLL: usize = 1024;
/// Upper bound of consecutive receive errors reported per [`Transport::poll`] call.
const MAX_RECV_ERRORS_PER_POLL: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Server,
    Client,
}

/// Server-side handshake entry for an address that sent `Connect` and received a `ConnectAck`,
/// but has not yet confirmed the assigned id.
struct HalfOpen {
    peer_id: PeerId,
    next_seq: u32,
    last_ms: u64,
}

/// UDP transport implementing [`gwe_net::Transport`].
pub struct UdpTransport {
    socket: DatagramSocket,
    role: Role,
    config: TransportConfig,
    started: Instant,
    pending_remote: Option<SocketAddr>,
    peers: BTreeMap<PeerId, PeerState>,
    addr_index: HashMap<SocketAddr, PeerId>,
    half_open: BTreeMap<SocketAddr, HalfOpen>,
    counters: Counters,
    queued_events: VecDeque<NetEvent>,
    local_peer: Option<PeerId>,
    max_peers: usize,
    closed: bool,
    connect_window_start_ms: u64,
    connect_window_count: u32,
}

impl UdpTransport {
    /// Binds a server socket to `addr` (for example `"0.0.0.0:27015"` or `"127.0.0.1:0"`) with the
    /// default [`TransportConfig`].
    pub fn bind(addr: &str) -> Result<Self, TransportError> {
        Self::bind_with(addr, TransportConfig::default())
    }

    /// Binds a server socket to `addr` with custom limits and timers.
    pub fn bind_with(addr: &str, config: TransportConfig) -> Result<Self, TransportError> {
        let mut server = Self::prepare_server(config);
        server.start_listening(addr)?;
        Ok(server)
    }

    /// Build a server without admitting or buffering datagrams during restore.
    pub fn prepare_server(config: TransportConfig) -> Self {
        Self {
            socket: DatagramSocket::unbound(config.faults),
            role: Role::Server,
            config,
            started: Instant::now(),
            pending_remote: None,
            peers: BTreeMap::new(),
            addr_index: HashMap::new(),
            half_open: BTreeMap::new(),
            counters: Counters::default(),
            queued_events: VecDeque::new(),
            local_peer: Some(PeerId::SERVER),
            max_peers: config.max_peers_clamped(),
            closed: false,
            connect_window_start_ms: 0,
            connect_window_count: 0,
        }
    }

    /// Publish once, only after the world and the player session agree.
    pub fn start_listening(&mut self, addr: &str) -> Result<(), TransportError> {
        if self.closed || self.socket.is_bound() || !matches!(self.role, Role::Server) {
            return Err(TransportError::Other("not an unbound server".to_owned()));
        }
        self.socket = DatagramSocket::bind(addr, self.config.faults)?;
        self.started = Instant::now();
        Ok(())
    }

    /// Binds a client socket (`0.0.0.0:0` / `[::]:0`) and starts the handshake with `peer_addr`
    /// (`"127.0.0.1:27015"`), using the default [`TransportConfig`].
    pub fn connect(peer_addr: &str) -> Result<Self, TransportError> {
        Self::connect_with(peer_addr, TransportConfig::default())
    }

    /// Binds a client socket and starts the handshake with `peer_addr` using custom limits/timers.
    pub fn connect_with(peer_addr: &str, config: TransportConfig) -> Result<Self, TransportError> {
        let mut transport = Self::prepare_client(peer_addr, config)?;
        transport.start_handshake();
        Ok(transport)
    }

    /// Validate and bind during startup, but start the network timeout and
    /// send Connect only once the owner is ready to pump incoming packets.
    pub fn prepare_client(peer_addr: &str, config: TransportConfig) -> Result<Self, TransportError> {
        let remote = resolve_addr(peer_addr)?;
        let local: SocketAddr = if remote.is_ipv4() {
            "0.0.0.0:0"
                .parse()
                .map_err(|err| TransportError::Other(format!("local bind address: {err}")))?
        } else {
            "[::]:0"
                .parse()
                .map_err(|err| TransportError::Other(format!("local bind address: {err}")))?
        };
        let socket = DatagramSocket::bind_addr(local, config.faults)?;
        Ok(Self {
            socket,
            role: Role::Client,
            config,
            started: Instant::now(),
            pending_remote: Some(remote),
            peers: BTreeMap::new(),
            addr_index: HashMap::new(),
            half_open: BTreeMap::new(),
            counters: Counters::default(),
            queued_events: VecDeque::new(),
            local_peer: None,
            max_peers: 1,
            closed: false,
            connect_window_start_ms: 0,
            connect_window_count: 0,
        })
    }

    fn start_handshake(&mut self) {
        let Some(remote) = self.pending_remote.take() else { return };
        self.started = Instant::now();
        let mut state =
            PeerState::new(PeerId::SERVER, remote, Handshake::Connecting, 0, &self.config);
        // Send the first Connect right away so the server sees the client without waiting for
        // the first timer tick.
        state.send_control(
            PacketKind::Connect,
            &[],
            &mut self.socket,
            0,
        );
        self.peers.insert(PeerId::SERVER, state);
        self.addr_index.insert(remote, PeerId::SERVER);
    }

    /// Effective configuration.
    pub fn config(&self) -> &TransportConfig {
        &self.config
    }

    /// The local peer id: [`PeerId::SERVER`] on a server, the id assigned by the server once a
    /// client received a valid `ConnectAck` (`None` while connecting).
    pub fn local_peer(&self) -> Option<PeerId> {
        self.local_peer
    }

    /// Connected peers in ascending id order (a connected client has exactly one:
    /// [`PeerId::SERVER`]). Half-open server handshakes are not listed.
    pub fn peers(&self) -> Vec<PeerId> {
        self.peers
            .values()
            .filter(|peer| peer.is_connected())
            .map(|peer| peer.peer)
            .collect()
    }

    /// Number of half-open server handshakes currently waiting for confirmation.
    pub fn half_open_len(&self) -> usize {
        self.half_open.len()
    }

    /// Remote socket address of `peer`, if known.
    pub fn peer_addr(&self, peer: PeerId) -> Option<SocketAddr> {
        self.peers.get(&peer).map(|state| state.addr)
    }

    /// Aggregate statistics: transport-wide counters (handshake datagrams not tied to a live
    /// peer, datagram-level drops, statistics of removed peers) plus every live peer. Each
    /// datagram is counted exactly once.
    pub fn stats(&self) -> TransportStats {
        let mut stats = TransportStats {
            packets_sent: self.counters.packets_sent,
            packets_recv: self.counters.packets_recv,
            bytes_sent: self.counters.bytes_sent,
            bytes_recv: self.counters.bytes_recv,
            retransmits: self.counters.retransmits,
            dropped: self.counters.dropped,
            peers: self.peers.values().filter(|peer| peer.is_connected()).count(),
            rtt_ms_estimate: 0.0,
        };
        let mut rtt_sum = 0.0f32;
        let mut rtt_count = 0u32;
        for peer in self.peers.values() {
            stats.packets_sent += peer.stats.packets_sent;
            stats.packets_recv += peer.stats.packets_recv;
            stats.bytes_sent += peer.stats.bytes_sent;
            stats.bytes_recv += peer.stats.bytes_recv;
            stats.retransmits += peer.stats.retransmits;
            stats.dropped += peer.stats.dropped;
            if let Some(rtt) = peer.rtt_ms() {
                rtt_sum += rtt;
                rtt_count += 1;
            }
        }
        stats.rtt_ms_estimate = if rtt_count > 0 {
            rtt_sum / rtt_count as f32
        } else {
            0.0
        };
        stats
    }

    /// Subset of `stats().dropped` due to the concurrent unconfirmed handshake cap.
    pub fn half_open_drops(&self) -> u64 {
        self.counters.half_open_drops
    }

    /// Statistics of one live peer, if it exists. After a peer is removed its counters are
    /// preserved in the aggregate [`TransportStats`].
    pub fn peer_stats(&self, peer: PeerId) -> Option<PeerStats> {
        self.peers.get(&peer).map(|state| state.stats)
    }

    /// Closes the transport: sends a `Disconnect` datagram to every connected peer, drops every
    /// peer and half-open entry (queuing `Disconnected { reason: "local disconnect" }` events for
    /// the next poll) and rejects further sends with [`TransportError::Closed`].
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        let now_ms = self.now_ms();
        let peers: Vec<PeerId> = self.peers.keys().copied().collect();
        for peer in peers {
            self.close_peer(peer, now_ms);
        }
        self.half_open.clear();
        self.closed = true;
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn fold_peer_stats(&mut self, stats: PeerStats) {
        self.counters.fold_peer(stats);
    }

    fn close_peer(&mut self, peer: PeerId, now_ms: u64) {
        if let Some(mut state) = self.peers.remove(&peer) {
            if self.addr_index.get(&state.addr) == Some(&peer) {
                self.addr_index.remove(&state.addr);
            }
            state.send_control(PacketKind::Disconnect, &[], &mut self.socket, now_ms);
            self.fold_peer_stats(state.stats);
            self.queued_events.push_back(NetEvent::Disconnected {
                peer,
                reason: REASON_LOCAL_DISCONNECT.to_owned(),
            });
        }
    }

    fn drop_peer(&mut self, peer: PeerId, reason: &str, events: &mut Vec<NetEvent>) {
        if let Some(state) = self.peers.remove(&peer) {
            if self.addr_index.get(&state.addr) == Some(&peer) {
                self.addr_index.remove(&state.addr);
            }
            self.fold_peer_stats(state.stats);
            events.push(NetEvent::Disconnected {
                peer,
                reason: reason.to_owned(),
            });
        }
    }

    fn allocate_peer_id(&self) -> Option<PeerId> {
        for raw in 1..=self.max_peers as u16 {
            let peer = PeerId::new(raw);
            if !self.peers.contains_key(&peer)
                && !self.half_open.values().any(|entry| entry.peer_id == peer)
            {
                return Some(peer);
            }
        }
        None
    }

    /// Global rate limit of new server handshakes (`connect_rate_limit_pps`, `0` = disabled).
    fn allow_new_handshake(&mut self, now_ms: u64) -> bool {
        let limit = self.config.connect_rate_limit_pps;
        if limit == 0 {
            return true;
        }
        if now_ms.saturating_sub(self.connect_window_start_ms) >= 1_000 {
            self.connect_window_start_ms = now_ms;
            self.connect_window_count = 0;
        }
        if self.connect_window_count >= limit {
            return false;
        }
        self.connect_window_count += 1;
        true
    }

    /// Sends (or re-sends) the `ConnectAck` for a half-open entry; counts it in the transport
    /// counters with one accounting path.
    fn send_half_open_ack(&mut self, addr: SocketAddr, now_ms: u64) {
        let Some((peer_id, seq)) = self.half_open.get_mut(&addr).map(|entry| {
            let seq = entry.next_seq;
            entry.next_seq = entry.next_seq.wrapping_add(1);
            entry.last_ms = now_ms;
            (entry.peer_id, seq)
        }) else {
            return;
        };
        let extra = peer_id.raw().to_le_bytes();
        let bytes = packet::encode_control(PacketKind::ConnectAck, seq, 0, 0, &extra);
        let len = bytes.len();
        let delivered = self.socket.send(addr, bytes, now_ms);
        self.counters.packets_sent += 1;
        self.counters.bytes_sent += len as u64;
        if !delivered {
            self.counters.dropped += 1;
        }
    }

    /// Handles a bare `Connect` from an unknown address: rate limit, half-open cap and total
    /// capacity are checked before a slot is reserved.
    fn handle_new_connect(&mut self, addr: SocketAddr, now_ms: u64) {
        let total = self.peers.len() + self.half_open.len();
        if total >= self.max_peers {
            self.counters.dropped += 1;
            return;
        }
        if self.half_open.len() >= self.config.max_half_open_clamped() {
            self.counters.dropped += 1;
            self.counters.half_open_drops += 1;
            return;
        }
        if !self.allow_new_handshake(now_ms) {
            self.counters.dropped += 1;
            return;
        }
        let Some(peer_id) = self.allocate_peer_id() else {
            self.counters.dropped += 1;
            return;
        };
        self.half_open.insert(
            addr,
            HalfOpen {
                peer_id,
                next_seq: 0,
                last_ms: now_ms,
            },
        );
        self.send_half_open_ack(addr, now_ms);
    }

    /// Promotes a confirmed half-open entry to a connected peer: creates the peer state, carries
    /// the half-open sequence counter over, acknowledges the confirmation with a fresh
    /// `ConnectAck` and emits `Connected`.
    fn promote_half_open(
        &mut self,
        addr: SocketAddr,
        packet: &DecodedPacket<'_>,
        datagram_len: usize,
        now_ms: u64,
        events: &mut Vec<NetEvent>,
    ) {
        let Some(entry) = self.half_open.remove(&addr) else {
            return;
        };
        let mut state = PeerState::new(
            entry.peer_id,
            addr,
            Handshake::Done,
            now_ms,
            &self.config,
        );
        state.next_packet_seq = entry.next_seq;
        if state.observe_seq(packet.header.seq) {
            state.stats.packets_recv += 1;
            state.stats.bytes_recv += datagram_len as u64;
            state.apply_ack(packet.header.ack, packet.header.ack_bits, now_ms);
        }
        let extra = entry.peer_id.raw().to_le_bytes();
        state.send_control(
            PacketKind::ConnectAck,
            &extra,
            &mut self.socket,
            now_ms,
        );
        self.addr_index.insert(addr, entry.peer_id);
        self.peers.insert(entry.peer_id, state);
        events.push(NetEvent::Connected {
            peer: entry.peer_id,
        });
    }

    /// Drops half-open entries that were not confirmed or refreshed within
    /// `half_open_timeout_ms`. No events are emitted (the client never became connected).
    fn expire_half_open(&mut self, now_ms: u64) {
        let timeout = self.config.half_open_timeout_ms;
        self.half_open
            .retain(|_, entry| now_ms.saturating_sub(entry.last_ms) <= timeout);
    }

    fn handle_datagram(
        &mut self,
        datagram: &[u8],
        addr: SocketAddr,
        now_ms: u64,
        events: &mut Vec<NetEvent>,
    ) {
        let packet = match packet::decode(datagram) {
            Ok(packet) => packet,
            Err(_) => {
                self.counters.dropped += 1;
                return;
            }
        };
        match self.role {
            Role::Server => self.handle_server_datagram(&packet, datagram.len(), addr, now_ms, events),
            Role::Client => self.handle_client_datagram(&packet, datagram.len(), addr, now_ms, events),
        }
    }

    fn handle_server_datagram(
        &mut self,
        packet: &DecodedPacket<'_>,
        datagram_len: usize,
        addr: SocketAddr,
        now_ms: u64,
        events: &mut Vec<NetEvent>,
    ) {
        let kind = packet.header.kind;
        if let Some(peer_id) = self.addr_index.get(&addr).copied() {
            if !self.peers.contains_key(&peer_id) {
                self.addr_index.remove(&addr);
                self.counters.dropped += 1;
                return;
            }
            let mut disconnect_reason: Option<&'static str> = None;
            let mut delivered: Vec<(Channel, Vec<u8>)> = Vec::new();
            {
                let Some(state) = self.peers.get_mut(&peer_id) else {
                    return;
                };
                if !state.allow_incoming(now_ms, self.config.rate_limit_pps) {
                    state.stats.dropped += 1;
                    return;
                }
                if kind == PacketKind::Connect {
                    // Repeated handshake from an already promoted peer: the client either never
                    // got its ConnectAck or is confirming due to a lost confirm-ack. The tail
                    // must be empty or carry the peer's own id.
                    let valid = match packet.extra.len() {
                        0 => true,
                        2 => {
                            u16::from_le_bytes([packet.extra[0], packet.extra[1]])
                                == peer_id.raw()
                        }
                        _ => false,
                    };
                    if !valid {
                        state.stats.dropped += 1;
                        return;
                    }
                    let fresh = state.observe_seq(packet.header.seq);
                    if !fresh {
                        state.stats.dropped += 1;
                        return;
                    }
                    state.last_recv_ms = now_ms;
                    state.stats.packets_recv += 1;
                    state.stats.bytes_recv += datagram_len as u64;
                    state.apply_ack(packet.header.ack, packet.header.ack_bits, now_ms);
                    let extra = peer_id.raw().to_le_bytes();
                    state.send_control(
                        PacketKind::ConnectAck,
                        &extra,
                        &mut self.socket,
                        now_ms,
                    );
                    return;
                }
                if state.needs_intermediate_ack(packet.header.seq) {
                    // Plan 66 T3: acknowledge what was received before this datagram pushes a
                    // received-but-unreported number out of the 33-number ack window.
                    state.send_control(PacketKind::KeepAlive, &[], &mut self.socket, now_ms);
                }
                let fresh = state.observe_seq(packet.header.seq);
                if !fresh {
                    // Duplicate/replayed datagram: it does not refresh liveness or counters,
                    // but the acknowledgement fields it carries are still valid, and a
                    // duplicated Data datagram means our previous acknowledgement may have
                    // been lost, so acknowledge again (covers same-`seq` retransmissions).
                    state.apply_ack(packet.header.ack, packet.header.ack_bits, now_ms);
                    if kind == PacketKind::Data {
                        state.mark_ack_due();
                    }
                    state.stats.dropped += 1;
                    return;
                }
                state.last_recv_ms = now_ms;
                state.stats.packets_recv += 1;
                state.stats.bytes_recv += datagram_len as u64;
                state.apply_ack(packet.header.ack, packet.header.ack_bits, now_ms);
                match kind {
                    PacketKind::Disconnect => {
                        disconnect_reason = Some(REASON_PEER_DISCONNECT);
                    }
                    PacketKind::Data => {
                        state.mark_ack_due();
                        if let Err(reason) =
                            state.handle_frames(&packet.frames, &self.config, now_ms, &mut delivered)
                        {
                            disconnect_reason = Some(reason);
                        }
                    }
                    _ => {}
                }
            }
            // Messages delivered in the same datagram before an overflow/retransmit error are
            // still reported (they were already counted in `messages_recv`), then the peer is
            // disconnected.
            for (channel, payload) in delivered {
                events.push(NetEvent::Data {
                    peer: peer_id,
                    channel,
                    payload,
                });
            }
            if let Some(reason) = disconnect_reason {
                self.drop_peer(peer_id, reason, events);
            }
            return;
        }
        if let Some(assigned) = self.half_open.get(&addr).map(|entry| entry.peer_id) {
            match kind {
                PacketKind::Connect => match packet.extra.len() {
                    0 => {
                        // Repeated Connect request (the ConnectAck may have been lost).
                        self.send_half_open_ack(addr, now_ms);
                    }
                    2 => {
                        let raw = u16::from_le_bytes([packet.extra[0], packet.extra[1]]);
                        if raw == assigned.raw() {
                            self.promote_half_open(addr, packet, datagram_len, now_ms, events);
                        } else {
                            self.counters.dropped += 1;
                        }
                    }
                    _ => self.counters.dropped += 1,
                },
                _ => self.counters.dropped += 1,
            }
            return;
        }
        // Unknown address: only a bare `Connect` request may open a half-open entry.
        if kind == PacketKind::Connect && packet.extra.is_empty() {
            self.handle_new_connect(addr, now_ms);
        } else {
            self.counters.dropped += 1;
        }
    }

    fn handle_client_datagram(
        &mut self,
        packet: &DecodedPacket<'_>,
        datagram_len: usize,
        addr: SocketAddr,
        now_ms: u64,
        events: &mut Vec<NetEvent>,
    ) {
        let kind = packet.header.kind;
        let Some(server_addr) = self.peers.get(&PeerId::SERVER).map(|state| state.addr) else {
            self.counters.dropped += 1;
            return;
        };
        if server_addr != addr {
            self.counters.dropped += 1;
            return;
        }
        let mut connected_now = false;
        let mut disconnect_reason: Option<&'static str> = None;
        let mut delivered: Vec<(Channel, Vec<u8>)> = Vec::new();
        {
            let Some(state) = self.peers.get_mut(&PeerId::SERVER) else {
                return;
            };
            if !state.allow_incoming(now_ms, self.config.rate_limit_pps) {
                state.stats.dropped += 1;
                return;
            }
            if kind == PacketKind::ConnectAck {
                let assigned = match parse_connect_ack(packet.extra) {
                    Some(assigned) => assigned,
                    None => {
                        state.stats.dropped += 1;
                        return;
                    }
                };
                let assigned_peer = PeerId::new(assigned);
                match state.handshake {
                    Handshake::Connecting => {
                        self.local_peer = Some(assigned_peer);
                        state.handshake = Handshake::Confirming(assigned);
                        // The next datagrams are `Connect [assigned]` confirmations; a confirming
                        // `ConnectAck` must acknowledge one of them (plan 66 T2).
                        state.begin_confirm();
                        // Prove liveness immediately; retries follow every `connect_retry_ms`.
                        state.send_control(
                            PacketKind::Connect,
                            &assigned.to_le_bytes(),
                            &mut self.socket,
                            now_ms,
                        );
                    }
                    Handshake::Confirming(expected) => {
                        if expected != assigned {
                            state.stats.dropped += 1;
                            return;
                        }
                        // Only a `ConnectAck` that names one of our `Connect [assigned]`
                        // datagrams proves the server promoted us. A duplicate or late
                        // preliminary `ConnectAck` (its `ack` is 0) is ignored: the client
                        // keeps retrying `Connect [assigned]` until the server confirms.
                        if state.ack_confirms_connect(packet.header.ack) {
                            state.handshake = Handshake::Done;
                            connected_now = true;
                        }
                    }
                    Handshake::Done => {
                        // Late/duplicate ConnectAck after the handshake completed: the assigned
                        // id must match and nothing is emitted.
                        if self.local_peer != Some(assigned_peer) {
                            state.stats.dropped += 1;
                            return;
                        }
                    }
                }
                if state.observe_seq(packet.header.seq) {
                    state.last_recv_ms = now_ms;
                    state.stats.packets_recv += 1;
                    state.stats.bytes_recv += datagram_len as u64;
                }
                state.apply_ack(packet.header.ack, packet.header.ack_bits, now_ms);
                // Control packets are never acknowledged.
            } else {
                if state.handshake != Handshake::Done {
                    // Data/KeepAlive/Connect/Disconnect before the handshake completed: ignore.
                    state.stats.dropped += 1;
                    return;
                }
                if state.needs_intermediate_ack(packet.header.seq) {
                    // Plan 66 T3: acknowledge what was received before this datagram pushes a
                    // received-but-unreported number out of the 33-number ack window.
                    state.send_control(PacketKind::KeepAlive, &[], &mut self.socket, now_ms);
                }
                let fresh = state.observe_seq(packet.header.seq);
                if !fresh {
                    // Duplicate/replayed datagram: no liveness refresh and no counters, but
                    // its acknowledgement fields are still valid and a duplicated Data
                    // datagram is re-acknowledged (a retransmission may reuse its `seq`).
                    state.apply_ack(packet.header.ack, packet.header.ack_bits, now_ms);
                    if kind == PacketKind::Data {
                        state.mark_ack_due();
                    }
                    state.stats.dropped += 1;
                    return;
                }
                state.last_recv_ms = now_ms;
                state.stats.packets_recv += 1;
                state.stats.bytes_recv += datagram_len as u64;
                state.apply_ack(packet.header.ack, packet.header.ack_bits, now_ms);
                match kind {
                    PacketKind::Disconnect => {
                        disconnect_reason = Some(REASON_PEER_DISCONNECT);
                    }
                    PacketKind::Data => {
                        state.mark_ack_due();
                        if let Err(reason) =
                            state.handle_frames(&packet.frames, &self.config, now_ms, &mut delivered)
                        {
                            disconnect_reason = Some(reason);
                        }
                    }
                    _ => {}
                }
            }
        }
        if connected_now {
            events.push(NetEvent::Connected {
                peer: PeerId::SERVER,
            });
        }
        for (channel, payload) in delivered {
            events.push(NetEvent::Data {
                peer: PeerId::SERVER,
                channel,
                payload,
            });
        }
        if let Some(reason) = disconnect_reason {
            self.drop_peer(PeerId::SERVER, reason, events);
        }
    }

    fn run_timers(&mut self, now_ms: u64, events: &mut Vec<NetEvent>) {
        let peer_ids: Vec<PeerId> = self.peers.keys().copied().collect();
        let mut disconnects: Vec<(PeerId, &'static str)> = Vec::new();
        for peer_id in peer_ids {
            let Self {
                peers,
                socket,
                config,
                ..
            } = self;
            let Some(state) = peers.get_mut(&peer_id) else {
                continue;
            };
            if let Err(reason) = state.expire_reassemblies(now_ms) {
                // A reliable fragment assembly timed out: its confirmed fragments can no longer
                // be completed (plan 66 T4), so report an explicit channel error.
                disconnects.push((peer_id, reason));
                continue;
            }
            if let PeerTimer::Disconnect(reason) = state.poll_timers(socket, config, now_ms) {
                disconnects.push((peer_id, reason));
            }
        }
        for (peer_id, reason) in disconnects {
            self.drop_peer(peer_id, reason, events);
        }
    }
}

/// Parses the tail of a `ConnectAck`: exactly two bytes holding a client peer id
/// (`1..=MAX_CLIENTS`).
fn parse_connect_ack(extra: &[u8]) -> Option<u16> {
    if extra.len() != 2 {
        return None;
    }
    let raw = u16::from_le_bytes([extra[0], extra[1]]);
    if (1..=MAX_CLIENTS).contains(&raw) {
        Some(raw)
    } else {
        None
    }
}

impl Transport for UdpTransport {
    fn local_addr(&self) -> Option<String> {
        self.socket.is_bound().then(|| self.socket.local_addr().to_string())
    }

    fn max_payload(&self) -> usize {
        self.config.max_payload()
    }

    fn send(&mut self, peer: PeerId, channel: Channel, payload: &[u8]) -> Result<(), TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        let max = self.config.max_payload();
        if payload.len() > max {
            return Err(TransportError::PayloadTooLarge {
                len: payload.len(),
                max,
            });
        }
        if self.role == Role::Client && peer != PeerId::SERVER {
            return Err(TransportError::NotConnected(peer));
        }
        let now_ms = self.now_ms();
        let Self {
            peers,
            socket,
            config,
            ..
        } = self;
        let Some(state) = peers.get_mut(&peer) else {
            return Err(TransportError::NotConnected(peer));
        };
        if !state.is_connected() {
            return Err(TransportError::NotConnected(peer));
        }
        state.queue_send(channel, payload, config, socket, now_ms)
    }

    fn poll(&mut self, events: &mut Vec<NetEvent>) {
        while let Some(event) = self.queued_events.pop_front() {
            events.push(event);
        }
        if self.closed {
            return;
        }
        self.start_handshake();
        let now_ms = self.now_ms();
        self.expire_half_open(now_ms);
        self.socket.flush_delayed(now_ms);
        let mut buf = [0u8; RECV_BUFFER_LEN];
        let mut errors = 0usize;
        for _ in 0..MAX_DATAGRAMS_PER_POLL {
            match self.socket.recv(&mut buf) {
                RecvOutcome::Datagram { len, from } => {
                    if len == 0 || len > MAX_DATAGRAM_LEN {
                        self.counters.dropped += 1;
                        continue;
                    }
                    self.handle_datagram(&buf[..len], from, now_ms, events);
                }
                RecvOutcome::Pending => break,
                RecvOutcome::Error { .. } => {
                    // Transient receive error (for example ICMP port-unreachable on Windows):
                    // count it and keep draining, bounded per poll so a broken socket cannot
                    // spin forever.
                    self.counters.dropped += 1;
                    errors += 1;
                    if errors >= MAX_RECV_ERRORS_PER_POLL {
                        break;
                    }
                }
            }
        }
        self.run_timers(now_ms, events);
    }

    fn disconnect(&mut self, peer: PeerId) {
        if self.closed {
            return;
        }
        let now_ms = self.now_ms();
        self.close_peer(peer, now_ms);
    }
}
