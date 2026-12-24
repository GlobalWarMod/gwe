//! Multiple clients on one server: peer id assignment, broadcasts from the server, addressing by
//! `PeerId`, per-client disconnect and the `max_peers` cap.

mod common;

use common::*;
use gwe_net::{Channel, NetEvent, PeerId, Transport, TransportError};

const SERVER: usize = 0;
const C1: usize = 1;
const C2: usize = 2;
const C3: usize = 3;

#[test]
fn three_clients_broadcast_and_disconnect() {
    let (mut server, addr) = bind_server(fast_config().with_max_peers(4));
    let mut c1 = connect_client(&addr, fast_config());
    let mut c2 = connect_client(&addr, fast_config());
    let mut c3 = connect_client(&addr, fast_config());
    let mut events: Vec<Vec<NetEvent>> = vec![Vec::new(); 4];

    let ok = until_all(
        &mut [&mut server, &mut c1, &mut c2, &mut c3],
        &mut events,
        2000,
        |events| {
            events[SERVER]
                .iter()
                .filter(|event| matches!(event, NetEvent::Connected { .. }))
                .count()
                == 3
                && events[C1..].iter().all(|client| is_connected(client))
        },
    );
    assert!(ok, "three clients must connect: {events:?}");

    // Server assigned ids 1..=3; every client knows its own id and sees only the server.
    assert_eq!(
        server.peers(),
        vec![PeerId::new(1), PeerId::new(2), PeerId::new(3)]
    );
    for client in [&c1, &c2, &c3] {
        assert_eq!(client.peers(), vec![PeerId::SERVER]);
        let local = client.local_peer().expect("assigned id");
        assert!((1..=3).contains(&local.raw()), "local peer id {local}");
    }
    let mut assigned: Vec<u16> = [&c1, &c2, &c3]
        .iter()
        .map(|client| client.local_peer().unwrap().raw())
        .collect();
    assigned.sort_unstable();
    assert_eq!(assigned, vec![1, 2, 3]);

    // Each client says hello; the server sees three distinct senders with the matching payload.
    for node in events.iter_mut() {
        node.clear();
    }
    c1.send(PeerId::SERVER, Channel::ReliableOrdered, b"hello-1")
        .unwrap();
    c2.send(PeerId::SERVER, Channel::ReliableOrdered, b"hello-2")
        .unwrap();
    c3.send(PeerId::SERVER, Channel::ReliableOrdered, b"hello-3")
        .unwrap();
    let ok = until_all(
        &mut [&mut server, &mut c1, &mut c2, &mut c3],
        &mut events,
        2000,
        |events| data_events(&events[SERVER]).len() >= 3,
    );
    assert!(ok, "server must receive three hello messages: {:?}", events[SERVER]);
    let hello = data_events(&events[SERVER]);
    assert_eq!(hello.len(), 3);
    assert!(events[C1..].iter().all(|client| data_events(client).is_empty()));
    let mut senders: Vec<PeerId> = hello.iter().map(|(peer, _, _)| *peer).collect();
    senders.sort_by_key(|peer| peer.raw());
    assert_eq!(senders, vec![PeerId::new(1), PeerId::new(2), PeerId::new(3)]);
    for (peer, channel, payload) in &hello {
        assert_eq!(*channel, Channel::ReliableOrdered);
        assert_eq!(payload, format!("hello-{}", peer.raw()).as_bytes());
    }

    // Broadcast from the server reaches all three clients.
    for node in events.iter_mut() {
        node.clear();
    }
    for peer in server.peers() {
        server
            .send(peer, Channel::ReliableOrdered, b"tick")
            .unwrap();
    }
    let ok = until_all(
        &mut [&mut server, &mut c1, &mut c2, &mut c3],
        &mut events,
        2000,
        |events| {
            events[C1..].iter().all(|client| {
                payloads_from(client, PeerId::SERVER, Channel::ReliableOrdered)
                    .iter()
                    .any(|payload| payload == b"tick")
            })
        },
    );
    assert!(ok, "broadcast must reach every client: {events:?}");

    // The server drops one client by id: both sides are notified, the rest are unaffected.
    let id1 = c1.local_peer().unwrap();
    let id2 = c2.local_peer().unwrap();
    let id3 = c3.local_peer().unwrap();
    for node in events.iter_mut() {
        node.clear();
    }
    server.disconnect(id2);
    let ok = until_all(
        &mut [&mut server, &mut c1, &mut c2, &mut c3],
        &mut events,
        2000,
        |events| {
            disconnect_reason(&events[SERVER], id2).as_deref() == Some("local disconnect")
                && disconnect_reason(&events[C2], PeerId::SERVER).as_deref()
                    == Some("peer disconnected")
        },
    );
    assert!(ok, "disconnect must be reported on both sides: {events:?}");
    for index in [C1, C3] {
        assert!(
            !events[index]
                .iter()
                .any(|event| matches!(event, NetEvent::Disconnected { .. })),
            "other clients must not be disconnected"
        );
    }
    assert_eq!(server.peers(), vec![id1, id3]);
    assert!(!server.peers().contains(&id2));
    assert_eq!(
        server.send(id2, Channel::Unreliable, b"x"),
        Err(TransportError::NotConnected(id2))
    );
    assert_eq!(
        c2.send(PeerId::SERVER, Channel::Unreliable, b"x"),
        Err(TransportError::NotConnected(PeerId::SERVER))
    );

    // The remaining two clients still receive broadcasts.
    for node in events.iter_mut() {
        node.clear();
    }
    for peer in server.peers() {
        server
            .send(peer, Channel::ReliableOrdered, b"after")
            .unwrap();
    }
    let ok = until_all(
        &mut [&mut server, &mut c1, &mut c2, &mut c3],
        &mut events,
        2000,
        |events| {
            [C1, C3].iter().all(|&index| {
                payloads_from(&events[index], PeerId::SERVER, Channel::ReliableOrdered)
                    .iter()
                    .any(|payload| payload == b"after")
            })
        },
    );
    assert!(ok, "remaining clients must still receive broadcasts: {events:?}");
    assert!(data_events(&events[C2]).is_empty());
}

