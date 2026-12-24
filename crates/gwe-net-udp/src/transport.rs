//! [`UdpTransport`]: [`gwe_net::Transport`] over a non-blocking UDP socket.
//!
//! * [`UdpTransport::bind`] starts a **server**: it listens on a port, assigns peer ids
//!   `1..=max_peers` to incoming `Connect` datagrams (`NetEvent::Connected` on the server, a
//!   `ConnectAck` carrying the assigned id to the client) and ignores datagrams from unknown
//!   addresses that are not a `Connect`.
//! * [`UdpTransport::connect`] starts a **client**: it binds `0.0.0.0:0` (or `[::]:0`), remembers
//!   the server address, retries `Connect` every `connect_retry_ms` and reports
//!   `Connected { peer: PeerId::SERVER }` once the server answers. The client sees exactly one
//!   peer: [`PeerId::SERVER`].
//!
//! [`Transport::poll`] never blocks: it drains the socket (non-blocking `recv_from`), processes
//! datagrams, runs per-peer timers (retransmit, keep-alive, timeout, reassembly TTL) and appends
//! [`NetEvent`]s to the caller's vector.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::Instant;

use gwe_net::{
    Channel, NetEvent, PeerId, Transport, TransportError, REASON_LOCAL_DISCONNECT,
    REASON_PEER_DISCONNECT,
};

use crate::config::{TransportConfig, MAX_DATAGRAM_LEN};
use crate::packet::{self, PacketKind};
use crate::peer::{PeerState, PeerTimer};
use crate::socket::{resolve_addr, DatagramSocket};
use crate::stats::{Counters, PeerStats, TransportStats};

/// Receive buffer: larger than a datagram so oversized datagrams are detected, not truncated.
const RECV_BUFFER_LEN: usize = 2048;
/// Upper bound of datagrams processed per [`Transport::poll`] call (avoids starving the caller).
const MAX_DATAGRAMS_PER_POLL: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Role {
    Server,
    Client,
}

/// UDP transport implementing [`gwe_net::Transport`].
pub struct UdpTransport {
    socket: DatagramSocket,
    role: Role,
    config: TransportConfig,
    started: Instant,
    peers: BTreeMap<PeerId, PeerState>,
    addr_index: HashMap<SocketAddr, PeerId>,
    counters: Counters,
    queued_events: VecDeque<NetEvent>,
    local_peer: Option<PeerId>,
    max_peers: usize,
    closed: bool,
}

impl UdpTransport {
    /// Binds a server socket to `addr` (for example `"0.0.0.0:27015"` or `"127.0.0.1:0"`) with the
    /// default [`TransportConfig`].
    pub fn bind(addr: &str) -> Result<Self, TransportError> {
        Self::bind_with(addr, TransportConfig::default())
    }

    /// Binds a server socket to `addr` with custom limits and timers.
    pub fn bind_with(addr: &str, config: TransportConfig) -> Result<Self, TransportError> {
        let socket = DatagramSocket::bind(addr, config.faults)?;
        Ok(Self {
            socket,
            role: Role::Server,
            config,
            started: Instant::now(),
            peers: BTreeMap::new(),
            addr_index: HashMap::new(),
            counters: Counters::default(),
            queued_events: VecDeque::new(),
            local_peer: Some(PeerId::SERVER),
            max_peers: config.max_peers_clamped(),
            closed: false,
        })
    }

    /// Binds a client socket (`0.0.0.0:0` / `[::]:0`) and starts the handshake with `peer_addr`
    /// (`"127.0.0.1:27015"`), using the default [`TransportConfig`].
    pub fn connect(peer_addr: &str) -> Result<Self, TransportError> {
        Self::connect_with(peer_addr, TransportConfig::default())
    }

    /// Binds a client socket and starts the handshake with `peer_addr` using custom limits/timers.
    pub fn connect_with(peer_addr: &str, config: TransportConfig) -> Result<Self, TransportError> {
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
        let mut transport = Self {
            socket,
            role: Role::Client,
            config,
            started: Instant::now(),
            peers: BTreeMap::new(),
            addr_index: HashMap::new(),
            counters: Counters::default(),
            queued_events: VecDeque::new(),
            local_peer: None,
            max_peers: 1,
            closed: false,
        };
        let mut state = PeerState::new(PeerId::SERVER, remote, false, 0, &transport.config);
        // Send the first Connect right away so the server sees the client without waiting for
        // the first timer tick.
        state.send_control(
            PacketKind::Connect,
            &[],
            &mut transport.socket,
            &mut transport.counters,
            0,
        );
        transport.peers.insert(PeerId::SERVER, state);
        transport.addr_index.insert(remote, PeerId::SERVER);
        Ok(transport)
    }

