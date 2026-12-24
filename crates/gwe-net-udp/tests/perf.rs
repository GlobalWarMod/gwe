//! Loopback measurements (printed with `--nocapture`):
//! * echo RTT with `gwe_net::NetMessage::Ping` / `Pong` over `ReliableOrdered`;
//! * throughput of 1000 x 512-byte reliable messages (payload MB/s, packets/s, messages/s);
//! * retransmit ratio at 10% simulated outgoing loss (500 reliable messages).

mod common;

use std::time::{Duration, Instant};

use common::*;
use gwe_net::{Channel, NetEvent, NetMessage, PeerId, Ping, Pong, Tick, Transport};
use gwe_net_udp::LinkFaults;

#[test]
fn loopback_rtt_echo_with_ping_pong_messages() {
    let (mut server, addr) = bind_server(timed_config(20, 100, 2000));
    let mut client = connect_client(&addr, timed_config(20, 100, 2000));
    handshake(&mut server, &mut client);
    let client_peer = server.peers()[0];
    let mut server_events = Vec::new();
    let mut client_events = Vec::new();

    let pings = 200u64;
    let mut samples_us: Vec<u64> = Vec::with_capacity(pings as usize);
    for tick in 0..pings {
        let ping = NetMessage::Ping(Ping {
            tick: Tick::new(tick),
        })
        .encode_envelope();
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, &ping)
            .unwrap();
        let started = Instant::now();
        let mut ponged = false;
        while !ponged {
            server.poll(&mut server_events);
            for event in server_events.drain(..) {
                if let NetEvent::Data { payload, .. } = event {
                    match NetMessage::decode_envelope(&payload).expect("ping decodes") {
                        NetMessage::Ping(ping) => {
                            let pong = NetMessage::Pong(Pong { tick: ping.tick }).encode_envelope();
                            server
                                .send(client_peer, Channel::ReliableOrdered, &pong)
                                .unwrap();
                        }
                        other => panic!("unexpected message on the server: {other:?}"),
                    }
                }
            }
            client.poll(&mut client_events);
            for event in client_events.drain(..) {
                if let NetEvent::Data { payload, .. } = event {
                    match NetMessage::decode_envelope(&payload).expect("pong decodes") {
                        NetMessage::Pong(pong) => {
                            assert_eq!(pong.tick, Tick::new(tick));
                            ponged = true;
                        }
                        other => panic!("unexpected message on the client: {other:?}"),
                    }
                }
            }
            assert!(
                started.elapsed() < Duration::from_millis(500),
                "ping {tick} was not echoed in time"
            );
            std::thread::yield_now();
        }
        samples_us.push(started.elapsed().as_micros() as u64);
    }
    samples_us.sort_unstable();
    let average = samples_us.iter().sum::<u64>() as f64 / samples_us.len() as f64;
    let median = samples_us[samples_us.len() / 2];
    let p95 = samples_us[samples_us.len() * 95 / 100];
    let min = samples_us[0];
    let max = samples_us[samples_us.len() - 1];
    println!(
        "loopback ping/pong RTT over {pings} probes: avg {average:.0} µs, median {median} µs, \
         p95 {p95} µs, min {min} µs, max {max} µs"
    );
    let ack_rtt = client.stats().rtt_ms_estimate;
    println!("ack-based transport rtt_ms_estimate: {ack_rtt:.2} ms");
    assert!(average < 50_000.0, "loopback RTT must be well under 50 ms");
    assert_eq!(server.peers(), vec![client_peer]);
}

