//! Plan 66 T2: a connection must never be considered established on one side only.
//!
//! * [`handshake_survives_loss_of_each_stage_with_slow_polling`]: through a relay that drops the
//!   initial `Connect`, the first preliminary `ConnectAck`, the first `Connect [id]` confirmation
//!   and the first confirming `ConnectAck` (each independently, exactly once) while both peers
//!   are polled every 130 ms (> the 100 ms connect retry), the handshake still completes once on
//!   both ends, the half-open slot is released and data flows afterwards.
//! * [`handshake_completes_under_lossy_reordered_link_with_slow_polling`]: 35% loss, reordering
//!   delay and duplicates in both directions.
//! * [`client_keeps_confirming_until_the_server_confirms_promotion`]: duplicate/reordered
//!   preliminary `ConnectAck`s with fresh server sequence numbers never complete the handshake;
//!   only an acknowledgement naming a `Connect [assigned]` datagram does.

mod common;

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use common::*;
use gwe_net::{Channel, NetEvent, PeerId, Transport};
use gwe_net_udp::{LinkFaults, TransportConfig, UdpTransport};

fn slow_config() -> TransportConfig {
    // connect_retry_ms defaults to 100; peers are polled every 130 ms.
    TransportConfig::new().with_timeouts(100, 1_000, 5_000)
}

fn count_connected(events: &[NetEvent]) -> usize {
    events
        .iter()
        .filter(|event| matches!(event, NetEvent::Connected { .. }))
        .count()
}

/// Polls both peers every 130 ms (slower than the 100 ms connect retry) until both emitted
/// `Connected` or `deadline_ms` elapsed.
fn slow_handshake(
    server: &mut UdpTransport,
    client: &mut UdpTransport,
    events: &mut [Vec<NetEvent>; 2],
    deadline_ms: u64,
) -> bool {
    let started = Instant::now();
    loop {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        if is_connected(&events[0]) && is_connected(&events[1]) {
            return true;
        }
        if started.elapsed().as_millis() as u64 >= deadline_ms {
            return false;
        }
        std::thread::sleep(Duration::from_millis(130));
    }
}

#[test]
fn handshake_survives_loss_of_each_stage_with_slow_polling() {
    let config = slow_config();
    let (mut server, server_addr) = bind_server(config);
    let relay = TestRelay::start(server_addr.parse::<SocketAddr>().expect("server addr"));
    // Independently lose each handshake stage exactly once.
    relay.drop_bare_connect_once.store(true, std::sync::atomic::Ordering::SeqCst);
    relay.drop_preliminary_ack_once.store(true, std::sync::atomic::Ordering::SeqCst);
    relay.drop_confirm_once.store(true, std::sync::atomic::Ordering::SeqCst);
    relay.drop_confirm_ack_once.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut client = UdpTransport::connect_with(&relay.addr.to_string(), config)
        .expect("connect client");

    let mut events = [Vec::new(), Vec::new()];
    let ok = slow_handshake(&mut server, &mut client, &mut events, 15_000);
    assert!(
        ok,
        "handshake stalled after stage losses: server {:?} client {:?}",
        events[0], events[1]
    );
    // Every stage filter fired: each of the four handshake datagrams was dropped exactly once.
    assert!(
        !relay
            .drop_bare_connect_once
            .load(std::sync::atomic::Ordering::SeqCst),
        "the initial Connect was not dropped"
    );
    assert!(
        !relay
            .drop_preliminary_ack_once
            .load(std::sync::atomic::Ordering::SeqCst),
        "the first preliminary ConnectAck was not dropped"
    );
    assert!(
        !relay
            .drop_confirm_once
            .load(std::sync::atomic::Ordering::SeqCst),
        "the first Connect [id] was not dropped"
    );
    assert!(
        !relay
            .drop_confirm_ack_once
            .load(std::sync::atomic::Ordering::SeqCst),
        "the first confirming ConnectAck was not dropped"
    );
    assert_eq!(count_connected(&events[0]), 1, "server Connected exactly once");
    assert_eq!(count_connected(&events[1]), 1, "client Connected exactly once");
    let peer = first_peer(&events[0]);
    assert_eq!(server.peers(), vec![peer]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    assert_eq!(client.local_peer(), Some(peer));
    assert_eq!(
        server.half_open_len(),
        0,
        "the temporary half-open slot must be released"
    );
    assert!(
        !events[0]
            .iter()
            .chain(events[1].iter())
            .any(|event| matches!(event, NetEvent::Disconnected { .. })),
        "nobody may be disconnected: {:?}",
        events
    );

    // Data flows in both directions after the handshake.
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, b"ping-after")
        .unwrap();
    let ok = until2(&mut server, &mut client, &mut events, 3_000, |events| {
        payloads_from(&events[0], peer, Channel::ReliableOrdered)
            .iter()
            .any(|payload| payload == b"ping-after")
    });
    assert!(ok, "client -> server exchange after the handshake failed");
    server
        .send(peer, Channel::ReliableOrdered, b"pong-after")
        .unwrap();
    let ok = until2(&mut server, &mut client, &mut events, 3_000, |events| {
        payloads_from(&events[1], PeerId::SERVER, Channel::ReliableOrdered)
            .iter()
            .any(|payload| payload == b"pong-after")
    });
    assert!(ok, "server -> client exchange after the handshake failed");
}

