//! Plan 66 T4: fragment delivery and whole-message delivery are different guarantees.
//!
//! With a real server and a raw socket that feeds fragments one datagram at a time:
//! * a delayed fragment still completes its ordered message, and the next ordered message
//!   buffered behind the hole is delivered right after it;
//! * a reliable assembly is kept while it makes progress (progress-based TTL), and a reliable
//!   assembly that stops progressing times out with an explicit channel error (`fragment
//!   reassembly timeout`) instead of silently dropping confirmed fragments;
//! * an unreliable assembly still expires silently and the peer stays connected;
//! * a reliable assembly that cannot be admitted within `max_reassembly_bytes` reports an
//!   explicit channel error (`fragment reassembly failed`).

mod common;

use std::net::UdpSocket;
use std::time::Duration;

use common::*;
use gwe_net::{Channel, NetEvent, PeerId, Transport};
use gwe_net_udp::TransportConfig;

const CH_UNRELIABLE: u8 = 0;
const CH_RELIABLE_UNORDERED: u8 = 2;
const CH_RELIABLE_ORDERED: u8 = 3;

fn fragments_config(ttl_ms: u64) -> TransportConfig {
    let mut config = timed_config(20, 1_000, 5_000);
    config.reassembly_ttl_ms = ttl_ms;
    config
}

fn poll_for(server: &mut gwe_net_udp::UdpTransport, events: &mut Vec<NetEvent>, ms: u64) {
    let started = std::time::Instant::now();
    while started.elapsed().as_millis() < ms as u128 {
        server.poll(events);
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn delayed_fragment_completes_ordered_message_and_next_message_delivers() {
    let (mut server, addr) = bind_server(fragments_config(2_000));
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();

    let frag = |index: u16, payload: &[u8]| raw_frame(CH_RELIABLE_ORDERED, 0x01, 0, index, 3, payload);
    // Message 0 (3 fragments): fragment 0 and 2 arrive, fragment 1 is delayed.
    send_raw(&raw, &addr, &raw_data(2, &[frag(0, b"AAA")]));
    send_raw(&raw, &addr, &raw_data(3, &[frag(2, b"CCC")]));
    // The next ordered message (id 1) arrives while message 0 is incomplete: buffered behind
    // the hole, it must not block or be lost.
    send_raw(
        &raw,
        &addr,
        &raw_data(4, &[raw_frame(CH_RELIABLE_ORDERED, 0, 1, 0, 1, b"next")]),
    );
    std::thread::sleep(Duration::from_millis(60));
    server.poll(&mut events);
    assert!(
        events.is_empty(),
        "nothing is deliverable while fragment 1 is missing: {events:?}"
    );
    // The delayed fragment arrives: message 0 completes and message 1 follows in order.
    send_raw(&raw, &addr, &raw_data(5, &[frag(1, b"BBB")]));
    let started = std::time::Instant::now();
    while data_events(&events).len() < 2 && started.elapsed().as_millis() < 1_000 {
        server.poll(&mut events);
        std::thread::sleep(Duration::from_millis(2));
    }
    let delivered = data_events(&events);
    assert_eq!(delivered.len(), 2, "both ordered messages delivered: {delivered:?}");
    assert_eq!(delivered[0].1, Channel::ReliableOrdered);
    assert_eq!(delivered[0].2, b"AAABBBCCC".to_vec());
    assert_eq!(delivered[1].1, Channel::ReliableOrdered);
    assert_eq!(delivered[1].2, b"next".to_vec());
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
}

#[test]
fn reliable_assembly_progress_refreshes_ttl_and_timeout_is_explicit() {
    // Progress keeps the reliable assembly alive past the TTL measured from its first fragment.
    let (mut server, addr) = bind_server(fragments_config(250));
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();
    let frag = |index: u16, payload: &[u8]| raw_frame(CH_RELIABLE_ORDERED, 0x01, 0, index, 3, payload);
    send_raw(&raw, &addr, &raw_data(2, &[frag(0, b"aa")]));
    poll_for(&mut server, &mut events, 20);
    std::thread::sleep(Duration::from_millis(150));
    // Progress at ~170 ms: the TTL restarts from here.
    send_raw(&raw, &addr, &raw_data(3, &[frag(1, b"bb")]));
    poll_for(&mut server, &mut events, 20);
    std::thread::sleep(Duration::from_millis(150));
    // ~340 ms after creation (beyond the 250 ms TTL from the first fragment) but only ~150 ms
    // after the last progress: the assembly is still alive.
    poll_for(&mut server, &mut events, 20);
    send_raw(&raw, &addr, &raw_data(4, &[frag(2, b"cc")]));
    poll_for(&mut server, &mut events, 60);
    let delivered = data_events(&events);
    assert_eq!(
        delivered.len(),
        1,
        "progress-based TTL keeps the reliable assembly alive: {events:?}"
    );
    assert_eq!(delivered[0].2, b"aabbcc".to_vec());
    assert_eq!(server.peers(), vec![PeerId::new(1)]);

    // Without progress the reliable assembly times out with an explicit channel error.
    let (mut server, addr) = bind_server(fragments_config(120));
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();
    let frag = |index: u16, payload: &[u8]| raw_frame(CH_RELIABLE_ORDERED, 0x01, 0, index, 2, payload);
    send_raw(&raw, &addr, &raw_data(2, &[frag(0, b"xx")]));
    poll_for(&mut server, &mut events, 30);
    assert!(events.is_empty(), "incomplete reliable message must not deliver");
    // Keep the peer alive with keep-alives while the assembly makes no progress.
    let started = std::time::Instant::now();
    let mut seq = 3u32;
    let mut timed_out = false;
    while started.elapsed().as_millis() < 800 && !timed_out {
        send_raw(&raw, &addr, &raw_header(3, seq, 0));
        seq += 1;
        std::thread::sleep(Duration::from_millis(30));
        server.poll(&mut events);
        timed_out = events.iter().any(|event| {
            matches!(event, NetEvent::Disconnected { peer, reason }
                if *peer == PeerId::new(1) && reason == "fragment reassembly timeout")
        });
    }
    assert!(
        timed_out,
        "a reliable assembly without progress must time out explicitly: {events:?}"
    );
    assert!(server.peers().is_empty());
}

#[test]
fn unreliable_assembly_expiry_is_silent_and_peer_survives() {
    let (mut server, addr) = bind_server(fragments_config(100));
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();
    // Best-effort fragmented message: only fragment 0 arrives.
    send_raw(
        &raw,
        &addr,
        &raw_data(2, &[raw_frame(CH_UNRELIABLE, 0x01, 0, 0, 2, b"xx")]),
    );
    poll_for(&mut server, &mut events, 30);
    assert!(events.is_empty());
    // Expiry after the TTL is silent and keeps the peer connected.
    std::thread::sleep(Duration::from_millis(150));
    poll_for(&mut server, &mut events, 40);
    assert!(
        events.is_empty(),
        "unreliable assembly expiry emits nothing: {events:?}"
    );
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
    // A later reliable message still arrives.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            3,
            &[raw_frame(CH_RELIABLE_ORDERED, 0, 0, 0, 1, b"after-expiry")],
        ),
    );
    let started = std::time::Instant::now();
    while data_events(&events).is_empty() && started.elapsed().as_millis() < 1_000 {
        server.poll(&mut events);
        std::thread::sleep(Duration::from_millis(2));
    }
    let delivered = data_events(&events);
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].2, b"after-expiry".to_vec());
}

