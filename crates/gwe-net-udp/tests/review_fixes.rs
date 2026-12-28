//! Regression tests for the independent review of wave 21B (4 major + 9 minor findings):
//! sequence/message-id edge values, strict ConnectAck handshake, spoofed-Connect hardening,
//! byte-bounded reorder buffer, exact statistics, duplicate liveness, send-queue backpressure,
//! reassembly eviction, connect refresh / id reuse, partial delivery before an error and the
//! documented no-reconnect behaviour of a timed-out client.

mod common;

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use common::*;
use gwe_net::{Channel, NetEvent, PeerId, Transport, TransportError};
use gwe_net_udp::{LinkFaults, TransportConfig, UdpTransport, SEND_QUEUE_FULL};

const CH_UNRELIABLE: u8 = 0;
const CH_RELIABLE_UNORDERED: u8 = 2;
const CH_RELIABLE_ORDERED: u8 = 3;

fn raw_keepalive(seq: u32) -> Vec<u8> {
    raw_header(3, seq, 0)
}

fn raw_connect_ack(seq: u32, assigned: u16) -> Vec<u8> {
    let mut bytes = raw_header(2, seq, 0);
    bytes.extend_from_slice(&assigned.to_le_bytes());
    bytes
}

/// `ConnectAck` whose `ack` field names `acked` (the client's `Connect [assigned]` datagram
/// seq a real server echoes after promoting the peer).
fn raw_confirm_ack(seq: u32, acked: u32, assigned: u16) -> Vec<u8> {
    let mut bytes = raw_connect_ack(seq, assigned);
    bytes[8..12].copy_from_slice(&acked.to_le_bytes());
    bytes
}

/// Sequence number of a raw datagram sent by the peer under test.
fn raw_seq(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])
}

fn send_to(socket: &UdpSocket, target: SocketAddr, bytes: &[u8]) {
    let _ = socket.send_to(bytes, target);
}

/// Waits up to `deadline_ms` for one packet on a non-blocking raw socket.
fn wait_raw(socket: &UdpSocket, deadline_ms: u64) -> Option<(Vec<u8>, SocketAddr)> {
    let started = Instant::now();
    let mut buf = [0u8; 256];
    loop {
        match socket.recv_from(&mut buf) {
            Ok((len, from)) => return Some((buf[..len].to_vec(), from)),
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                if started.elapsed().as_millis() as u64 >= deadline_ms {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return None,
        }
    }
}

/// Waits up to `deadline_ms` for a packet matching `predicate` on a non-blocking raw socket.
fn wait_raw_matching(
    socket: &UdpSocket,
    deadline_ms: u64,
    mut predicate: impl FnMut(&[u8]) -> bool,
) -> Option<(Vec<u8>, SocketAddr)> {
    let started = Instant::now();
    loop {
        let elapsed = started.elapsed().as_millis() as u64;
        if elapsed >= deadline_ms {
            return None;
        }
        let packet = wait_raw(socket, deadline_ms - elapsed)?;
        if predicate(&packet.0) {
            return Some(packet);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Major 1: integer overflow on half-range sequence / message ids.
// ---------------------------------------------------------------------------------------------

#[test]
fn edge_sequence_and_message_ids_over_the_wire_do_not_panic() {
    let (mut server, addr) = bind_server(timed_config(20, 100, 3000));
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();

    // Seq 0x8000_0000 is the largest unambiguous "newer" step from the confirm seq 1.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            0x8000_0000,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0, 0x8000_0000, 0, 1, b"a")],
        ),
    );
    // Seq 0 is exactly half the u32 range behind 0x8000_0000: previously `-i32::MIN` panicked
    // in `observe_seq`, now it is a duplicate.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            0x0000_0000,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0, 1, 0, 1, b"half-behind")],
        ),
    );
    // Fresh seq carrying `message_id = 0` while the dedup window's newest is 0x8000_0000:
    // `-i32::MIN` used to panic in `DedupWindow`, now it is a duplicate.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            0x8000_0001,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0, 0, 0, 1, b"dup")],
        ),
    );
    // Seq 1 is exactly half the range behind 0x8000_0001.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            0x0000_0001,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0, 2, 0, 1, b"half-behind-2")],
        ),
    );
    // ReliableOrdered: message id exactly half the range ahead is a duplicate, never buffered.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            0x8000_0002,
            &[raw_frame(CH_RELIABLE_ORDERED, 0, 0x8000_0000, 0, 1, b"future")],
        ),
    );
    // The in-order message 0 is delivered.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            0x8000_0003,
            &[raw_frame(CH_RELIABLE_ORDERED, 0, 0, 0, 1, b"zero")],
        ),
    );
    // Seq half the range behind 0x8000_0003 (0x0000_0003) is dropped without a panic.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            0x0000_0003,
            &[raw_frame(CH_RELIABLE_ORDERED, 0, 1, 0, 1, b"late")],
        ),
    );

    let started = Instant::now();
    let mut delivered: Vec<(Channel, Vec<u8>)> = Vec::new();
    while delivered.len() < 2 {
        server.poll(&mut events);
        for event in events.drain(..) {
            match event {
                NetEvent::Data {
                    peer,
                    channel,
                    payload,
                } => {
                    assert_eq!(peer, PeerId::new(1));
                    delivered.push((channel, payload));
                }
                NetEvent::Disconnected { reason, .. } => {
                    panic!("edge sequence ids must not disconnect the peer: {reason}")
                }
                _ => {}
            }
        }
        assert!(
            started.elapsed().as_millis() < 1000,
            "edge-id datagrams stalled, delivered {delivered:?}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(20));
    server.poll(&mut events);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, NetEvent::Disconnected { .. })),
        "peer must stay connected: {events:?}"
    );
    assert_eq!(delivered.len(), 2, "exactly the two valid messages: {delivered:?}");
    assert!(delivered.contains(&(Channel::ReliableUnordered, b"a".to_vec())));
    assert!(delivered.contains(&(Channel::ReliableOrdered, b"zero".to_vec())));
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
    let peer_stats = server.peer_stats(PeerId::new(1)).expect("peer alive");
    assert!(
        peer_stats.dropped >= 5,
        "duplicate/ambiguous datagrams and messages are dropped, got {}",
        peer_stats.dropped
    );
    assert_eq!(server.local_peer(), Some(PeerId::SERVER));
}

