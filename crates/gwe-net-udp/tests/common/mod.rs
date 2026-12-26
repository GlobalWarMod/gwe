//! Shared helpers for the real-socket integration tests: everything runs on `127.0.0.1` with
//! ephemeral ports (`127.0.0.1:0`), deadlines are generous and waiting is done with a 1 ms poll
//! loop (no fixed long sleeps).

#![allow(dead_code)]

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gwe_net::{Channel, NetEvent, PeerId, Transport};
use gwe_net_udp::{TransportConfig, UdpTransport};

/// Fast timers for tests: 20 ms retransmit, 40 ms keep-alive, 400 ms peer timeout, 20 ms connect
/// retry.
pub fn fast_config() -> TransportConfig {
    let mut config = TransportConfig::new().with_timeouts(20, 40, 400);
    config.connect_retry_ms = 20;
    config
}

/// Configuration with custom timeouts and a fast connect retry.
pub fn timed_config(retransmit_ms: u64, heartbeat_ms: u64, timeout_ms: u64) -> TransportConfig {
    let mut config = TransportConfig::new().with_timeouts(retransmit_ms, heartbeat_ms, timeout_ms);
    config.connect_retry_ms = retransmit_ms.min(20);
    config
}

/// Binds a server on an ephemeral loopback port; returns it with its `host:port` address.
pub fn bind_server(config: TransportConfig) -> (UdpTransport, String) {
    let server = UdpTransport::bind_with("127.0.0.1:0", config).expect("bind server");
    let addr = server.local_addr().expect("server must report its address");
    assert!(addr.starts_with("127.0.0.1:"), "unexpected address {addr}");
    (server, addr)
}

/// Connects a client to `addr` with `config`.
pub fn connect_client(addr: &str, config: TransportConfig) -> UdpTransport {
    UdpTransport::connect_with(addr, config).expect("connect client")
}

/// Polls `a` and `b` once, appending events to `events[0]` / `events[1]`.
pub fn poll2(a: &mut UdpTransport, b: &mut UdpTransport, events: &mut [Vec<NetEvent>; 2]) {
    a.poll(&mut events[0]);
    b.poll(&mut events[1]);
}