    /// Effective configuration.
    pub fn config(&self) -> &TransportConfig {
        &self.config
    }

    /// The local peer id: [`PeerId::SERVER`] on a server, the id assigned by the server once a
    /// client completed the handshake (`None` while connecting).
    pub fn local_peer(&self) -> Option<PeerId> {
        self.local_peer
    }

    /// Connected peers in ascending id order (a connected client has exactly one:
    /// [`PeerId::SERVER`]).
    pub fn peers(&self) -> Vec<PeerId> {
        self.peers
            .values()
            .filter(|peer| peer.connected)
            .map(|peer| peer.peer)
            .collect()
    }

    /// Remote socket address of `peer`, if known.
    pub fn peer_addr(&self, peer: PeerId) -> Option<SocketAddr> {
        self.peers.get(&peer).map(|state| state.addr)
    }

    /// Aggregate statistics (sum of per-peer counters plus handshake/control packets).
    pub fn stats(&self) -> TransportStats {
        let mut stats = TransportStats {
            packets_sent: self.counters.control_packets_sent,
            bytes_sent: self.counters.control_bytes_sent,
            dropped: self.counters.dropped,
            peers: self.peers.values().filter(|peer| peer.connected).count(),
            ..TransportStats::default()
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

    /// Statistics of one peer, if it exists.
    pub fn peer_stats(&self, peer: PeerId) -> Option<PeerStats> {
        self.peers.get(&peer).map(|state| state.stats)
    }

    /// Closes the transport: sends a `Disconnect` datagram to every peer, drops every peer
    /// (queuing `Disconnected { reason: "local disconnect" }` events for the next poll) and
    /// rejects further sends with [`TransportError::Closed`].
    pub fn close(&mut self) {
        if self.closed {
            return;
        }
        let now_ms = self.now_ms();
        let peers: Vec<PeerId> = self.peers.keys().copied().collect();
        for peer in peers {
            self.close_peer(peer, now_ms);
        }
        self.closed = true;
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn close_peer(&mut self, peer: PeerId, now_ms: u64) {
        if let Some(mut state) = self.peers.remove(&peer) {
            if self.addr_index.get(&state.addr) == Some(&peer) {
                self.addr_index.remove(&state.addr);
            }
            state.send_control(
                PacketKind::Disconnect,
                &[],
                &mut self.socket,
                &mut self.counters,
                now_ms,
            );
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
            events.push(NetEvent::Disconnected {
                peer,
                reason: reason.to_owned(),
            });
        }
    }

    fn allocate_peer_id(&self) -> Option<PeerId> {
        for raw in 1..=self.max_peers as u16 {
            let peer = PeerId::new(raw);
            if !self.peers.contains_key(&peer) {
                return Some(peer);
            }
        }
        None
    }

    fn handle_connect(&mut self, addr: SocketAddr, now_ms: u64, events: &mut Vec<NetEvent>) {
        if self.peers.len() >= self.max_peers {
            self.counters.dropped += 1;
            return;
        }
        let Some(peer_id) = self.allocate_peer_id() else {
            self.counters.dropped += 1;
            return;
        };
        let mut state = PeerState::new(peer_id, addr, true, now_ms, &self.config);
        let extra = peer_id.raw().to_le_bytes();
        state.send_control(
            PacketKind::ConnectAck,
            &extra,
            &mut self.socket,
            &mut self.counters,
            now_ms,
        );
        self.addr_index.insert(addr, peer_id);
        self.peers.insert(peer_id, state);
        events.push(NetEvent::Connected { peer: peer_id });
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
        let kind = packet.header.kind;
        let peer_id = match self.role {
            Role::Server => match self.addr_index.get(&addr).copied() {
                Some(peer_id) => peer_id,
                None => {
                    if kind == PacketKind::Connect {
                        self.handle_connect(addr, now_ms, events);
                    } else {
                        self.counters.dropped += 1;
                    }
                    return;
                }
            },
            Role::Client => match self.peers.get(&PeerId::SERVER) {
                Some(state) if state.addr == addr => PeerId::SERVER,
                _ => {
                    self.counters.dropped += 1;
                    return;
                }
            },
        };
        if !self.peers.contains_key(&peer_id) {
            self.counters.dropped += 1;
            return;
        }
        let role = self.role;
        let mut disconnect_reason: Option<&'static str> = None;
        let mut connected_now = false;
        let mut delivered: Vec<(Channel, Vec<u8>)> = Vec::new();
        {
            let Some(state) = self.peers.get_mut(&peer_id) else {
                return;
            };
            if !state.allow_incoming(now_ms, self.config.rate_limit_pps) {
                state.stats.dropped += 1;
                self.counters.dropped += 1;
                return;
            }
            if role == Role::Server && kind == PacketKind::Connect {
                // Repeated handshake (the ConnectAck may have been lost): answer again.
                let extra = peer_id.raw().to_le_bytes();
                state.send_control(
                    PacketKind::ConnectAck,
                    &extra,
                    &mut self.socket,
                    &mut self.counters,
                    now_ms,
                );
                return;
            }
            if role == Role::Client && !state.connected {
                match kind {
                    PacketKind::ConnectAck => {
                        if packet.extra.len() < 2 {
                            state.stats.dropped += 1;
                            self.counters.dropped += 1;
                            return;
                        }
                        let assigned = u16::from_le_bytes([packet.extra[0], packet.extra[1]]);
                        self.local_peer = Some(PeerId::new(assigned));
                        state.connected = true;
                        connected_now = true;
                    }
                    PacketKind::Data | PacketKind::KeepAlive => {
                        state.connected = true;
                        connected_now = true;
                    }
                    _ => {
                        state.stats.dropped += 1;
                        self.counters.dropped += 1;
                        return;
                    }
                }
            }
            let is_new = state.observe_seq(packet.header.seq);
            state.last_recv_ms = now_ms;
            state.stats.packets_recv += 1;
            state.stats.bytes_recv += datagram.len() as u64;
            if !is_new {
                // Duplicate or stale datagram: frames were already processed.
                state.stats.dropped += 1;
            } else {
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
            events.push(NetEvent::Connected { peer: peer_id });
        }
        if let Some(reason) = disconnect_reason {
            self.drop_peer(peer_id, reason, events);
            return;
        }
        for (channel, payload) in delivered {
            events.push(NetEvent::Data {
                peer: peer_id,
                channel,
                payload,
            });
        }
    }

    fn run_timers(&mut self, now_ms: u64, events: &mut Vec<NetEvent>) {
        let peer_ids: Vec<PeerId> = self.peers.keys().copied().collect();
        let mut disconnects: Vec<(PeerId, &'static str)> = Vec::new();
        for peer_id in peer_ids {
            let Self {
                peers,
                socket,
                counters,
                config,
                ..
            } = self;
            let Some(state) = peers.get_mut(&peer_id) else {
                continue;
            };
            state.expire_reassemblies(now_ms);
            if let PeerTimer::Disconnect(reason) =
                state.poll_timers(socket, config, counters, now_ms)
            {
                disconnects.push((peer_id, reason));
            }
        }
        for (peer_id, reason) in disconnects {
            self.drop_peer(peer_id, reason, events);
        }
    }
}

impl Transport for UdpTransport {
    fn local_addr(&self) -> Option<String> {
        Some(self.socket.local_addr().to_string())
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
            counters,
            config,
            ..
        } = self;
        let Some(state) = peers.get_mut(&peer) else {
            return Err(TransportError::NotConnected(peer));
        };
        if !state.connected {
            return Err(TransportError::NotConnected(peer));
        }
        state.queue_send(channel, payload, config, socket, counters, now_ms)
    }

    fn poll(&mut self, events: &mut Vec<NetEvent>) {
        while let Some(event) = self.queued_events.pop_front() {
            events.push(event);
        }
        if self.closed {
            return;
        }
        let now_ms = self.now_ms();
        self.socket.flush_delayed(now_ms);
        let mut buf = [0u8; RECV_BUFFER_LEN];
        for _ in 0..MAX_DATAGRAMS_PER_POLL {
            let Some((len, addr)) = self.socket.recv(&mut buf) else {
                break;
            };
            if len == 0 || len > MAX_DATAGRAM_LEN {
                self.counters.dropped += 1;
                continue;
            }
            self.handle_datagram(&buf[..len], addr, now_ms, events);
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
