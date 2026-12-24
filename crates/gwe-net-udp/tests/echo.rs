//! Real-socket tests: two nodes on `127.0.0.1` (server + client), echo on every channel,
//! fragmentation/reassembly of multi-KB payloads, limits and error paths.

mod common;

use common::*;
use gwe_net::{Channel, PeerId, Transport, TransportError};
use gwe_net_udp::TransportConfig;

#[test]
fn echo_on_every_channel() {
    let (mut server, addr) = bind_server(fast_config());
    let mut client = connect_client(&addr, fast_config());
    let mut events = [Vec::new(), Vec::new()];
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        is_connected(events[0].as_slice()) && is_connected(events[1].as_slice())
    });
    assert!(ok, "handshake failed: {:?}", events);
    let client_peer = first_peer(&events[0]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    assert_eq!(server.peers(), vec![client_peer]);
    assert_eq!(client.local_peer().map(|peer| peer.raw()), Some(client_peer.raw()));
    assert_eq!(server.local_peer(), Some(PeerId::SERVER));

    // Client -> server on all four channels.
    let mut sent = Vec::new();
    for channel in Channel::ALL {
        let payload = vec![channel.as_u8(), 0xAA, 0x55];
        client
            .send(PeerId::SERVER, channel, &payload)
            .unwrap_or_else(|error| panic!("send on {channel}: {error}"));
        sent.push((channel, payload));
    }
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        sent.iter()
            .all(|(channel, payload)| payloads_from(&events[0], client_peer, *channel).contains(payload))
    });
    assert!(ok, "server did not receive everything: {:?}", events[0]);
    let received = data_events(&events[0]);
    assert_eq!(received.len(), Channel::ALL.len());
    for (channel, payload) in &sent {
        let matching: Vec<_> = received
            .iter()
            .filter(|(peer, event_channel, event_payload)| {
                *peer == client_peer && event_channel == channel && event_payload == payload
            })
            .collect();
        assert_eq!(matching.len(), 1, "channel {channel} must deliver exactly once");
    }

    // Server echoes everything back on the same channel.
    for (channel, payload) in &sent {
        server
            .send(client_peer, *channel, payload)
            .unwrap_or_else(|error| panic!("echo on {channel}: {error}"));
    }
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        sent.iter()
            .all(|(channel, payload)| payloads_from(&events[1], PeerId::SERVER, *channel).contains(payload))
    });
    assert!(ok, "client did not receive the echo: {:?}", events[1]);
    let echoed = data_events(&events[1]);
    assert_eq!(echoed.len(), Channel::ALL.len());
    for (channel, payload) in &sent {
        assert!(echoed.iter().any(|(peer, event_channel, event_payload)| {
            *peer == PeerId::SERVER && event_channel == channel && event_payload == payload
        }));
    }

    // Both sides counted the traffic.
    let server_stats = server.stats();
    let client_stats = client.stats();
    assert!(server_stats.packets_recv >= 4);
    assert!(server_stats.packets_sent >= 4);
    assert!(client_stats.packets_sent >= 4);
    assert!(client_stats.packets_recv >= 4);
    assert_eq!(server_stats.peers, 1);
    assert_eq!(client_stats.peers, 1);
    assert!(server_stats.bytes_sent > 0 && server_stats.bytes_recv > 0);
    assert_eq!(server.peer_stats(client_peer).unwrap().messages_recv >= 4, true);
}