/// Polls `a` and `b` until `done(&events)` or `deadline_ms`. Sleeps 1 ms between rounds.
pub fn until2(
    a: &mut UdpTransport,
    b: &mut UdpTransport,
    events: &mut [Vec<NetEvent>; 2],
    deadline_ms: u64,
    mut done: impl FnMut(&[Vec<NetEvent>; 2]) -> bool,
) -> bool {
    let start = Instant::now();
    loop {
        poll2(a, b, events);
        if done(events) {
            return true;
        }
        if start.elapsed().as_millis() as u64 >= deadline_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Polls every node in `nodes` once, appending events to the vector with the same index.
pub fn poll_all(nodes: &mut [&mut UdpTransport], events: &mut [Vec<NetEvent>]) {
    for (index, node) in nodes.iter_mut().enumerate() {
        node.poll(&mut events[index]);
    }
}

/// Polls all nodes until `done(&events)` or `deadline_ms`. Sleeps 1 ms between rounds.
pub fn until_all(
    nodes: &mut [&mut UdpTransport],
    events: &mut [Vec<NetEvent>],
    deadline_ms: u64,
    mut done: impl FnMut(&[Vec<NetEvent>]) -> bool,
) -> bool {
    let start = Instant::now();
    loop {
        poll_all(nodes, events);
        if done(events) {
            return true;
        }
        if start.elapsed().as_millis() as u64 >= deadline_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Polls all nodes for `duration_ms` without a completion condition (lets timers fire).
pub fn pump_for(nodes: &mut [&mut UdpTransport], events: &mut [Vec<NetEvent>], duration_ms: u64) {
    let _ = until_all(nodes, events, duration_ms, |_| false);
}

/// Waits until both the server and the client emitted `Connected`.
pub fn handshake(server: &mut UdpTransport, client: &mut UdpTransport) {
    let mut events = [Vec::new(), Vec::new()];
    let ok = until2(server, client, &mut events, 2000, |events| {
        is_connected(events[0].as_slice()) && is_connected(events[1].as_slice())
    });
    assert!(
        ok,
        "handshake did not complete: server {:?}, client {:?}",
        events[0], events[1]
    );
}

/// `true` when `events` contain `NetEvent::Connected`.
pub fn is_connected(events: &[NetEvent]) -> bool {
    events.iter().any(|event| matches!(event, NetEvent::Connected { .. }))
}

/// The single client peer id a server saw after one `handshake` call.
pub fn first_peer(events: &[NetEvent]) -> PeerId {
    events
        .iter()
        .find_map(|event| match event {
            NetEvent::Connected { peer } => Some(*peer),
            _ => None,
        })
        .expect("a Connected event is expected")
}

/// All `Data` events as `(peer, channel, payload)`.
pub fn data_events(events: &[NetEvent]) -> Vec<(PeerId, Channel, Vec<u8>)> {
    events
        .iter()
        .filter_map(|event| match event {
            NetEvent::Data {
                peer,
                channel,
                payload,
            } => Some((*peer, *channel, payload.clone())),
            _ => None,
        })
        .collect()
}

/// Payloads of `Data` events on `channel` from `from`.
pub fn payloads_from(events: &[NetEvent], from: PeerId, channel: Channel) -> Vec<Vec<u8>> {
    events
        .iter()
        .filter_map(|event| match event {
            NetEvent::Data {
                peer,
                channel: event_channel,
                payload,
            } if *peer == from && *event_channel == channel => Some(payload.clone()),
            _ => None,
        })
        .collect()
}

/// The first `Disconnected` reason for `peer`, if any.
pub fn disconnect_reason(events: &[NetEvent], peer: PeerId) -> Option<String> {
    events.iter().find_map(|event| match event {
        NetEvent::Disconnected {
            peer: event_peer,
            reason,
        } if *event_peer == peer => Some(reason.clone()),
        _ => None,
    })
}

/// Deterministic byte pattern of `len` bytes.
pub fn pattern(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|index| (index as u8).wrapping_mul(31).wrapping_add(salt))
        .collect()
}

/// `u32` little-endian sequence number in a fixed-size payload (filler byte `salt`).
pub fn seq_payload(sequence: u32, len: usize, salt: u8) -> Vec<u8> {
    let mut payload = vec![salt; len.max(4)];
    payload[..4].copy_from_slice(&sequence.to_le_bytes());
    payload
}

/// Reads the sequence number written by [`seq_payload`].
pub fn read_seq(payload: &[u8]) -> u32 {
    u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
}

/// Number of `Data` events in `events[0]` and `events[1]`.
fn count_data(events: &[Vec<NetEvent>; 2]) -> usize {
    events
        .iter()
        .map(|node| {
            node.iter()
                .filter(|event| matches!(event, NetEvent::Data { .. }))
                .count()
        })
        .sum()
}

/// Polls `a` and `b` until no new `Data` event arrived for `quiet_ms` (bounded by `max_ms`).
/// Useful for lossy/unreliable channels where the expected count is not known in advance.
pub fn until_quiet2(
    a: &mut UdpTransport,
    b: &mut UdpTransport,
    events: &mut [Vec<NetEvent>; 2],
    quiet_ms: u64,
    max_ms: u64,
) -> bool {
    let start = Instant::now();
    let mut last_data = Instant::now();
    let mut last_count = count_data(events);
    loop {
        poll2(a, b, events);
        let count = count_data(events);
        if count != last_count {
            last_count = count;
            last_data = Instant::now();
        }
        if last_data.elapsed().as_millis() as u64 >= quiet_ms {
            return true;
        }
        if start.elapsed().as_millis() as u64 >= max_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

// ---------------------------------------------------------------------------------------------
// Wire-level helpers for hostile / hand-crafted datagram tests.
// ---------------------------------------------------------------------------------------------

/// Builds a raw packet header (18 bytes) by hand.
pub fn raw_header(kind: u8, seq: u32, frame_count: u16) -> Vec<u8> {
    let mut buf = vec![0u8; 18];
    buf[0] = b'G';
    buf[1] = b'W';
    buf[2] = 1;
    buf[3] = kind & 0x0F;
    buf[4..8].copy_from_slice(&seq.to_le_bytes());
    buf[16..18].copy_from_slice(&frame_count.to_le_bytes());
    buf
}

/// Builds one raw frame: channel, flags, message id, optional fragment header, length, payload.
pub fn raw_frame(
    channel: u8,
    flags: u8,
    message_id: u32,
    frag_index: u16,
    frag_count: u16,
    payload: &[u8],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.push(channel);
    buf.push(flags);
    buf.extend_from_slice(&message_id.to_le_bytes());
    if flags & 0x01 != 0 {
        buf.extend_from_slice(&frag_index.to_le_bytes());
        buf.extend_from_slice(&frag_count.to_le_bytes());
    }
    buf.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// Builds a Data packet (kind 0) carrying `frames`.
pub fn raw_data(seq: u32, frames: &[Vec<u8>]) -> Vec<u8> {
    let mut buf = raw_header(0, seq, frames.len() as u16);
    for frame in frames {
        buf.extend_from_slice(frame);
    }
    buf
}

/// Sends a datagram from a raw socket (errors ignored).
pub fn send_raw(socket: &std::net::UdpSocket, target: &str, bytes: &[u8]) {
    let address: std::net::SocketAddr = target.parse().expect("target address");
    let _ = socket.send_to(bytes, address);
}

/// Sends a raw `Connect []` from `socket`, pumps `server` and waits for the `ConnectAck`;
/// returns `(assigned peer id, ack seq)`. Drained server events are appended to `events`.
/// The socket is switched to non-blocking mode.
pub fn raw_connect(
    server: &mut UdpTransport,
    socket: &std::net::UdpSocket,
    target: &str,
    connect_seq: u32,
    events: &mut Vec<NetEvent>,
) -> (u16, u32) {
    socket.set_nonblocking(true).expect("nonblocking raw socket");
    send_raw(socket, target, &raw_header(1, connect_seq, 0));
    let started = Instant::now();
    let mut buf = [0u8; 128];
    loop {
        server.poll(events);
        match socket.recv_from(&mut buf) {
            Ok((len, _)) => {
                if len >= 20 && &buf[0..2] == b"GW" && buf[3] & 0x0F == 2 {
                    let ack_seq = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                    let assigned = u16::from_le_bytes([buf[18], buf[19]]);
                    return (assigned, ack_seq);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => panic!("raw recv failed: {err}"),
        }
        assert!(
            started.elapsed().as_millis() < 1000,
            "no ConnectAck within 1 s"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Full client-side handshake over a raw socket, pumping `server`: `Connect []` (seq 0) → wait
/// `ConnectAck` → `Connect [assigned]` confirmation (seq 1) → wait for the server's `Connected`
/// event (appended to `events`). Returns the assigned peer id. After this the server's `recv_ack`
/// for the peer is 1, so the next Data datagram should use seq 2.
pub fn raw_handshake(
    server: &mut UdpTransport,
    socket: &std::net::UdpSocket,
    target: &str,
    events: &mut Vec<NetEvent>,
) -> u16 {
    let (assigned, _ack_seq) = raw_connect(server, socket, target, 0, events);
    let mut confirm = raw_header(1, 1, 0);
    confirm.extend_from_slice(&assigned.to_le_bytes());
    send_raw(socket, target, &confirm);
    let started = Instant::now();
    while !events
        .iter()
        .any(|event| matches!(event, NetEvent::Connected { .. }))
    {
        server.poll(events);
        if events
            .iter()
            .any(|event| matches!(event, NetEvent::Connected { .. }))
        {
            break;
        }
        assert!(
            started.elapsed().as_millis() < 1000,
            "server did not promote the peer within 1 s"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assigned
}

/// Pumps `server` once (with a tiny sleep beforehand so the datagram has arrived) and returns
/// the drained events.
pub fn poll_after(server: &mut UdpTransport, wait_ms: u64) -> Vec<NetEvent> {
    std::thread::sleep(Duration::from_millis(wait_ms));
    let mut events = Vec::new();
    server.poll(&mut events);
    events
}

// ---------------------------------------------------------------------------------------------
// Controllable UDP relay for the plan 66 T2/T3/T5 scenarios (handshake stages, ACK withholding).
// ---------------------------------------------------------------------------------------------

/// Controllable one-hop UDP relay between a client and the server address: forwards both
/// directions, can drop the next datagram of a specific kind/shape once, and can hold every
/// server-to-client datagram until released.
pub struct TestRelay {
    /// Address the client connects to.
    pub addr: SocketAddr,
    pub drop_bare_connect_once: Arc<AtomicBool>,
    pub drop_confirm_once: Arc<AtomicBool>,
    pub drop_preliminary_ack_once: Arc<AtomicBool>,
    pub drop_confirm_ack_once: Arc<AtomicBool>,
    pub hold_s2c: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl TestRelay {
    /// Starts a relay in front of `server` (its socket address).
    pub fn start(server: SocketAddr) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("relay bind");
        socket.set_nonblocking(true).expect("relay nonblocking");
        let addr = socket.local_addr().expect("relay address");
        let drop_bare_connect_once = Arc::new(AtomicBool::new(false));
        let drop_confirm_once = Arc::new(AtomicBool::new(false));
        let drop_preliminary_ack_once = Arc::new(AtomicBool::new(false));
        let drop_confirm_ack_once = Arc::new(AtomicBool::new(false));
        let hold_s2c = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let drop_bare_connect_once = Arc::clone(&drop_bare_connect_once);
            let drop_confirm_once = Arc::clone(&drop_confirm_once);
            let drop_preliminary_ack_once = Arc::clone(&drop_preliminary_ack_once);
            let drop_confirm_ack_once = Arc::clone(&drop_confirm_ack_once);
            let hold_s2c = Arc::clone(&hold_s2c);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                let mut client: Option<SocketAddr> = None;
                let mut held: Vec<(SocketAddr, Vec<u8>)> = Vec::new();
                let mut buf = [0u8; 2048];
                let take_once =
                    |flag: &AtomicBool| flag.swap(false, Ordering::SeqCst);
                while !stop.load(Ordering::Relaxed) {
                    if !hold_s2c.load(Ordering::Relaxed) {
                        for (dest, bytes) in held.drain(..) {
                            let _ = socket.send_to(&bytes, dest);
                        }
                    }
                    loop {
                        match socket.recv_from(&mut buf) {
                            Ok((len, from)) => {
                                let bytes = buf[..len].to_vec();
                                if from == server {
                                    let kind = bytes.get(3).map(|b| b & 0x0F);
                                    let ack = bytes
                                        .get(8..12)
                                        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                                        .unwrap_or(0);
                                    if kind == Some(2) {
                                        if ack == 0 {
                                            if take_once(&drop_preliminary_ack_once) {
                                                continue;
                                            }
                                        } else if take_once(&drop_confirm_ack_once) {
                                            continue;
                                        }
                                    }
                                    let Some(client_addr) = client else {
                                        continue;
                                    };
                                    if hold_s2c.load(Ordering::Relaxed) {
                                        held.push((client_addr, bytes));
                                        continue;
                                    }
                                    let _ = socket.send_to(&bytes, client_addr);
                                } else {
                                    client = Some(from);
                                    let kind = bytes.get(3).map(|b| b & 0x0F);
                                    if kind == Some(1) {
                                        if bytes.len() == 18 && take_once(&drop_bare_connect_once)
                                        {
                                            continue;
                                        }
                                        if bytes.len() == 20 && take_once(&drop_confirm_once) {
                                            continue;
                                        }
                                    }
                                    let _ = socket.send_to(&bytes, server);
                                }
                            }
                            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        Self {
            addr,
            drop_bare_connect_once,
            drop_confirm_once,
            drop_preliminary_ack_once,
            drop_confirm_ack_once,
            hold_s2c,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for TestRelay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
