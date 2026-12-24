//! Keep-alive and timeout behaviour on real sockets: idle links stay alive, silent peers are
//! dropped with `reason: "timeout"`, and a client connecting to a dead port times out.

mod common;

use common::*;
use gwe_net::{PeerId, Transport};

#[test]
fn keepalive_keeps_an_idle_link_alive() {
    let config = timed_config(20, 30, 150);
    let (mut server, addr) = bind_server(config);
    let mut client = connect_client(&addr, config);
    handshake(&mut server, &mut client);

    let mut events = [Vec::new(), Vec::new()];
    let before = [server.stats().packets_recv, client.stats().packets_recv];
    // Idle for 3 timeouts: keep-alives must refresh the timers, so nobody gets disconnected.
    let _ = until2(&mut server, &mut client, &mut events, 450, |_| false);
    assert!(
        !events[0].iter().any(|event| matches!(event, gwe_net::NetEvent::Disconnected { .. })),
        "server must keep the idle client: {:?}",
        events[0]
    );
    assert!(
        !events[1].iter().any(|event| matches!(event, gwe_net::NetEvent::Disconnected { .. })),
        "client must keep the idle server: {:?}",
        events[1]
    );
    assert_eq!(server.peers(), vec![PeerId::new(1)]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    let after = [server.stats().packets_recv, client.stats().packets_recv];
    assert!(
        after[0] > before[0] && after[1] > before[1],
        "keep-alives must flow in both directions ({before:?} -> {after:?})"
    );
    let server_stats = server.stats();
    let client_stats = client.stats();
    println!(
        "keepalive: server recv={} sent={}, client recv={} sent={} (450 ms idle)",
        server_stats.packets_recv,
        server_stats.packets_sent,
        client_stats.packets_recv,
        client_stats.packets_sent
    );
}

#[test]
fn client_times_out_when_the_server_goes_silent() {
    let config = timed_config(20, 40, 200);
    let (mut server, addr) = bind_server(config);
    let mut client = connect_client(&addr, config);
    handshake(&mut server, &mut client);
    drop(server);

    let mut events = vec![Vec::new()];
    let ok = until_all(&mut [&mut client], &mut events, 2000, |events| {
        disconnect_reason(&events[0], PeerId::SERVER).as_deref() == Some("timeout")
    });
    assert!(ok, "client must time out with reason \"timeout\": {events:?}");
    assert_eq!(
        client.send(PeerId::SERVER, gwe_net::Channel::Unreliable, b"x"),
        Err(gwe_net::TransportError::NotConnected(PeerId::SERVER))
    );
    assert_eq!(client.peers(), Vec::<PeerId>::new());
}

#[test]
fn server_times_out_a_silent_client() {
    let config = timed_config(20, 40, 200);
    let (mut server, addr) = bind_server(config);
    let mut client = connect_client(&addr, config);
    handshake(&mut server, &mut client);
    let client_peer = server.peers()[0];
    drop(client);

    let mut events = vec![Vec::new()];
    let ok = until_all(&mut [&mut server], &mut events, 2000, |events| {
        disconnect_reason(&events[0], client_peer).as_deref() == Some("timeout")
    });
    assert!(ok, "server must time out the silent client: {events:?}");
    assert!(server.peers().is_empty());
    assert_eq!(
        server.send(client_peer, gwe_net::Channel::Unreliable, b"x"),
        Err(gwe_net::TransportError::NotConnected(client_peer))
    );
}

#[test]
fn connect_to_an_unbound_port_times_out() {
    let (server, addr) = bind_server(fast_config());
    drop(server);
    let config = timed_config(20, 40, 200);
    let mut client = connect_client(&addr, config);
    let mut events = vec![Vec::new()];
    let ok = until_all(&mut [&mut client], &mut events, 2000, |events| {
        disconnect_reason(&events[0], PeerId::SERVER).as_deref() == Some("timeout")
    });
    assert!(ok, "connecting to a dead port must time out: {events:?}");
    assert!(!is_connected(&events[0]));
    assert_eq!(client.local_peer(), None);
}

#[test]
fn client_keeps_retrying_until_the_server_starts_listening() {
    // Reserve a free port, start the client before the server exists, then bind the server.
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").expect("probe socket");
    let addr = probe.local_addr().expect("probe address");
    drop(probe);
    let config = timed_config(20, 30, 1500);
    let mut client = connect_client(&addr.to_string(), config);
    let mut client_events = Vec::new();
    client.poll(&mut client_events);
    std::thread::sleep(std::time::Duration::from_millis(60));
    client.poll(&mut client_events);
    assert!(!is_connected(&client_events), "no server yet");

    let mut server = gwe_net_udp::UdpTransport::bind_with(&addr.to_string(), config)
        .expect("bind server after the client started");
    let mut events = [Vec::new(), Vec::new()];
    events[1] = client_events;
    let ok = until2(&mut server, &mut client, &mut events, 2000, |events| {
        is_connected(&events[0]) && is_connected(&events[1])
    });
    assert!(
        ok,
        "client must keep retrying the handshake until the server answers: {events:?}"
    );
    assert_eq!(server.peers().len(), 1);
    assert_eq!(client.local_peer(), server.peers().first().copied());
}