// ---------------------------------------------------------------------------------------------
// Major 2: client handshake only via a validated ConnectAck; late ConnectAck handled.
// ---------------------------------------------------------------------------------------------

#[test]
fn client_requires_valid_connect_ack_and_ignores_pre_handshake_traffic() {
    let fake_server = UdpSocket::bind("127.0.0.1:0").expect("fake server socket");
    fake_server.set_nonblocking(true).unwrap();
    let server_addr = fake_server.local_addr().unwrap().to_string();
    let mut config = timed_config(20, 1000, 5000);
    config.connect_retry_ms = 20;
    let mut client = UdpTransport::connect_with(&server_addr, config).unwrap();
    let mut events = Vec::new();

    // Wait for the first Connect [] from the client.
    let (first, target) = wait_raw(&fake_server, 1000).expect("client must send Connect");
    assert_eq!(first[3] & 0x0F, 1, "Connect kind");
    assert_eq!(first.len(), 18, "bare Connect has no tail");
    // The client socket is bound to the wildcard address; the source port must match.
    assert_eq!(
        target.port(),
        client
            .local_addr()
            .unwrap()
            .parse::<SocketAddr>()
            .unwrap()
            .port()
    );

    // Data and KeepAlive from the server address must not complete the handshake.
    send_to(&fake_server, target, &raw_keepalive(0));
    send_to(
        &fake_server,
        target,
        &raw_data(1, &[raw_frame(CH_RELIABLE_ORDERED, 0, 0, 0, 1, b"early")]),
    );
    std::thread::sleep(Duration::from_millis(15));
    client.poll(&mut events);
    assert!(events.is_empty(), "no Connected before a ConnectAck: {events:?}");
    assert_eq!(client.local_peer(), None);
    assert_eq!(client.peers(), Vec::<PeerId>::new());
    assert_eq!(
        client.send(PeerId::SERVER, Channel::Unreliable, b"x"),
        Err(TransportError::NotConnected(PeerId::SERVER))
    );

    // Invalid ConnectAck tails: id 0, id 0xFFFF ("none"), 1-byte and 3-byte tails.
    let mut short_tail = raw_header(2, 4, 0);
    short_tail.push(1);
    let mut long_tail = raw_header(2, 5, 0);
    long_tail.extend_from_slice(&[1, 0, 0]);
    for (seq, ack) in [
        (2u32, raw_connect_ack(2, 0)),
        (3, raw_connect_ack(3, u16::MAX)),
        (4, short_tail),
        (5, long_tail),
    ] {
        let _ = seq;
        send_to(&fake_server, target, &ack);
        std::thread::sleep(Duration::from_millis(10));
        client.poll(&mut events);
        assert!(events.is_empty(), "invalid ConnectAck must be ignored: {events:?}");
        assert_eq!(client.local_peer(), None);
        assert_eq!(client.peers(), Vec::<PeerId>::new());
    }
    assert!(
        client.stats().dropped >= 6,
        "pre-handshake traffic and invalid ConnectAcks are dropped, got {}",
        client.stats().dropped
    );

    // A valid ConnectAck stores `local_peer` and starts confirming, but emits no event yet.
    send_to(&fake_server, target, &raw_connect_ack(6, 5));
    std::thread::sleep(Duration::from_millis(15));
    client.poll(&mut events);
    assert!(events.is_empty(), "Connected only after the confirm-ack: {events:?}");
    assert_eq!(client.local_peer(), Some(PeerId::new(5)));
    assert_eq!(client.peers(), Vec::<PeerId>::new());

    // The client must prove liveness by echoing the assigned id in `Connect [5]`.
    let confirm = wait_raw_matching(&fake_server, 1000, |bytes| {
        bytes.len() == 20
            && bytes[3] & 0x0F == 1
            && u16::from_le_bytes([bytes[18], bytes[19]]) == 5
    })
    .expect("client must send Connect [assigned]");
    assert_eq!(confirm.1, target);
    let confirm_seq = raw_seq(&confirm.0);

    // Plan 66 T2: a duplicate/late preliminary ConnectAck (its `ack` is 0) must not complete the
    // handshake even though the assigned id matches: the server has not confirmed that it
    // promoted us.
    send_to(&fake_server, target, &raw_connect_ack(7, 5));
    std::thread::sleep(Duration::from_millis(15));
    client.poll(&mut events);
    assert!(
        events.is_empty(),
        "a preliminary ConnectAck must not complete the handshake: {events:?}"
    );
    assert_eq!(client.peers(), Vec::<PeerId>::new());
    // The client keeps retrying Connect [5] with fresh sequence numbers.
    let started = Instant::now();
    let mut retry_seq = None;
    while started.elapsed().as_millis() < 1000 && retry_seq.is_none() {
        client.poll(&mut events);
        assert!(
            events.is_empty(),
            "a preliminary ConnectAck must not complete the handshake: {events:?}"
        );
        while let Some((bytes, _from)) = wait_raw(&fake_server, 2) {
            if bytes.len() == 20
                && bytes[3] & 0x0F == 1
                && u16::from_le_bytes([bytes[18], bytes[19]]) == 5
                && raw_seq(&bytes) != confirm_seq
            {
                retry_seq = Some(raw_seq(&bytes));
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let retry_seq = retry_seq.expect("client must keep retrying Connect [assigned]");

    // The confirm-ack completes the handshake exactly once: it names one of our Connect [5]
    // datagrams in its `ack` field (the server acknowledges the request it promoted).
    send_to(
        &fake_server,
        target,
        &raw_confirm_ack(8, retry_seq, 5),
    );
    std::thread::sleep(Duration::from_millis(15));
    client.poll(&mut events);
    assert_eq!(events, vec![NetEvent::Connected { peer: PeerId::SERVER }]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    assert_eq!(client.local_peer(), Some(PeerId::new(5)));

    // A late/duplicate ConnectAck with the same id must not emit a second Connected.
    events.clear();
    send_to(&fake_server, target, &raw_confirm_ack(9, confirm_seq, 5));
    std::thread::sleep(Duration::from_millis(10));
    client.poll(&mut events);
    assert!(events.is_empty(), "late ConnectAck must be silent: {events:?}");
    // A ConnectAck with a different id after the handshake is rejected.
    send_to(&fake_server, target, &raw_confirm_ack(10, confirm_seq, 6));
    std::thread::sleep(Duration::from_millis(10));
    client.poll(&mut events);
    assert!(events.is_empty());
    assert_eq!(client.local_peer(), Some(PeerId::new(5)));
}

#[test]
fn handshake_survives_lost_server_connect_acks() {
    let mut server_config = timed_config(20, 100, 2000);
    server_config.connect_retry_ms = 20;
    // 50% loss + delay on the server's outgoing direction: ConnectAck and the confirm-ack are
    // lost/reordered repeatedly during the handshake.
    server_config.faults = LinkFaults::new()
        .with_loss(0.5)
        .with_delay(0, 4)
        .with_seed(0x00A1_1CE5);
    let (mut server, addr) = bind_server(server_config);
    let mut client_config = timed_config(20, 100, 2000);
    client_config.connect_retry_ms = 20;
    let mut client = connect_client(&addr, client_config);

    let mut events = [Vec::new(), Vec::new()];
    let ok = until2(&mut server, &mut client, &mut events, 5000, |events| {
        is_connected(&events[0]) && is_connected(&events[1])
    });
    assert!(
        ok,
        "handshake must complete despite lost ConnectAcks: server {:?} client {:?}",
        events[0], events[1]
    );
    let server_peer = first_peer(&events[0]);
    assert_eq!(server.peers(), vec![server_peer]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    assert_eq!(
        client.local_peer(),
        Some(server_peer),
        "a lost/reordered ConnectAck must still assign the peer id"
    );
    assert!(
        server.stats().dropped > 0,
        "the lossy server direction must have dropped handshake datagrams"
    );
    assert!(
        events[0]
            .iter()
            .filter(|event| matches!(event, NetEvent::Connected { .. }))
            .count()
            <= 1,
        "Connected is emitted at most once on the server"
    );

    // Data flows normally after the lossy handshake.
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, b"after-loss")
        .unwrap();
    let ok = until2(&mut server, &mut client, &mut events, 4000, |events| {
        payloads_from(&events[0], server_peer, Channel::ReliableOrdered)
            .iter()
            .any(|payload| payload == b"after-loss")
    });
    assert!(ok, "data after the lossy handshake: {:?}", events[0]);
}

// ---------------------------------------------------------------------------------------------
// Major 3: spoofed Connect flood hardening.
// ---------------------------------------------------------------------------------------------

#[test]
fn spoofed_connects_are_capped_and_never_emit_connected() {
    let mut config = timed_config(20, 100, 3000);
    config.max_half_open = 4;
    config.half_open_timeout_ms = 150;
    config.connect_rate_limit_pps = 0; // isolate the half-open cap
    let (mut server, addr) = bind_server(config);
    let started = Instant::now();
    let mut sockets = Vec::new();
    for _ in 0..6 {
        let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
        send_raw(&raw, &addr, &raw_header(1, 0, 0));
        sockets.push(raw);
    }
    std::thread::sleep(Duration::from_millis(40));
    let mut events = Vec::new();
    server.poll(&mut events);
    assert!(
        events.is_empty(),
        "spoofed Connects must not emit Connected: {events:?}"
    );
    assert!(server.peers().is_empty());
    assert_eq!(server.half_open_len(), 4, "half-open cap of 4 must hold");
    assert_eq!(server.half_open_drops(), 2);
    assert_eq!(sockets.len(), 6);
    assert!(
        server.stats().dropped >= 2,
        "Connects over the cap are dropped, got {}",
        server.stats().dropped
    );

    // The entries expire after half_open_timeout_ms without any event.
    while started.elapsed().as_millis() < 300 {
        server.poll(&mut events);
        std::thread::sleep(Duration::from_millis(5));
    }
    server.poll(&mut events);
    assert_eq!(server.half_open_len(), 0, "unconfirmed half-open entries must expire");
    assert!(events.is_empty(), "expiry must not emit events: {events:?}");

    // Half-open entries share `max_peers` capacity with connected peers.
    let mut small = timed_config(20, 100, 2000);
    small.max_peers = 2;
    small.connect_rate_limit_pps = 0;
    let (mut server2, addr2) = bind_server(small);
    let mut clients = Vec::new();
    for _ in 0..2 {
        let mut client = connect_client(&addr2, timed_config(20, 100, 2000));
        handshake(&mut server2, &mut client);
        clients.push(client);
    }
    assert_eq!(server2.peers().len(), 2);
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    send_raw(&raw, &addr2, &raw_header(1, 0, 0));
    std::thread::sleep(Duration::from_millis(20));
    let mut events2 = Vec::new();
    server2.poll(&mut events2);
    assert_eq!(
        server2.half_open_len(),
        0,
        "a full server must not reserve half-open slots"
    );
    assert!(events2.is_empty());
    assert!(server2.stats().dropped > 0);
    assert_eq!(server2.half_open_drops(), 0, "total capacity is a separate limit");
}

#[test]
fn new_handshakes_are_rate_limited_globally() {
    let mut config = timed_config(20, 100, 3000);
    config.max_peers = 16;
    config.max_half_open = 16;
    config.half_open_timeout_ms = 60_000;
    config.connect_rate_limit_pps = 2;
    let (mut server, addr) = bind_server(config);
    let mut events = Vec::new();
    for _ in 0..8 {
        let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
        send_raw(&raw, &addr, &raw_header(1, 0, 0));
        std::thread::sleep(Duration::from_millis(2));
        server.poll(&mut events);
    }
    assert_eq!(server.half_open_len(), 2, "only 2 new handshakes per second");
    assert!(server.stats().dropped >= 6);
    assert!(events.is_empty());

    // After the 1-second window rolls over two more handshakes are accepted.
    std::thread::sleep(Duration::from_millis(1_050));
    server.poll(&mut events);
    for _ in 0..3 {
        let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
        send_raw(&raw, &addr, &raw_header(1, 0, 0));
        std::thread::sleep(Duration::from_millis(2));
        server.poll(&mut events);
    }
    assert_eq!(
        server.half_open_len(),
        4,
        "two more handshakes after the window rolls over"
    );
    assert!(events.is_empty());
}

// ---------------------------------------------------------------------------------------------
// Major 4: byte budget of the ReliableOrdered reorder buffer.
// ---------------------------------------------------------------------------------------------

#[test]
fn ordered_reorder_buffer_is_bounded_by_bytes_over_the_wire() {
    let mut config = timed_config(20, 100, 3000);
    config.max_ordered_bytes = 100;
    config.max_ordered_messages = 1000;
    let (mut server, addr) = bind_server(config);
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();

    let payload = [0x61u8; 60];
    send_raw(
        &raw,
        &addr,
        &raw_data(
            2,
            &[raw_frame(CH_RELIABLE_ORDERED, 0, 1, 0, 1, &payload)],
        ),
    );
    std::thread::sleep(Duration::from_millis(20));
    server.poll(&mut events);
    assert!(
        events.is_empty(),
        "out-of-order message must be buffered, not delivered: {events:?}"
    );
    assert_eq!(server.peers(), vec![PeerId::new(1)]);

    // 60 + 60 bytes > 100: the byte budget overflows even though the message count fits.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            3,
            &[raw_frame(CH_RELIABLE_ORDERED, 0, 2, 0, 1, &payload)],
        ),
    );
    std::thread::sleep(Duration::from_millis(20));
    server.poll(&mut events);
    assert_eq!(
        events,
        vec![NetEvent::Disconnected {
            peer: PeerId::new(1),
            reason: "ordered buffer overflow".to_owned(),
        }]
    );
    assert!(server.peers().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Minor 5: single-path statistics accounting.
// ---------------------------------------------------------------------------------------------

#[test]
fn aggregate_stats_are_exact_and_survive_peer_removal() {
    let mut server_config = TransportConfig::new().with_timeouts(20, 10_000, 10_000);
    server_config.connect_retry_ms = 5_000;
    let mut client_config = TransportConfig::new().with_timeouts(20, 10_000, 10_000);
    client_config.connect_retry_ms = 5_000;
    let (mut server, addr) = bind_server(server_config);
    let mut client = connect_client(&addr, client_config);
    handshake(&mut server, &mut client);
    let peer = PeerId::new(1);
    assert_eq!(server.peers(), vec![peer]);
    assert_eq!(client.local_peer(), Some(peer));

    // Handshake: server sends the half-open ConnectAck (18+2) and the confirm-ack (18+2) and
    // receives the confirm (18+2); the client sends Connect (18) + confirm (20) and receives the
    // two ConnectAcks (20 + 20).
    let s = server.stats();
    assert_eq!((s.packets_sent, s.bytes_sent), (2, 40), "server handshake sent");
    assert_eq!((s.packets_recv, s.bytes_recv), (1, 20), "server handshake recv");
    let c = client.stats();
    assert_eq!((c.packets_sent, c.bytes_sent), (2, 38), "client handshake sent");
    assert_eq!((c.packets_recv, c.bytes_recv), (2, 40), "client handshake recv");
    assert_eq!((s.dropped, c.dropped), (0, 0));
    assert_eq!((s.retransmits, c.retransmits), (0, 0));

    // One 5-byte reliable message: 18 + 8 + 5 = 31 wire bytes; the server acknowledges it with an
    // 18-byte KeepAlive, which the client does not acknowledge back.
    let mut server_events = Vec::new();
    let mut client_events = Vec::new();
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, b"hello")
        .unwrap();
    std::thread::sleep(Duration::from_millis(10));
    server.poll(&mut server_events);
    assert_eq!(data_events(&server_events).len(), 1);
    std::thread::sleep(Duration::from_millis(10));
    client.poll(&mut client_events);
    assert!(
        client_events.is_empty(),
        "keep-alives are not acknowledged back: {client_events:?}"
    );
    let s = server.stats();
    assert_eq!((s.packets_sent, s.bytes_sent), (3, 58));
    assert_eq!((s.packets_recv, s.bytes_recv), (2, 51));
    assert_eq!((s.retransmits, s.dropped), (0, 0));
    let c = client.stats();
    assert_eq!((c.packets_sent, c.bytes_sent), (3, 69));
    assert_eq!((c.packets_recv, c.bytes_recv), (3, 58));
    assert_eq!((c.retransmits, c.dropped), (0, 0));
    let p = server.peer_stats(peer).expect("live peer");
    assert_eq!((p.packets_sent, p.bytes_sent), (2, 38));
    assert_eq!((p.packets_recv, p.bytes_recv), (2, 51));
    assert_eq!(p.messages_recv, 1);

    // Server disconnects the peer: the 18-byte Disconnect is counted and the peer's totals are
    // folded into the aggregate, so nothing is lost and nothing is double counted.
    server.disconnect(peer);
    server_events.clear();
    server.poll(&mut server_events);
    assert_eq!(
        server_events,
        vec![NetEvent::Disconnected {
            peer,
            reason: "local disconnect".to_owned(),
        }]
    );
    assert!(server.peer_stats(peer).is_none());
    let s = server.stats();
    assert_eq!((s.packets_sent, s.bytes_sent), (4, 76));
    assert_eq!((s.packets_recv, s.bytes_recv), (2, 51));
    assert_eq!(s.peers, 0);

    std::thread::sleep(Duration::from_millis(10));
    client.poll(&mut client_events);
    assert_eq!(
        client_events,
        vec![NetEvent::Disconnected {
            peer: PeerId::SERVER,
            reason: "peer disconnected".to_owned(),
        }]
    );
    let c = client.stats();
    assert_eq!((c.packets_sent, c.bytes_sent), (3, 69));
    assert_eq!((c.packets_recv, c.bytes_recv), (4, 76));
    assert_eq!(c.peers, 0);
}

// ---------------------------------------------------------------------------------------------
// Minor 6: duplicate datagrams do not refresh liveness or packets_recv.
// ---------------------------------------------------------------------------------------------

#[test]
fn duplicate_datagrams_do_not_refresh_liveness() {
    let (mut server, addr) = bind_server(timed_config(20, 1000, 150));
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();

    // One fresh Data datagram (18 header + 8 frame header + 4 payload = 30 bytes).
    let fresh = raw_data(
        2,
        &[raw_frame(CH_RELIABLE_UNORDERED, 0, 0, 0, 1, b"once")],
    );
    send_raw(&raw, &addr, &fresh);
    std::thread::sleep(Duration::from_millis(15));
    server.poll(&mut events);
    assert_eq!(data_events(&events).len(), 1);
    events.clear();
    let peer_stats = server.peer_stats(PeerId::new(1)).expect("peer alive");
    assert_eq!((peer_stats.packets_recv, peer_stats.bytes_recv), (2, 50));

    // Replaying the identical datagram (same seq) for 400 ms while the peer timeout is 150 ms:
    // the peer must still time out and the duplicates must not count as received.
    let started = Instant::now();
    let mut timed_out_at = None;
    while started.elapsed().as_millis() < 400 {
        send_raw(&raw, &addr, &fresh);
        server.poll(&mut events);
        for event in events.drain(..) {
            match event {
                NetEvent::Data { .. } => panic!("duplicate datagram must not be delivered again"),
                NetEvent::Disconnected { peer, reason } => {
                    assert_eq!(peer, PeerId::new(1));
                    assert_eq!(reason, "timeout");
                    timed_out_at = Some(started.elapsed().as_millis());
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let timed_out_at = timed_out_at.expect("duplicates must not keep the peer alive");
    assert!(timed_out_at >= 100, "timeout fired too early: {timed_out_at} ms");
    assert!(server.peers().is_empty());
    assert!(server.peer_stats(PeerId::new(1)).is_none());
    let stats = server.stats();
    assert_eq!(stats.packets_recv, 2, "duplicates must not be counted as received");
    assert_eq!(stats.bytes_recv, 20 + 30);
    assert!(
        stats.dropped >= 10,
        "replayed duplicates must be counted as dropped, got {}",
        stats.dropped
    );
}

// ---------------------------------------------------------------------------------------------
// Minor 7: outgoing queue bounded under rate_limit_pps (backpressure).
// ---------------------------------------------------------------------------------------------

#[test]
fn rate_limited_send_queue_backpressures_and_delivers_later() {
    let mut client_config = timed_config(50, 200, 4000);
    client_config.rate_limit_pps = 4;
    client_config.max_pending_bytes = 64;
    let (mut server, addr) = bind_server(timed_config(50, 200, 4000));
    let mut client = connect_client(&addr, client_config);
    handshake(&mut server, &mut client);
    let peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];

    // First rate window: 4 datagrams go out immediately.
    for tag in 1..=4u8 {
        client
            .send(PeerId::SERVER, Channel::Unreliable, &[tag; 10])
            .unwrap();
    }
    // The next frames (18 wire bytes each) are paced: three fit into the 64-byte queue.
    for tag in 5..=7u8 {
        client
            .send(PeerId::SERVER, Channel::Unreliable, &[tag; 10])
            .unwrap();
    }
    // 54 + 18 > 64: backpressure without consuming the message.
    assert_eq!(
        client.send(PeerId::SERVER, Channel::Unreliable, &[8u8; 10]),
        Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()))
    );
    assert_eq!(client.peer_stats(PeerId::SERVER).expect("local peer").messages_sent, 7);

    // After the 1-second window rolls over the queued frames are flushed and all 7 arrive.
    let ok = until2(&mut server, &mut client, &mut events, 4000, |events| {
        payloads_from(&events[0], peer, Channel::Unreliable).len() >= 7
    });
    let received = payloads_from(&events[0], peer, Channel::Unreliable);
    assert!(
        ok,
        "queued messages must be flushed after the rate window rolls over, got {}",
        received.len()
    );
    assert_eq!(received.len(), 7);
    let mut sorted = received;
    sorted.sort();
    assert_eq!(sorted, (1..=7u8).map(|tag| vec![tag; 10]).collect::<Vec<_>>());
    assert_eq!(client.peer_stats(PeerId::SERVER).expect("local peer").messages_sent, 7);
}

// ---------------------------------------------------------------------------------------------
// Minor 9 / plan 66 T4: unreliable reassembly still evicts the oldest assembly; reliable
// assemblies are pinned and an impossible continuation is an explicit channel error.
// ---------------------------------------------------------------------------------------------

#[test]
fn unreliable_reassembly_evicts_the_oldest_incomplete_message_over_the_wire() {
    let mut config = timed_config(20, 100, 3000);
    config.max_reassemblies = 1;
    let (mut server, addr) = bind_server(config);
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();

    // Fragment 0 of message 1 (2 fragments expected) on a best-effort channel.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            2,
            &[raw_frame(CH_UNRELIABLE, 0x01, 1, 0, 2, b"aaaa")],
        ),
    );
    std::thread::sleep(Duration::from_millis(10));
    server.poll(&mut events);
    assert!(events.is_empty(), "incomplete message must not deliver: {events:?}");

    // Fragment 0 of message 2 evicts the incomplete unreliable message 1 (max_reassemblies = 1).
    send_raw(
        &raw,
        &addr,
        &raw_data(
            3,
            &[raw_frame(CH_UNRELIABLE, 0x01, 2, 0, 2, b"bbbb")],
        ),
    );
    std::thread::sleep(Duration::from_millis(10));
    server.poll(&mut events);
    assert!(events.is_empty());

    // Fragment 1 of message 2 completes and is delivered.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            4,
            &[raw_frame(CH_UNRELIABLE, 0x01, 2, 1, 2, b"BBBB")],
        ),
    );
    std::thread::sleep(Duration::from_millis(10));
    server.poll(&mut events);
    let delivered = data_events(&events);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].1, Channel::Unreliable);
    assert_eq!(delivered[0].2, b"bbbbBBBB".to_vec());
    events.clear();
    let peer_stats = server.peer_stats(PeerId::new(1)).expect("peer alive");
    assert!(
        peer_stats.dropped >= 1,
        "the evicted assembly is accounted as dropped"
    );

    // Fragment 1 of the evicted message 1 can only start a new incomplete assembly.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            5,
            &[raw_frame(CH_UNRELIABLE, 0x01, 1, 1, 2, b"AAAA")],
        ),
    );
    std::thread::sleep(Duration::from_millis(10));
    server.poll(&mut events);
    assert!(
        events.is_empty(),
        "the evicted message must not be deliverable: {events:?}"
    );
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
}

