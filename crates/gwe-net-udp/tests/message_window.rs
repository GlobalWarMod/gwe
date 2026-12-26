//! Plan 66 T5: a long gap between reliable messages must not turn a delayed message into a
//! "duplicate" on the receiver.
//!
//! * [`raw_receiver_accepts_a_delayed_message_behind_255_but_not_256_newer`]: the receiver's
//!   256-entry dedup window accepts message 0 after 255 newer messages and rejects it after
//!   256 (the boundary the sender-side message window below keeps unreachable).
//! * [`sender_message_window_admits_256_messages_and_refuses_the_257th`]: with a real client
//!   and server, 256 outstanding `ReliableUnordered` messages are accepted (the 257th fails
//!   with `send queue is full`), all 256 are delivered exactly once and the connection keeps
//!   working afterwards.

mod common;

use std::net::UdpSocket;
use std::time::Duration;

use common::*;
use gwe_net::{Channel, NetEvent, PeerId, Transport, TransportError};
use gwe_net_udp::{TransportConfig, SEND_QUEUE_FULL};

const CH_RELIABLE_UNORDERED: u8 = 2;

fn window_config() -> TransportConfig {
    timed_config(20, 1_000, 10_000)
}

/// Sends raw `ReliableUnordered` messages `1..=count` (one frame per datagram, seq `2..`) and
/// drains the server. Returns the message ids the server delivered.
fn raw_deliver_messages(
    server: &mut gwe_net_udp::UdpTransport,
    raw: &UdpSocket,
    addr: &str,
    count: u32,
    first_seq: u32,
) -> Vec<u32> {
    let mut events = Vec::new();
    for index in 0..count {
        let message_id = index + 1;
        let payload = seq_payload(message_id, 8, 0x77);
        send_raw(
            raw,
            addr,
            &raw_data(
                first_seq + index,
                &[raw_frame(CH_RELIABLE_UNORDERED, 0, message_id, 0, 1, &payload)],
            ),
        );
        if index % 16 == 15 {
            std::thread::sleep(Duration::from_millis(2));
            server.poll(&mut events);
        }
    }
    let started = std::time::Instant::now();
    while events.len() < count as usize && started.elapsed().as_millis() < 3_000 {
        std::thread::sleep(Duration::from_millis(2));
        server.poll(&mut events);
    }
    events
        .iter()
        .filter_map(|event| match event {
            NetEvent::Data { payload, .. } => Some(read_seq(payload)),
            _ => None,
        })
        .collect()
}

#[test]
fn raw_receiver_accepts_a_delayed_message_behind_255_newer_but_not_256() {
    // 255 newer messages: message 0 is still inside the 256-entry dedup window.
    let (mut server, addr) = bind_server(window_config());
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();
    let mut delivered = raw_deliver_messages(&mut server, &raw, &addr, 255, 2);
    assert_eq!(delivered.len(), 255, "messages 1..=255 must be delivered");
    // Now the delayed message 0 arrives (its datagram seq is independent of the message id).
    let payload = seq_payload(0, 8, 0x77);
    send_raw(
        &raw,
        &addr,
        &raw_data(
            257,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0, 0, 0, 1, &payload)],
        ),
    );
    let started = std::time::Instant::now();
    let mut zero_seen = false;
    while !zero_seen && started.elapsed().as_millis() < 1_000 {
        std::thread::sleep(Duration::from_millis(2));
        server.poll(&mut events);
        zero_seen = events.iter().any(|event| {
            matches!(event, NetEvent::Data { payload, .. } if read_seq(payload) == 0)
        });
    }
    assert!(
        zero_seen,
        "message 0 must be deliverable after 255 newer messages"
    );
    delivered.push(0);
    delivered.sort_unstable();
    assert_eq!(delivered, (0..=255).collect::<Vec<_>>());

    // 256 newer messages: message 0 has fallen out of the window and is treated as duplicate.
    // A conforming sender never produces this (its message window is 255 ids ahead).
    let (mut server, addr) = bind_server(window_config());
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw socket");
    let mut events = Vec::new();
    assert_eq!(raw_handshake(&mut server, &raw, &addr, &mut events), 1);
    events.clear();
    let delivered = raw_deliver_messages(&mut server, &raw, &addr, 256, 2);
    assert_eq!(delivered.len(), 256, "messages 1..=256 must be delivered");
    let dropped_before = server.stats().dropped;
    send_raw(
        &raw,
        &addr,
        &raw_data(
            258,
            &[raw_frame(CH_RELIABLE_UNORDERED, 0, 0, 0, 1, &seq_payload(0, 8, 0x77))],
        ),
    );
    let started = std::time::Instant::now();
    while started.elapsed().as_millis() < 60 {
        std::thread::sleep(Duration::from_millis(5));
        server.poll(&mut events);
    }
    assert!(
        !events.iter().any(|event| matches!(
            event,
            NetEvent::Data { payload, .. } if read_seq(payload) == 0
        )),
        "256 newer messages push message 0 out of the receiver window"
    );
    assert!(
        server.stats().dropped > dropped_before,
        "the out-of-window message is counted as dropped"
    );
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
}

#[test]
fn sender_message_window_admits_256_messages_and_refuses_the_257th() {
    let (mut server, addr) = bind_server(window_config());
    let mut client = connect_client(&addr, window_config());
    handshake(&mut server, &mut client);
    let peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];
    pump_for(&mut [&mut server, &mut client], &mut events, 150);

    for sequence in 0..256u32 {
        let payload = seq_payload(sequence, 8, 0x21);
        client
            .send(PeerId::SERVER, Channel::ReliableUnordered, &payload)
            .unwrap_or_else(|error| panic!("message {sequence} must be accepted: {error}"));
    }
    // The 257th message would sit 256 ids ahead of message 0 (still unacknowledged): refused
    // before consuming a message id.
    let before = client.peer_stats(PeerId::SERVER).expect("client peer");
    assert_eq!(
        client.send(PeerId::SERVER, Channel::ReliableUnordered, &seq_payload(256, 8, 0x21)),
        Err(TransportError::Other(SEND_QUEUE_FULL.to_owned()))
    );
    let after = client.peer_stats(PeerId::SERVER).expect("client peer");
    assert_eq!(after.messages_sent, before.messages_sent, "refusal has no side effects");

    // All 256 messages arrive exactly once (any order).
    let ok = until2(&mut server, &mut client, &mut events, 10_000, |events| {
        payloads_from(&events[0], peer, Channel::ReliableUnordered).len() >= 256
    });
    let received = payloads_from(&events[0], peer, Channel::ReliableUnordered);
    assert!(ok, "stalled at {} of 256 messages", received.len());
    assert_eq!(received.len(), 256, "no duplicates");
    let mut sequences: Vec<u32> = received.iter().map(|payload| read_seq(payload)).collect();
    sequences.sort_unstable();
    assert_eq!(sequences, (0..256).collect::<Vec<_>>());

    // Once the messages are acknowledged the window opens: the 257th message goes through.
    events = [Vec::new(), Vec::new()];
    let payload = seq_payload(256, 8, 0x21);
    let ok = until2(&mut server, &mut client, &mut events, 3_000, |_| false);
    let _ = ok;
    client
        .send(PeerId::SERVER, Channel::ReliableUnordered, &payload)
        .expect("message 256 must be accepted after acknowledgements");
    let ok = until2(&mut server, &mut client, &mut events, 5_000, |events| {
        payloads_from(&events[0], peer, Channel::ReliableUnordered)
            .iter()
            .any(|received| read_seq(received) == 256)
    });
    assert!(ok, "the message after the window must be delivered");
}