#[test]
fn handshake_completes_under_lossy_reordered_link_with_slow_polling() {
    let mut config = slow_config();
    config.faults = LinkFaults::new()
        .with_loss(0.35)
        .with_delay(0, 8)
        .with_duplicate(0.2)
        .with_seed(0x6613_0002);
    let (mut server, addr) = bind_server(config);
    // Client gets a different seed so both directions lose independently.
    let mut client_config = config;
    client_config.faults.seed = 0x6613_0003;
    let mut client = connect_client(&addr, client_config);

    let mut events = [Vec::new(), Vec::new()];
    let ok = slow_handshake(&mut server, &mut client, &mut events, 20_000);
    assert!(
        ok,
        "handshake stalled on a lossy/reordered link: server {:?} client {:?}",
        events[0], events[1]
    );
    assert_eq!(count_connected(&events[0]), 1, "server Connected once");
    assert_eq!(count_connected(&events[1]), 1, "client Connected once");
    let peer = first_peer(&events[0]);
    assert_eq!(server.peers(), vec![peer]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    assert_eq!(client.local_peer(), Some(peer));
    assert_eq!(server.half_open_len(), 0);
}

fn connect_ack(seq: u32, ack: u32, assigned: u16) -> Vec<u8> {
    let mut bytes = raw_header(2, seq, 0);
    bytes[8..12].copy_from_slice(&ack.to_le_bytes());
    bytes.extend_from_slice(&assigned.to_le_bytes());
    bytes
}

/// Waits up to `deadline_ms` for one datagram on a non-blocking raw socket.
fn wait_raw(socket: &UdpSocket, deadline_ms: u64) -> Option<(Vec<u8>, SocketAddr)> {
    let started = Instant::now();
    let mut buf = [0u8; 256];
    loop {
        match socket.recv_from(&mut buf) {
            Ok((len, from)) => return Some((buf[..len].to_vec(), from)),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if started.elapsed().as_millis() as u64 >= deadline_ms {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return None,
        }
    }
}

#[test]
fn client_keeps_confirming_until_the_server_confirms_promotion() {
    let fake_server = UdpSocket::bind("127.0.0.1:0").expect("fake server socket");
    fake_server.set_nonblocking(true).unwrap();
    let server_addr = fake_server.local_addr().unwrap();
    let mut config = slow_config();
    config.connect_retry_ms = 100;
    let mut client = UdpTransport::connect_with(&server_addr.to_string(), config).unwrap();
    let mut events = Vec::new();
    let mut buf = [0u8; 128];

    let (_, target) = wait_raw(&fake_server, 1_000).expect("initial Connect");
    let mut server_seq = 0u32;
    let mut preliminary_answers = 0usize;
    let mut confirm_seqs: Vec<u32> = Vec::new();
    let started = Instant::now();
    // Slow polling: every 130 ms the client keeps retrying; the fake server answers every
    // request with preliminary ConnectAcks (ack == 0) with fresh server sequence numbers,
    // including duplicates of the preliminary answer while the client is Confirming.
    while confirm_seqs.len() < 3 && started.elapsed().as_millis() < 6_000 {
        client.poll(&mut events);
        assert!(
            events.is_empty(),
            "preliminary ConnectAcks must never complete the handshake: {events:?}"
        );
        while let Ok((len, from)) = fake_server.recv_from(&mut buf) {
            let bytes = buf[..len].to_vec();
            assert_eq!(from, target);
            let kind = bytes[3] & 0x0F;
            assert_eq!(kind, 1, "client sends Connect / Connect [id]");
            let assigned = 7u16;
            if bytes.len() == 20 {
                let seq = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
                assert_eq!(&bytes[18..20], &assigned.to_le_bytes());
                confirm_seqs.push(seq);
            }
            // Preliminary answers only: `ack == 0` never names a Connect [id].
            let _ = fake_server.send_to(&connect_ack(server_seq, 0, assigned), target);
            server_seq += 1;
            if bytes.len() == 20 {
                // A duplicated/reordered preliminary answer with yet another server number.
                let _ = fake_server.send_to(&connect_ack(server_seq, 0, assigned), target);
                server_seq += 1;
                preliminary_answers += 1;
            }
        }
        std::thread::sleep(Duration::from_millis(130));
    }
    assert!(
        confirm_seqs.len() >= 3,
        "client must keep retrying Connect [id], saw {} confirmations",
        confirm_seqs.len()
    );
    assert!(preliminary_answers >= 3);
    assert_eq!(client.local_peer(), Some(PeerId::new(7)));
    assert_eq!(client.peers(), Vec::<PeerId>::new());
    assert!(events.is_empty());

    // The confirming answer acknowledges the *first* Connect [id] datagram (late but valid).
    let _ = fake_server.send_to(&connect_ack(server_seq, confirm_seqs[0], 7), target);
    server_seq += 1;
    std::thread::sleep(Duration::from_millis(130));
    client.poll(&mut events);
    assert_eq!(events, vec![NetEvent::Connected { peer: PeerId::SERVER }]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    events.clear();

    // Duplicated/reordered confirming answers never emit a second Connected.
    let _ = fake_server.send_to(&connect_ack(server_seq, confirm_seqs[0], 7), target);
    let _ = fake_server.send_to(&connect_ack(server_seq + 1, confirm_seqs[1], 7), target);
    std::thread::sleep(Duration::from_millis(130));
    client.poll(&mut events);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, NetEvent::Connected { .. })),
        "no second Connected: {events:?}"
    );
}