#[test]
fn reliable_reassembly_is_pinned_and_reports_an_explicit_error_over_the_wire() {
    let mut config = timed_config(20, 100, 3000);
    config.max_reassemblies = 1;
    let (mut server, addr) = bind_server(config);
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();

    // Fragment 0 of reliable message 1: stored, its datagram is acknowledged.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            2,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0x01, 1, 0, 2, b"aaaa")],
        ),
    );
    std::thread::sleep(Duration::from_millis(10));
    server.poll(&mut events);
    assert!(events.is_empty(), "incomplete message must not deliver: {events:?}");

    // Plan 66 T4: the confirmed fragment of message 1 must not be evicted for message 2. With
    // `max_reassemblies = 1` the reliable assembly cannot be admitted any more, so the peer is
    // disconnected with an explicit channel error instead of silently stalling the stream.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            3,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0x01, 2, 0, 2, b"bbbb")],
        ),
    );
    std::thread::sleep(Duration::from_millis(10));
    server.poll(&mut events);
    assert_eq!(
        events,
        vec![NetEvent::Disconnected {
            peer: PeerId::new(1),
            reason: "fragment reassembly failed".to_owned(),
        }],
        "an impossible reliable reassembly must be an explicit channel error"
    );
    assert!(server.peers().is_empty());
}

