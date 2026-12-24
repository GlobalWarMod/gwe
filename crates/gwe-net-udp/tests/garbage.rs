//! Hostile input: random bytes, malformed headers/frames and oversized datagrams must be dropped
//! without panicking, disconnecting peers or breaking a healthy connection.

mod common;

use std::net::UdpSocket;
use std::time::Duration;

use common::*;
use gwe_net::{Channel, NetEvent, PeerId, Transport};
use gwe_net_udp::UdpTransport;
use gwe_net::SplitMix64;

#[test]
fn random_and_malformed_datagrams_are_dropped_without_crashing() {
    let (mut server, addr) = bind_server(fast_config());
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut rng = SplitMix64::new(0x1234_5678_9ABC_DEF0);

    // 300 random datagrams of 0..1500 bytes, drained between small batches so the OS receive
    // buffer does not overflow before `poll` runs.
    let mut drained = Vec::new();
    for index in 0..300 {
        let size = (rng.next_u64() % 1500) as usize;
        let mut bytes = vec![0u8; size];
        for byte in bytes.iter_mut() {
            *byte = rng.next_u64() as u8;
        }
        send_raw(&raw, &addr, &bytes);
        if index % 10 == 9 {
            server.poll(&mut drained);
        }
    }
    assert!(drained.is_empty(), "garbage must not produce events: {drained:?}");

    // Targeted malformed packets.
    send_raw(&raw, &addr, &[]);
    send_raw(&raw, &addr, &[0u8; 17]);
    let mut bad_magic = raw_header(3, 0, 0);
    bad_magic[0] = b'X';
    send_raw(&raw, &addr, &bad_magic);
    let mut bad_version = raw_header(3, 0, 0);
    bad_version[2] = 9;
    send_raw(&raw, &addr, &bad_version);
    send_raw(&raw, &addr, &raw_header(9, 0, 0)); // unknown kind
    send_raw(&raw, &addr, &raw_header(3, 0, 1)); // frames on a KeepAlive
    send_raw(&raw, &addr, &raw_header(0, 0, 60_000)); // impossible frame count

    // Data packets with broken frames.
    let mut bad_channel = raw_header(0, 0, 1);
    bad_channel.extend_from_slice(&raw_frame(9, 0, 0, 0, 1, b"x"));
    send_raw(&raw, &addr, &bad_channel);

    let mut bad_flags = raw_header(0, 0, 1);
    bad_flags.extend_from_slice(&raw_frame(0, 0x80, 0, 0, 1, b"x"));
    send_raw(&raw, &addr, &bad_flags);

    let mut bad_fragment = raw_header(0, 0, 1);
    bad_fragment.extend_from_slice(&raw_frame(3, 0x01, 0, 2, 2, b"x"));
    send_raw(&raw, &addr, &bad_fragment);

    let mut zero_count = raw_header(0, 0, 1);
    zero_count.extend_from_slice(&raw_frame(3, 0x01, 0, 0, 0, b"x"));
    send_raw(&raw, &addr, &zero_count);

    let mut truncated = raw_header(0, 0, 1);
    let full = raw_frame(0, 0, 0, 0, 1, b"payload");
    truncated.extend_from_slice(&full[..full.len() - 3]);
    send_raw(&raw, &addr, &truncated);

    let mut trailing = raw_header(0, 0, 1);
    trailing.extend_from_slice(&raw_frame(0, 0, 0, 0, 1, b"x"));
    trailing.push(0xFF);
    send_raw(&raw, &addr, &trailing);

    // Valid header over an MTU-sized datagram.
    let mut oversized = raw_header(3, 0, 0);
    oversized.resize(1300, 0);
    send_raw(&raw, &addr, &oversized);

    // A well-formed Data packet from an address that never said Connect is ignored.
    let stray_data = raw_data(0, &[raw_frame(0, 0, 0, 0, 1, b"stray")]);
    send_raw(&raw, &addr, &stray_data);

    // A Connect with a malformed tail (3 bytes) from an unknown address is dropped.
    let mut bad_connect = raw_header(1, 0, 0);
    bad_connect.extend_from_slice(&[1, 2, 3]);
    send_raw(&raw, &addr, &bad_connect);

    // Give the socket time to queue everything, then drain the server.
    std::thread::sleep(Duration::from_millis(50));
    let mut events = Vec::new();
    for _ in 0..10 {
        server.poll(&mut events);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(events.is_empty(), "garbage must not produce events: {events:?}");
    assert!(server.peers().is_empty());
    assert_eq!(server.half_open_len(), 0, "no half-open entry from garbage");
    let dropped = server.stats().dropped;
    assert!(dropped >= 280, "garbage must be counted as dropped, got {dropped}");

    // A real client still connects and echoes.
    let mut client = connect_client(&addr, fast_config());
    handshake(&mut server, &mut client);
    let client_peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];
    let ping = pattern(64, 0x7E);
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, &ping)
        .unwrap();
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        payloads_from(&events[0], client_peer, Channel::ReliableOrdered).contains(&ping)
    });
    assert!(ok, "transport must stay healthy after garbage: {:?}", events[0]);
}

