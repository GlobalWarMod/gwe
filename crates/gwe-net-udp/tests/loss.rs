//! Packet-loss injection: 10% of outgoing client datagrams are dropped by the simulated link.
//! Reliable channels must still deliver everything exactly once and in order; the unreliable
//! channel is allowed to lose messages.

mod common;

use common::*;
use gwe_net::{Channel, PeerId, Transport};
use gwe_net_udp::{LinkFaults, TransportConfig};

fn lossy_config(loss: f32, seed: u64) -> TransportConfig {
    let mut config = timed_config(20, 80, 1500);
    config.faults = LinkFaults::new().with_loss(loss).with_seed(seed);
    config
}

#[test]
fn reliable_channels_survive_ten_percent_loss() {
    let (mut server, addr) = bind_server(timed_config(20, 80, 1500));
    let mut client = connect_client(&addr, lossy_config(0.10, 0x00C0_FFEE));
    handshake(&mut server, &mut client);
    let client_peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];

    // 1. ReliableOrdered: 200 messages of 32 bytes, strictly in order, exactly once.
    let messages = 200u32;
    for sequence in 0..messages {
        let payload = seq_payload(sequence, 32, 0x11);
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
            .unwrap();
    }
    let ok = until2(&mut server, &mut client, &mut events, 6000, |events| {
        payloads_from(&events[0], client_peer, Channel::ReliableOrdered).len() >= messages as usize
    });
    let ordered = payloads_from(&events[0], client_peer, Channel::ReliableOrdered);
    assert!(
        ok,
        "reliable ordered delivery stalled at {} of {messages} messages",
        ordered.len()
    );
    assert_eq!(ordered.len(), messages as usize, "no losses and no duplicates");
    let sequences: Vec<u32> = ordered.iter().map(|payload| read_seq(payload)).collect();
    assert_eq!(sequences, (0..messages).collect::<Vec<_>>(), "strict send order");

    // 2. ReliableUnordered: 200 messages, all delivered, no duplicates (any order).
    events = [Vec::new(), Vec::new()];
    for sequence in 0..messages {
        let payload = seq_payload(sequence, 32, 0x22);
        client
            .send(PeerId::SERVER, Channel::ReliableUnordered, &payload)
            .unwrap();
    }
    let ok = until2(&mut server, &mut client, &mut events, 6000, |events| {
        payloads_from(&events[0], client_peer, Channel::ReliableUnordered).len() >= messages as usize
    });
    let unordered = payloads_from(&events[0], client_peer, Channel::ReliableUnordered);
    assert!(
        ok,
        "reliable unordered delivery stalled at {} of {messages} messages",
        unordered.len()
    );
    assert_eq!(unordered.len(), messages as usize, "duplicates must be removed");
    let mut sequences: Vec<u32> = unordered.iter().map(|payload| read_seq(payload)).collect();
    sequences.sort_unstable();
    assert_eq!(sequences, (0..messages).collect::<Vec<_>>());

    // 3. Unreliable: no retransmission, so ~10% of the 200 messages are lost.
    events = [Vec::new(), Vec::new()];
    for sequence in 0..messages {
        let payload = seq_payload(sequence, 32, 0x33);
        client
            .send(PeerId::SERVER, Channel::Unreliable, &payload)
            .unwrap();
    }
    let ok = until2(&mut server, &mut client, &mut events, 300, |events| {
        payloads_from(&events[0], client_peer, Channel::Unreliable).len() >= messages as usize
    });
    let unreliable = payloads_from(&events[0], client_peer, Channel::Unreliable);
    assert!(
        !ok && unreliable.len() < messages as usize,
        "unreliable channel must lose messages at 10% loss, got {}",
        unreliable.len()
    );
    assert!(
        unreliable.len() > 100,
        "most unreliable messages should still arrive, got {}",
        unreliable.len()
    );

    let client_stats = client.stats();
    let server_stats = server.stats();
    let peer_stats = server.peer_stats(client_peer).unwrap_or_default();
    println!(
        "10% loss: client packets_sent={} retransmits={} dropped={} rtt={:.1}ms; \
         server packets_recv={} dropped={} messages_recv={}",
        client_stats.packets_sent,
        client_stats.retransmits,
        client_stats.dropped,
        client_stats.rtt_ms_estimate,
        server_stats.packets_recv,
        server_stats.dropped,
        peer_stats.messages_recv
    );
    assert!(client_stats.retransmits > 0, "loss must trigger retransmissions");
    assert!(client_stats.dropped > 0, "simulated loss is counted as dropped");
    let ratio = client_stats.retransmits as f64 / client_stats.packets_sent.max(1) as f64;
    assert!(
        ratio < 0.6,
        "retransmit ratio {ratio:.2} is unreasonably high"
    );
    println!(
        "10% loss: retransmit ratio = {:.1}% ({} of {} sent datagrams)",
        ratio * 100.0,
        client_stats.retransmits,
        client_stats.packets_sent
    );
}

#[test]
fn damaged_fragment_stream_still_delivers_exactly_once() {
    // 10% loss + reordering spread + duplicate copies on a multi-KB message: fragments arrive out
    // of order, some are duplicated and some are retransmitted; reassembly must produce the exact
    // message once.
    let mut client_config = timed_config(20, 80, 1500);
    client_config.faults = LinkFaults::new()
        .with_loss(0.10)
        .with_delay(0, 6)
        .with_duplicate(0.15)
        .with_seed(0x5EED_1234);
    let (mut server, addr) = bind_server(timed_config(20, 80, 1500));
    let mut client = connect_client(&addr, client_config);
    handshake(&mut server, &mut client);
    let client_peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];

    let big = pattern(9000, 7);
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, &big)
        .unwrap();
    let small = seq_payload(1, 64, 0x44);
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, &small)
        .unwrap();

    let ok = until2(&mut server, &mut client, &mut events, 6000, |events| {
        payloads_from(&events[0], client_peer, Channel::ReliableOrdered).len() >= 2
    });
    assert!(ok, "fragmented reliable message did not arrive under loss");
    let received = payloads_from(&events[0], client_peer, Channel::ReliableOrdered);
    assert_eq!(received.len(), 2, "exactly once, no duplicate reassemblies");
    assert_eq!(received[0], big);
    assert_eq!(received[1], small);
}
