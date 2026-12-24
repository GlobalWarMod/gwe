//! Reordering and duplication injection: outgoing client datagrams get a random 0..=12 ms delay
//! and are duplicated with 25% probability. Ordering/dedup/staleness guarantees are checked.

mod common;

use common::*;
use gwe_net::{Channel, PeerId, Transport};
use gwe_net_udp::LinkFaults;

fn reorder_config() -> gwe_net_udp::TransportConfig {
    let mut config = timed_config(25, 80, 1500);
    config.faults = LinkFaults::new()
        .with_delay(0, 12)
        .with_duplicate(0.25)
        .with_seed(0x00BE_EF01);
    config
}

#[test]
fn reorder_and_duplicates_preserve_echo_and_channel_semantics() {
    let (mut server, addr) = bind_server(timed_config(25, 80, 1500));
    let mut client = connect_client(&addr, reorder_config());
    handshake(&mut server, &mut client);
    let client_peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];
    let messages = 48u32;

    // ReliableOrdered: all 48 messages, strictly in order, exactly once.
    for sequence in 0..messages {
        let payload = seq_payload(sequence, 24, 0x51);
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
            .unwrap();
    }
    let ok = until2(&mut server, &mut client, &mut events, 4000, |events| {
        payloads_from(&events[0], client_peer, Channel::ReliableOrdered).len() >= messages as usize
    });
    let ordered = payloads_from(&events[0], client_peer, Channel::ReliableOrdered);
    assert!(ok, "reliable ordered stalled at {} of {messages}", ordered.len());
    assert_eq!(ordered.len(), messages as usize);
    let sequences: Vec<u32> = ordered.iter().map(|payload| read_seq(payload)).collect();
    assert_eq!(sequences, (0..messages).collect::<Vec<_>>(), "strict order under reordering");

    // ReliableUnordered: all 48 messages, no duplicates, order free.
    events = [Vec::new(), Vec::new()];
    for sequence in 0..messages {
        let payload = seq_payload(sequence, 24, 0x52);
        client
            .send(PeerId::SERVER, Channel::ReliableUnordered, &payload)
            .unwrap();
    }
    let ok = until2(&mut server, &mut client, &mut events, 4000, |events| {
        payloads_from(&events[0], client_peer, Channel::ReliableUnordered).len() >= messages as usize
    });
    let unordered = payloads_from(&events[0], client_peer, Channel::ReliableUnordered);
    assert!(ok, "reliable unordered stalled at {} of {messages}", unordered.len());
    assert_eq!(unordered.len(), messages as usize, "duplicates removed");
    let mut sequences: Vec<u32> = unordered.iter().map(|payload| read_seq(payload)).collect();
    sequences.sort_unstable();
    assert_eq!(sequences, (0..messages).collect::<Vec<_>>());

    // UnreliableSequenced: every delivered message is strictly newer than the previous one, so
    // stale (reordered/duplicated) copies are dropped.
    events = [Vec::new(), Vec::new()];
    for sequence in 0..messages {
        let payload = seq_payload(sequence, 24, 0x53);
        client
            .send(PeerId::SERVER, Channel::UnreliableSequenced, &payload)
            .unwrap();
    }
    let _ = until_quiet2(&mut server, &mut client, &mut events, 120, 4000);
    let sequenced = payloads_from(&events[0], client_peer, Channel::UnreliableSequenced);
    // With reordering, some late packets are stale and dropped; everything else arrives in order.
    assert!(!sequenced.is_empty(), "sequenced channel must deliver something");
    assert!(sequenced.len() <= messages as usize);
    let sequences: Vec<u32> = sequenced.iter().map(|payload| read_seq(payload)).collect();
    assert!(
        sequences.windows(2).all(|pair| pair[0] < pair[1]),
        "sequenced channel must be strictly increasing: {sequences:?}"
    );

    // Unreliable: may deliver duplicates and out-of-order, but never panics and every byte is from
    // the sent set.
    events = [Vec::new(), Vec::new()];
    for sequence in 0..messages {
        let payload = seq_payload(sequence, 24, 0x54);
        client
            .send(PeerId::SERVER, Channel::Unreliable, &payload)
            .unwrap();
    }
    let _ = until_quiet2(&mut server, &mut client, &mut events, 120, 4000);
    let unreliable = payloads_from(&events[0], client_peer, Channel::Unreliable);
    assert!(
        unreliable.len() <= (messages as usize) * 2,
        "at most one duplicate copy per message, got {}",
        unreliable.len()
    );
    for payload in &unreliable {
        assert!(read_seq(payload) < messages);
        assert_eq!(payload.len(), 24);
    }

    // The link really did reorder/duplicate: the client's own packets_sent exceeds the messages
    // because of retransmissions/duplicates, and server dropped duplicates/stale messages.
    let server_stats = server.stats();
    println!(
        "reorder/dup: client packets_sent={} retransmits={} dropped={}; server recv={} dropped={}",
        client.stats().packets_sent,
        client.stats().retransmits,
        client.stats().dropped,
        server_stats.packets_recv,
        server_stats.dropped
    );
    assert!(server_stats.dropped > 0, "duplicates/stale packets must be counted");
}

#[test]
fn echo_under_reorder_and_duplication() {
    let (mut server, addr) = bind_server(timed_config(25, 80, 1500));
    let mut client = connect_client(&addr, reorder_config());
    handshake(&mut server, &mut client);
    let client_peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];

    let total = 24u32;
    let mut sent = 0u32;
    let deadline_start = std::time::Instant::now();
    let mut echoed = 0usize;
    let mut next_check = 0u32;
    while echoed < total as usize {
        if sent < total {
            let payload = seq_payload(sent, 40, 0x61);
            client
                .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
                .unwrap();
            sent += 1;
        }
        server.poll(&mut events[0]);
        for (peer, channel, payload) in data_events(&events[0]) {
            let _ = (peer, channel);
            server
                .send(client_peer, Channel::ReliableOrdered, &payload)
                .unwrap();
        }
        events[0].clear();
        client.poll(&mut events[1]);
        for (peer, channel, payload) in data_events(&events[1]) {
            assert_eq!(peer, PeerId::SERVER);
            assert_eq!(channel, Channel::ReliableOrdered);
            assert_eq!(read_seq(&payload), next_check, "echo order");
            next_check += 1;
            echoed += 1;
        }
        events[1].clear();
        assert!(
            deadline_start.elapsed().as_millis() < 5000,
            "echo under reorder/duplication timed out at {echoed}/{total}"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(next_check, total);
}