#[test]
fn connect_from_unknown_address_is_not_connected_until_confirmed() {
    let (mut server, addr) = bind_server(fast_config());
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");

    // Bare Connect: the server answers with ConnectAck and reserves a half-open slot, but must
    // not create a peer or emit Connected yet (spoofed source addresses cannot confirm).
    let mut events = Vec::new();
    let (assigned, ack_seq) = raw_connect(&mut server, &raw, &addr, 0, &mut events);
    assert_eq!(assigned, 1);
    assert_eq!(ack_seq, 0);
    assert!(events.is_empty(), "bare Connect must not emit Connected: {events:?}");
    assert!(server.peers().is_empty());
    assert_eq!(server.half_open_len(), 1);
    assert!(
        server.peer_stats(PeerId::new(1)).is_none(),
        "half-open entries have no peer state"
    );

    // Echoing the assigned id promotes the entry.
    let mut confirm = raw_header(1, 1, 0);
    confirm.extend_from_slice(&assigned.to_le_bytes());
    send_raw(&raw, &addr, &confirm);
    let started = std::time::Instant::now();
    while events.is_empty() {
        server.poll(&mut events);
        assert!(
            started.elapsed().as_millis() < 1000,
            "confirmation must promote the peer"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(events, vec![NetEvent::Connected { peer: PeerId::new(1) }]);
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
    assert_eq!(server.half_open_len(), 0);

    // A repeated confirmation (confirm-ack lost) is answered with another ConnectAck and does
    // not duplicate the Connected event.
    let mut confirm_again = raw_header(1, 2, 0);
    confirm_again.extend_from_slice(&assigned.to_le_bytes());
    send_raw(&raw, &addr, &confirm_again);
    std::thread::sleep(Duration::from_millis(15));
    events.clear();
    server.poll(&mut events);
    assert!(events.is_empty(), "confirm retry must not emit events: {events:?}");
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
}

#[test]
fn garbage_from_a_connected_peer_does_not_disconnect_it() {
    let (mut server, addr) = bind_server(fast_config());
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");

    // Handshake by hand: Connect, ConnectAck, confirm. The server assigns peer 1 and its recv_ack
    // for the peer is the confirm seq (1), so the first Data packet uses seq 2.
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    assert_eq!(events, vec![NetEvent::Connected { peer: PeerId::new(1) }]);
    events.clear();

    // Malformed datagrams from the same address.
    send_raw(&raw, &addr, b"not a packet");
    let mut bad_fragment = raw_header(0, 2, 1);
    bad_fragment.extend_from_slice(&raw_frame(3, 0x01, 0, 7, 2, b"x"));
    send_raw(&raw, &addr, &bad_fragment);
    let mut oversized = raw_header(0, 3, 0);
    oversized.resize(1400, 0);
    send_raw(&raw, &addr, &oversized);
    std::thread::sleep(Duration::from_millis(30));
    server.poll(&mut events);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, NetEvent::Disconnected { .. })),
        "malformed datagrams must not disconnect a peer: {events:?}"
    );
    assert!(events.is_empty());
    assert!(server.stats().dropped >= 3);

    // A valid Data packet from the same peer still works.
    let valid = raw_data(
        2,
        &[raw_frame(
            Channel::ReliableUnordered.as_u8(),
            0,
            0,
            0,
            1,
            b"raw-frame",
        )],
    );
    send_raw(&raw, &addr, &valid);
    std::thread::sleep(Duration::from_millis(20));
    events.clear();
    server.poll(&mut events);
    assert_eq!(
        events,
        vec![NetEvent::Data {
            peer: PeerId::new(1),
            channel: Channel::ReliableUnordered,
            payload: b"raw-frame".to_vec(),
        }]
    );

    // Replaying the same datagram (duplicate seq) must not deliver the frame twice.
    send_raw(&raw, &addr, &valid);
    std::thread::sleep(Duration::from_millis(20));
    events.clear();
    server.poll(&mut events);
    assert!(events.is_empty(), "duplicate datagram must be ignored: {events:?}");
}

#[test]
fn rate_limit_drops_excess_packets_without_disconnect() {
    let mut config = timed_config(20, 1000, 3000);
    config.rate_limit_pps = 5;
    let (mut server, addr) = bind_server(config);
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    assert_eq!(events, vec![NetEvent::Connected { peer: PeerId::new(1) }]);

    // 20 keep-alives in the same second: only 5 may be accepted.
    for seq in 2..22u32 {
        send_raw(&raw, &addr, &raw_header(3, seq, 0));
    }
    std::thread::sleep(Duration::from_millis(30));
    events.clear();
    server.poll(&mut events);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, NetEvent::Disconnected { .. })),
        "rate limit must not disconnect the peer"
    );
    let peer_stats = server.peer_stats(PeerId::new(1)).expect("peer exists");
    assert!(
        peer_stats.dropped >= 10,
        "excess packets must be dropped, got {}",
        peer_stats.dropped
    );
    assert!(peer_stats.dropped <= 20);
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
}

#[test]
fn connect_rejected_when_server_is_full() {
    let mut config = timed_config(20, 100, 400);
    config.max_peers = 1;
    let (mut server, addr) = bind_server(config);
    // First peer takes the only slot.
    let mut client = UdpTransport::connect_with(&addr, timed_config(20, 100, 400)).unwrap();
    handshake(&mut server, &mut client);
    assert_eq!(server.peers().len(), 1);

    // A second address keeps retrying Connect: the server drops every request and stays at 1 peer.
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    for seq in 0..10u32 {
        send_raw(&raw, &addr, &raw_header(1, seq, 0));
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut events = Vec::new();
    server.poll(&mut events);
    assert_eq!(server.peers().len(), 1);
    assert_eq!(server.half_open_len(), 0, "capacity is shared with connected peers");
    assert!(
        !events.iter().any(|event| matches!(event, NetEvent::Connected { .. })),
        "the server is full: {events:?}"
    );
    assert!(server.stats().dropped >= 5);
}