#[test]
fn reliable_assembly_over_budget_is_an_explicit_channel_error() {
    let mut config = fragments_config(2_000);
    // Room for exactly one 2-fragment reliable message (2 * 1170 = 2340 reserved bytes).
    config.max_reassembly_bytes = 2 * 1170;
    let (mut server, addr) = bind_server(config);
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();
    send_raw(
        &raw,
        &addr,
        &raw_data(
            2,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0x01, 1, 0, 2, b"aaaa")],
        ),
    );
    poll_for(&mut server, &mut events, 30);
    assert!(events.is_empty());
    // The second reliable assembly does not fit the budget: the first one's confirmed fragment
    // is pinned, so instead of silently dropping it the channel reports an explicit error.
    send_raw(
        &raw,
        &addr,
        &raw_data(
            3,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0x01, 2, 0, 2, b"bbbb")],
        ),
    );
    let started = std::time::Instant::now();
    while !events
        .iter()
        .any(|event| matches!(event, NetEvent::Disconnected { .. }))
        && started.elapsed().as_millis() < 1_000
    {
        server.poll(&mut events);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        events,
        vec![NetEvent::Disconnected {
            peer: PeerId::new(1),
            reason: "fragment reassembly failed".to_owned(),
        }]
    );
    assert!(server.peers().is_empty());
    assert_eq!(server.half_open_len(), 0);
}
