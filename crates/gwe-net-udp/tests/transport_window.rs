//! Plan 66 T3: the acknowledgement window (one datagram plus a 32-bit bitmap) must cover an
//! entire reliable send burst, so a burst that fits through the sender window never produces
//! retransmissions on a lossless link.
//!
//! Every case runs on real loopback sockets with 1000-byte reliable messages (one frame per
//! datagram: 18-byte packet header + 8-byte frame header + 1000 payload = 1026 bytes). The whole
//! burst is sent before the server polls (the model of plan 66 T3); afterwards several RTOs run
//! to count every retransmission the burst would have caused.

mod common;

use std::time::Duration;

use common::*;
use gwe_net::{Channel, PeerId, Transport};
use gwe_net_udp::TransportConfig;

fn burst_config() -> TransportConfig {
    // Short RTO (20 ms base → 100 ms without an RTT sample), no idle keep-alive noise.
    timed_config(20, 5_000, 10_000)
}

/// Sends `count` 1000-byte ReliableOrdered messages back to back (before polling), drains them,
/// gives retransmissions several RTOs to fire, and returns `(retransmits, datagrams_sent)`.
fn burst(count: u32) -> (u64, u64) {
    let (mut server, addr) = bind_server(burst_config());
    let mut client = connect_client(&addr, burst_config());
    handshake(&mut server, &mut client);
    let peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];
    // Let handshake stragglers drain.
    pump_for(&mut [&mut server, &mut client], &mut events, 150);

    let before = client.stats();
    for sequence in 0..count {
        let payload = seq_payload(sequence, 1000, 0x42);
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
            .expect("burst send");
    }
    // Let the whole burst reach the server's socket before its first poll, so the burst arrives
    // between two polls (the model of plan 66 T3).
    std::thread::sleep(Duration::from_millis(20));
    let ok = until2(&mut server, &mut client, &mut events, 10_000, |events| {
        payloads_from(&events[0], peer, Channel::ReliableOrdered).len() >= count as usize
    });
    assert!(
        ok,
        "burst of {count} stalled at {} messages",
        payloads_from(&events[0], peer, Channel::ReliableOrdered).len()
    );
    // Several RTOs with empty application queues: any retransmission the burst caused shows up.
    pump_for(&mut [&mut server, &mut client], &mut events, 400);
    let delivered = payloads_from(&events[0], peer, Channel::ReliableOrdered);
    assert_eq!(
        delivered.len(),
        count as usize,
        "no duplicates for a burst of {count}"
    );
    let after = client.stats();
    let retransmits = after.retransmits - before.retransmits;
    let sent = after.packets_sent - before.packets_sent;
    println!("burst {count}: datagrams_sent={sent} retransmits={retransmits}");
    (retransmits, sent)
}

#[test]
fn burst_of_33_has_no_retransmits() {
    assert_eq!(burst(33).0, 0);
}

#[test]
fn burst_of_34_has_no_retransmits() {
    assert_eq!(burst(34).0, 0);
}

#[test]
fn burst_of_37_has_no_retransmits() {
    assert_eq!(burst(37).0, 0);
}

#[test]
fn burst_of_122_has_no_retransmits() {
    assert_eq!(burst(122).0, 0);
}

#[test]
fn window_drains_after_withheld_acks_over_several_rto() {
    let config = burst_config();
    let (mut server, addr) = bind_server(config);
    let relay = TestRelay::start(addr.parse().expect("server addr"));
    let mut client = connect_client(&relay.addr.to_string(), config);
    handshake(&mut server, &mut client);
    let peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];
    pump_for(&mut [&mut server, &mut client], &mut events, 150);

    // Withhold every server -> client datagram (the acknowledgements): the reliable datagram
    // window fills up and stays full while the RTOs run.
    relay
        .hold_s2c
        .store(true, std::sync::atomic::Ordering::SeqCst);
    for sequence in 0..122u32 {
        let payload = seq_payload(sequence, 1000, 0x42);
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
            .expect("burst send");
    }
    // Several RTOs with the window full: only the first window (32 datagrams) reaches the
    // server; the remaining 90 messages wait for acknowledgements in the queue.
    let started = std::time::Instant::now();
    while started.elapsed().as_millis() < 500 {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        std::thread::sleep(Duration::from_millis(2));
    }
    let delivered_while_held = payloads_from(&events[0], peer, Channel::ReliableOrdered).len();
    assert_eq!(
        delivered_while_held, 32,
        "exactly the reliable datagram window reaches the server while ACKs are withheld"
    );
    let retransmits_while_held = client.stats().retransmits;
    assert!(
        retransmits_while_held > 0,
        "in-flight datagrams are retried under the same sequence number while ACKs are held"
    );

    // Application-level confirmation: release the ACKs; the window drains completely.
    relay
        .hold_s2c
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let ok = until2(&mut server, &mut client, &mut events, 10_000, |events| {
        payloads_from(&events[0], peer, Channel::ReliableOrdered).len() >= 122
    });
    assert!(ok, "the window did not drain after the ACKs were released");
    let delivered = payloads_from(&events[0], peer, Channel::ReliableOrdered);
    assert_eq!(delivered.len(), 122, "every message delivered exactly once");
    // A quiet window of several RTOs: the drained window produces no further retransmissions.
    let before_quiet = client.stats().retransmits;
    pump_for(&mut [&mut server, &mut client], &mut events, 600);
    assert_eq!(
        client.stats().retransmits,
        before_quiet,
        "nothing is left in flight once the window drained"
    );
    assert_eq!(server.peers(), vec![peer]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    println!(
        "window drain: retransmits while ACKs withheld={retransmits_while_held}, \
         retransmits after drain={}",
        client.stats().retransmits
    );
}

#[test]
fn burst_of_122_keeps_queues_empty_and_connection_alive() {
    let (mut server, addr) = bind_server(burst_config());
    let mut client = connect_client(&addr, burst_config());
    handshake(&mut server, &mut client);
    let peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];
    pump_for(&mut [&mut server, &mut client], &mut events, 150);

    for sequence in 0..122u32 {
        let payload = seq_payload(sequence, 1000, 0x42);
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
            .unwrap();
    }
    let ok = until2(&mut server, &mut client, &mut events, 10_000, |events| {
        payloads_from(&events[0], peer, Channel::ReliableOrdered).len() >= 122
    });
    assert!(ok);
    // After the application-level confirmation, a quiet window of several RTOs must see no
    // further retransmissions and both peers stay connected with empty queues.
    let before_quiet = client.stats();
    pump_for(&mut [&mut server, &mut client], &mut events, 500);
    let after_quiet = client.stats();
    assert_eq!(
        after_quiet.retransmits, before_quiet.retransmits,
        "no retransmissions once the server confirmed every message"
    );
    assert_eq!(server.peers(), vec![peer]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
}