#[test]
fn large_payloads_are_fragmented_and_reassembled() {
    let (mut server, addr) = bind_server(fast_config());
    let mut client = connect_client(&addr, fast_config());
    let mut events = [Vec::new(), Vec::new()];
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        is_connected(events[0].as_slice()) && is_connected(events[1].as_slice())
    });
    assert!(ok, "handshake failed");
    let client_peer = first_peer(&events[0]);

    // Several multi-KB payloads: 5000 B (5 fragments) reliable-ordered, 2600 B reliable-unordered
    // (3 fragments) and 3000 B unreliable (3 fragments) on the lossless loopback link.
    let cases = [
        (Channel::ReliableOrdered, pattern(5000, 11)),
        (Channel::ReliableUnordered, pattern(2600, 23)),
        (Channel::Unreliable, pattern(3000, 37)),
    ];
    for (channel, payload) in &cases {
        client.send(PeerId::SERVER, *channel, payload).unwrap();
    }
    let ok = until2(&mut server, &mut client, &mut events, 3000, |events| {
        cases.iter().all(|(channel, payload)| {
            payloads_from(&events[0], client_peer, *channel).contains(payload)
        })
    });
    assert!(ok, "large payloads did not arrive intact: {:?}", events[0]);

    // Echo the biggest one back and compare byte for byte.
    let big = &cases[0].1;
    server
        .send(client_peer, Channel::ReliableOrdered, big)
        .unwrap();
    let ok = until2(&mut server, &mut client, &mut events, 3000, |events| {
        payloads_from(&events[1], PeerId::SERVER, Channel::ReliableOrdered).contains(big)
    });
    assert!(ok, "echo of the 5000-byte payload did not arrive");
    let echoed = payloads_from(&events[1], PeerId::SERVER, Channel::ReliableOrdered);
    assert_eq!(echoed.len(), 1);
    assert_eq!(&echoed[0], big);

    // Fragmentation really happened: 5000 / 1170 -> 5 fragments, plus 3 + 3 for the other cases.
    let client_stats = client.stats();
    assert!(
        client_stats.bytes_sent > (5000 + 2600 + 3000) as u64,
        "wire bytes must include headers"
    );
    assert!(client_stats.packets_sent >= 1 + 5 + 3 + 3);
    assert!(server.stats().packets_recv >= 5 + 3 + 3);
    assert_eq!(client_stats.retransmits, 0, "clean loopback needs no retransmits");

    // An incomplete fragment sequence never yields a message: drop the peer's connection before
    // the rest arrives is covered by the loss tests; here make sure a fresh payload still works.
    let after = pattern(1500, 91);
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, &after)
        .unwrap();
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        payloads_from(&events[0], client_peer, Channel::ReliableOrdered).contains(&after)
    });
    assert!(ok, "fragmentation state must be clean after a completed message");
}

#[test]
fn limits_and_error_paths() {
    let (mut server, addr) = bind_server(fast_config());
    let mut client = connect_client(&addr, fast_config());
    let mut events = [Vec::new(), Vec::new()];
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        is_connected(events[0].as_slice()) && is_connected(events[1].as_slice())
    });
    assert!(ok, "handshake failed");

    // `max_payload` is the maximum message payload (fragmented into 1200-byte datagrams).
    let max_payload = client.max_payload();
    assert!(max_payload > 1200, "multi-KB messages must be accepted, got {max_payload}");
    assert_eq!(max_payload, TransportConfig::default().max_payload());

    let too_large = vec![0u8; max_payload + 1];
    assert_eq!(
        client.send(PeerId::SERVER, Channel::ReliableOrdered, &too_large),
        Err(TransportError::PayloadTooLarge {
            len: max_payload + 1,
            max: max_payload,
        })
    );
    assert_eq!(
        server.send(PeerId::new(9), Channel::Unreliable, b"x"),
        Err(TransportError::NotConnected(PeerId::new(9)))
    );
    assert_eq!(
        client.send(PeerId::new(3), Channel::Unreliable, b"x"),
        Err(TransportError::NotConnected(PeerId::new(3)))
    );
    assert_eq!(server.stats().retransmits, 0);

    // The maximum payload itself is accepted and arrives intact.
    let max_message = pattern(max_payload, 5);
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, &max_message)
        .unwrap();
    let client_peer = server.peers()[0];
    let ok = until2(&mut server, &mut client, &mut events, 3000, |events| {
        payloads_from(&events[0], client_peer, Channel::ReliableOrdered).contains(&max_message)
    });
    assert!(ok, "maximum-size message must be delivered");

    // Disconnecting an unknown peer is a no-op.
    server.disconnect(PeerId::new(77));
    let mut quiet = Vec::new();
    server.poll(&mut quiet);
    assert!(quiet.is_empty());

    // Closing the server notifies the client and rejects further sends with Closed.
    server.close();
    assert_eq!(
        server.send(client_peer, Channel::Unreliable, b"x"),
        Err(TransportError::Closed)
    );
    let mut events = [Vec::new(), Vec::new()];
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        disconnect_reason(&events[0], client_peer).as_deref() == Some("local disconnect")
            && disconnect_reason(&events[1], PeerId::SERVER).as_deref() == Some("peer disconnected")
    });
    assert!(ok, "close must notify both sides: {:?}", events);
    assert_eq!(
        client.send(PeerId::SERVER, Channel::Unreliable, b"x"),
        Err(TransportError::NotConnected(PeerId::SERVER))
    );
    // Polling a closed transport is a no-op.
    let mut after_close = Vec::new();
    server.poll(&mut after_close);
    assert!(after_close.is_empty());
}
