//! Shared helpers for the real-socket integration tests: everything runs on `127.0.0.1` with
//! ephemeral ports (`127.0.0.1:0`), deadlines are generous and waiting is done with a 1 ms poll
//! loop (no fixed long sleeps).

#![allow(dead_code)]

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