#[test]
fn max_peers_caps_connections() {
    let mut config = timed_config(20, 40, 250);
    config.max_peers = 1;
    let (mut server, addr) = bind_server(config);
    let mut c1 = connect_client(&addr, timed_config(20, 40, 250));
    let mut c2 = connect_client(&addr, timed_config(20, 40, 250));
    let mut events: Vec<Vec<NetEvent>> = vec![Vec::new(); 3];

    let ok = until_all(
        &mut [&mut server, &mut c1, &mut c2],
        &mut events,
        1000,
        |events| {
            events[0]
                .iter()
                .filter(|event| matches!(event, NetEvent::Connected { .. }))
                .count()
                == 1
                && [C1, C2].iter().filter(|&&i| is_connected(&events[i])).count() == 1
        },
    );
    assert!(ok, "exactly one of the two clients may connect: {events:?}");

    // The other client never connects and times out; the connected one stays alive.
    let ok = until_all(
        &mut [&mut server, &mut c1, &mut c2],
        &mut events,
        2000,
        |events| {
            [C1, C2].iter().any(|&index| {
                disconnect_reason(&events[index], PeerId::SERVER).as_deref() == Some("timeout")
            })
        },
    );
    assert!(ok, "the rejected client must time out: {events:?}");
    assert_eq!(server.peers().len(), 1);
    assert!(server.stats().dropped > 0, "rejected Connect must be counted as dropped");
    let connected = [C1, C2]
        .iter()
        .filter(|&&index| is_connected(&events[index]))
        .count();
    assert_eq!(connected, 1, "exactly one client is connected");
    let timed_out = [C1, C2]
        .iter()
        .filter(|&&index| {
            disconnect_reason(&events[index], PeerId::SERVER).as_deref() == Some("timeout")
        })
        .count();
    assert_eq!(timed_out, 1, "the other client timed out");

    // The server can still talk to the connected client.
    let peer = server.peers()[0];
    for node in events.iter_mut() {
        node.clear();
    }
    server.send(peer, Channel::ReliableOrdered, b"ok").unwrap();
    let ok = until_all(
        &mut [&mut server, &mut c1, &mut c2],
        &mut events,
        1000,
        |events| {
            [C1, C2].iter().any(|&index| {
                payloads_from(&events[index], PeerId::SERVER, Channel::ReliableOrdered)
                    .iter()
                    .any(|payload| payload == b"ok")
            })
        },
    );
    assert!(ok, "the connected client must still receive data: {events:?}");
    assert_eq!(server.peers(), vec![peer]);
}