// ---------------------------------------------------------------------------------------------
// Minor 10: repeated Connect refreshes the half-open entry; peer ids are reused after timeout.
// ---------------------------------------------------------------------------------------------

#[test]
fn repeated_connect_refreshes_half_open_and_ids_are_reused_after_timeout() {
    let mut config = timed_config(20, 100, 250);
    config.half_open_timeout_ms = 80;
    config.connect_retry_ms = 50;
    config.connect_rate_limit_pps = 100;
    let (mut server, addr) = bind_server(config.clone());

    // Repeated Connect [] keeps a half-open entry alive beyond half_open_timeout_ms without
    // ever emitting Connected.
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    raw.set_nonblocking(true).unwrap();
    let mut events = Vec::new();
    let mut seq = 0u32;
    let started = Instant::now();
    while started.elapsed().as_millis() < 300 {
        send_raw(&raw, &addr, &raw_header(1, seq, 0));
        seq += 1;
        std::thread::sleep(Duration::from_millis(40));
        server.poll(&mut events);
        assert!(events.is_empty(), "half-open must not emit events: {events:?}");
    }
    assert_eq!(server.half_open_len(), 1, "repeated Connect refreshes the entry");
    let started = Instant::now();
    while server.half_open_len() > 0 {
        server.poll(&mut events);
        assert!(started.elapsed().as_millis() < 1000, "half-open entry must expire");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(events.is_empty(), "expiry emits nothing: {events:?}");

    // A real client gets id 1, then drops silently; its id is reused for the next client, which
    // gets a clean channel state.
    let mut client1 = connect_client(&addr, config.clone());
    handshake(&mut server, &mut client1);
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
    drop(client1);
    let started = Instant::now();
    let mut timed_out = false;
    while !timed_out {
        events.clear();
        server.poll(&mut events);
        timed_out = events.iter().any(|event| {
            matches!(event, NetEvent::Disconnected { peer, reason }
                if *peer == PeerId::new(1) && reason == "timeout")
        });
        assert!(started.elapsed().as_millis() < 2000, "silent client must time out");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(server.peers().is_empty());

    let mut client2 = connect_client(&addr, config);
    handshake(&mut server, &mut client2);
    assert_eq!(
        server.peers(),
        vec![PeerId::new(1)],
        "peer id is reused after the timeout"
    );
    assert_eq!(client2.local_peer(), Some(PeerId::new(1)));
    let mut pair_events = [Vec::new(), Vec::new()];
    client2
        .send(PeerId::SERVER, Channel::ReliableOrdered, b"fresh")
        .unwrap();
    let ok = until2(&mut server, &mut client2, &mut pair_events, 2000, |events| {
        payloads_from(&events[0], PeerId::new(1), Channel::ReliableOrdered)
            .iter()
            .any(|payload| payload == b"fresh")
    });
    assert!(
        ok,
        "reused peer must accept a fresh ordered stream: {:?}",
        pair_events[0]
    );
}

// ---------------------------------------------------------------------------------------------
// Minor 11: a timed-out client does not reconnect automatically (documented behaviour).
// ---------------------------------------------------------------------------------------------

#[test]
fn client_does_not_reconnect_after_timeout() {
    let fake_server = UdpSocket::bind("127.0.0.1:0").expect("fake server");
    fake_server.set_nonblocking(true).unwrap();
    let server_addr = fake_server.local_addr().unwrap();
    let mut config = timed_config(20, 1000, 120);
    config.connect_retry_ms = 20;
    let mut client = UdpTransport::connect_with(&server_addr.to_string(), config).unwrap();

    // Retries keep arriving while Connecting.
    let mut connects = 0usize;
    let mut events = Vec::new();
    let started = Instant::now();
    let mut buf = [0u8; 128];
    while started.elapsed().as_millis() < 80 {
        client.poll(&mut events);
        while let Ok((len, _)) = fake_server.recv_from(&mut buf) {
            assert_eq!(len, 18, "Connect request has no tail");
            assert_eq!(buf[3] & 0x0F, 1, "Connect kind");
            connects += 1;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        connects >= 2,
        "client must retry Connect while connecting, got {connects}"
    );
    assert!(events.is_empty());
    assert_eq!(client.local_peer(), None);

    // The server stays silent: the client times out and stops retrying.
    let started = Instant::now();
    let mut timed_out = false;
    while !timed_out {
        client.poll(&mut events);
        timed_out = disconnect_reason(&events, PeerId::SERVER).as_deref() == Some("timeout");
        assert!(started.elapsed().as_millis() < 1000, "client must time out");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(!is_connected(&events));
    assert_eq!(client.peers(), Vec::<PeerId>::new());
    assert_eq!(
        client.send(PeerId::SERVER, Channel::Unreliable, b"x"),
        Err(TransportError::NotConnected(PeerId::SERVER))
    );
    events.clear();
    // Drain retries that were sent before the timeout fired.
    while fake_server.recv_from(&mut buf).is_ok() {}
    let started = Instant::now();
    while started.elapsed().as_millis() < 200 {
        client.poll(&mut events);
        assert!(
            fake_server.recv_from(&mut buf).is_err(),
            "client must not retry after the timeout"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(events.is_empty());
}

// ---------------------------------------------------------------------------------------------
// Minor 12: a frame error after partial delivery keeps the already delivered messages.
// ---------------------------------------------------------------------------------------------

#[test]
fn datagram_error_after_partial_delivery_still_reports_delivered_messages() {
    let mut config = timed_config(20, 100, 3000);
    config.max_ordered_messages = 1;
    let (mut server, addr) = bind_server(config);
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();

    // One datagram with three ReliableOrdered frames: message 0 is delivered, message 2 fills the
    // one-message reorder buffer and message 3 overflows it.
    let packet = raw_data(
        2,
        &[
            raw_frame(CH_RELIABLE_ORDERED, 0, 0, 0, 1, b"zero"),
            raw_frame(CH_RELIABLE_ORDERED, 0, 2, 0, 1, b"two"),
            raw_frame(CH_RELIABLE_ORDERED, 0, 3, 0, 1, b"three"),
        ],
    );
    send_raw(&raw, &addr, &packet);
    std::thread::sleep(Duration::from_millis(20));
    server.poll(&mut events);
    assert_eq!(
        events,
        vec![
            NetEvent::Data {
                peer: PeerId::new(1),
                channel: Channel::ReliableOrdered,
                payload: b"zero".to_vec(),
            },
            NetEvent::Disconnected {
                peer: PeerId::new(1),
                reason: "ordered buffer overflow".to_owned(),
            },
        ]
    );
    assert!(server.peers().is_empty());
}

#[test]
fn default_payload_limit_accepts_exact_limit_and_refuses_one_byte_over() {
    // Plan 53 N1: the transport limit is 32 * 1170 = 37440 bytes; the acceptance boundary
    // must be exact and the refusal must be a typed `PayloadTooLarge` error.
    let (mut server, addr) = bind_server(fast_config());
    let mut client = connect_client(&addr, fast_config());
    handshake(&mut server, &mut client);
    assert_eq!(client.max_payload(), 37_440);
    let at_limit = vec![0u8; 37_440];
    assert!(
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, &at_limit)
            .is_ok(),
        "payload of exactly 37440 bytes must be accepted"
    );
    let over = vec![0u8; 37_441];
    assert_eq!(
        client.send(PeerId::SERVER, Channel::ReliableOrdered, &over),
        Err(TransportError::PayloadTooLarge {
            len: 37_441,
            max: 37_440,
        }),
        "one byte over the limit must be refused without sending"
    );
}