#[test]
fn loopback_throughput_of_512_byte_reliable_messages() {
    let (mut server, addr) = bind_server(timed_config(200, 100, 5000));
    let mut client = connect_client(&addr, timed_config(200, 100, 5000));
    handshake(&mut server, &mut client);
    let mut server_events = Vec::new();
    let mut client_events = Vec::new();
    let before = client.stats();

    const MESSAGES: u32 = 1000;
    const SIZE: usize = 512;
    // Stay inside the 32-packet ack window so a burst is acknowledged in one bitmap.
    const WINDOW: u32 = 24;
    let payload = pattern(SIZE, 0x5A);

    let started = Instant::now();
    let mut sent = 0u32;
    let mut received = 0u32;
    let mut checksum = 0u64;
    while received < MESSAGES {
        while sent < MESSAGES && sent - received < WINDOW {
            client
                .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
                .unwrap();
            sent += 1;
        }
        server.poll(&mut server_events);
        for event in server_events.drain(..) {
            if let NetEvent::Data {
                channel, payload, ..
            } = event
            {
                assert_eq!(channel, Channel::ReliableOrdered);
                assert_eq!(payload.len(), SIZE);
                assert_eq!(payload, pattern(SIZE, 0x5A));
                checksum = checksum.wrapping_add(payload[0] as u64);
                received += 1;
            }
        }
        client.poll(&mut client_events);
        client_events.clear();
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "throughput run stalled at {received}/{MESSAGES}"
        );
        std::thread::yield_now();
    }
    let elapsed = started.elapsed();
    assert_eq!(received, MESSAGES);
    assert_eq!(checksum, MESSAGES as u64 * 0x5A);
    let after = client.stats();
    let payload_bytes = MESSAGES as u64 * SIZE as u64;
    let wire_bytes = after.bytes_sent - before.bytes_sent;
    let packets = after.packets_sent - before.packets_sent;
    let payload_mb_s = payload_bytes as f64 / elapsed.as_secs_f64() / (1024.0 * 1024.0);
    let wire_mb_s = wire_bytes as f64 / elapsed.as_secs_f64() / (1024.0 * 1024.0);
    let messages_per_s = MESSAGES as f64 / elapsed.as_secs_f64();
    let packets_per_s = packets as f64 / elapsed.as_secs_f64();
    println!(
        "loopback throughput: {MESSAGES} x {SIZE} B in {:.1} ms = {payload_mb_s:.2} MB/s payload \
         ({wire_mb_s:.2} MB/s wire), {messages_per_s:.0} msg/s, {packets_per_s:.0} packets/s",
        elapsed.as_secs_f64() * 1000.0
    );
    println!(
        "throughput stats: packets_sent={packets} bytes_sent={wire_bytes} \
         retransmits={} dropped={}",
        after.retransmits - before.retransmits,
        after.dropped - before.dropped
    );
    assert!(payload_mb_s > 1.0, "expected > 1 MB/s on loopback, got {payload_mb_s:.2}");
    assert_eq!(after.retransmits, before.retransmits, "clean loopback: no retransmits");
}

#[test]
fn retransmit_ratio_at_ten_percent_loss() {
    let mut client_config = timed_config(20, 100, 2000);
    client_config.faults = LinkFaults::new().with_loss(0.10).with_seed(0x00C0_FFEE);
    let (mut server, addr) = bind_server(timed_config(20, 100, 2000));
    let mut client = connect_client(&addr, client_config);
    handshake(&mut server, &mut client);
    let client_peer = server.peers()[0];
    let mut server_events = Vec::new();
    let mut client_events = Vec::new();
    let before = client.stats();

    const MESSAGES: u32 = 500;
    // Stay inside the 32-packet ack window (24 in flight) so losses, not the window size, drive
    // retransmissions.
    const WINDOW: u32 = 24;
    let started = Instant::now();
    let mut sent = 0u32;
    let mut received = 0u32;
    let mut sequences = Vec::with_capacity(MESSAGES as usize);
    while received < MESSAGES {
        while sent < MESSAGES && sent - received < WINDOW {
            let payload = seq_payload(sent, 64, 0x44);
            client
                .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
                .unwrap();
            sent += 1;
        }
        server.poll(&mut server_events);
        for event in server_events.drain(..) {
            if let NetEvent::Data { payload, .. } = event {
                sequences.push(read_seq(&payload));
                received += 1;
            }
        }
        client.poll(&mut client_events);
        client_events.clear();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "loss run stalled at {received}/{MESSAGES}"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    let elapsed = started.elapsed();
    assert_eq!(received, MESSAGES);
    assert_eq!(
        sequences,
        (0..MESSAGES).collect::<Vec<_>>(),
        "reliable ordered delivery must survive 10% loss in order"
    );
    let after = client.stats();
    let packets = after.packets_sent - before.packets_sent;
    let retransmits = after.retransmits - before.retransmits;
    let dropped = after.dropped - before.dropped;
    let ratio = retransmits as f64 / packets.max(1) as f64;
    println!(
        "10% loss: {MESSAGES} messages in {:.1} ms; packets_sent={packets} retransmits={retransmits} \
         ({:.1}% of sent datagrams) dropped={dropped}",
        elapsed.as_secs_f64() * 1000.0,
        ratio * 100.0
    );
    println!(
        "10% loss: server packets_recv={} messages_recv={}",
        server.stats().packets_recv,
        server.peer_stats(client_peer).map(|s| s.messages_recv).unwrap_or(0)
    );
    assert!(retransmits > 0, "10% loss must cause retransmissions");
    assert!(dropped > 0, "simulated loss counts as dropped packets");
    assert!(ratio < 0.5, "retransmit ratio {ratio:.2} is too high");
}
