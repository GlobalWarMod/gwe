//! Regression tests for plan 66 T1 (P0): an acknowledgement of an already delivered message
//! must not arrive "too late" for the retransmission.
//!
//! * [`zero_loss_connection_survives_sixty_seconds_at_every_rtt`]: real loopback transport with
//!   artificial symmetric delay 0/50/80/100/150/300 ms RTT, no loss. The connection lives
//!   ≥ 60 s after the handshake, every command is delivered exactly once and in order, the
//!   queues drain and no `retransmit limit` / disconnect ever happens.
//! * [`rtt_spike_during_game_keeps_exactly_once_delivery`]: a relay raises the one-way delay
//!   from 0 to 150 ms (300 ms RTT) in the middle of a session.
//! * [`lost_single_ack_is_recovered_by_same_seq_retransmission`]: one server->client ACK is
//!   dropped; the retransmission reuses the `seq` and a re-acknowledgement closes it.
//! * [`simultaneous_retransmissions_of_several_frames_deliver_each_once`]: three reliable
//!   datagrams are lost together and time out in the same timer tick.
//! * Sequence-number wrap-around is covered by the unit tests in `src/peer.rs`
//!   (`retransmission_and_ack_work_across_sequence_wrap`).

mod common;

use std::io::ErrorKind;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use common::*;
use gwe_net::{Channel, NetEvent, PeerId, Transport};
use gwe_net_udp::{LinkFaults, TransportConfig, UdpTransport};

const RTT_CASES_MS: [u64; 6] = [0, 50, 80, 100, 150, 300];
const HOLD_SECONDS: u64 = 60;

// ---------------------------------------------------------------------------------------------
// 60 s zero-loss soak at every RTT (all six cases run concurrently in their own threads).
// ---------------------------------------------------------------------------------------------

fn collect_ordered(
    events: &mut Vec<NetEvent>,
    got: &mut Vec<u32>,
    who: &str,
    rtt_ms: u64,
) -> Result<(), String> {
    for event in events.drain(..) {
        match event {
            NetEvent::Data {
                channel, payload, ..
            } => {
                if channel != Channel::ReliableOrdered {
                    return Err(format!(
                        "rtt {rtt_ms} ms: {who} got unexpected channel {channel:?}"
                    ));
                }
                let sequence = read_seq(&payload);
                let expected = got.len() as u32;
                if sequence != expected {
                    return Err(format!(
                        "rtt {rtt_ms} ms: {who} expected command {expected}, got {sequence}"
                    ));
                }
                got.push(sequence);
            }
            NetEvent::Disconnected { reason, .. } => {
                return Err(format!("rtt {rtt_ms} ms: {who} disconnected: {reason}"));
            }
            _ => {}
        }
    }
    Ok(())
}

fn rtt_soak(rtt_ms: u64, abort: &AtomicBool) -> Result<(), String> {
    let half = (rtt_ms / 2) as u32;
    let config = TransportConfig::new().with_faults(
        LinkFaults::new()
            .with_delay(half, half)
            .with_seed(0x6611_0000 + rtt_ms),
    );
    let (mut server, addr) = bind_server(config);
    let mut client = connect_client(&addr, config);
    let mut events = [Vec::new(), Vec::new()];
    let connected = until2(&mut server, &mut client, &mut events, 8000, |events| {
        is_connected(&events[0]) && is_connected(&events[1])
    });
    if !connected {
        return Err(format!(
            "rtt {rtt_ms} ms: handshake did not complete within 8 s"
        ));
    }
    let peer = first_peer(&events[0]);
    events = [Vec::new(), Vec::new()];

    let started = Instant::now();
    let hold = Duration::from_secs(HOLD_SECONDS);
    let step = Duration::from_millis(100);
    let mut sent_to_server = 0u32;
    let mut sent_to_client = 0u32;
    let mut got_at_server: Vec<u32> = Vec::new();
    let mut got_at_client: Vec<u32> = Vec::new();
    let mut next_send = Instant::now();

    while started.elapsed() < hold {
        if abort.load(Ordering::Relaxed) {
            return Ok(());
        }
        if Instant::now() >= next_send {
            let payload = seq_payload(sent_to_server, 24, 0x71);
            if let Err(error) = client.send(PeerId::SERVER, Channel::ReliableOrdered, &payload) {
                return Err(format!(
                    "rtt {rtt_ms} ms: client send failed at {:.2} s: {error}",
                    started.elapsed().as_secs_f32()
                ));
            }
            sent_to_server += 1;
            let payload = seq_payload(sent_to_client, 24, 0x72);
            if let Err(error) = server.send(peer, Channel::ReliableOrdered, &payload) {
                return Err(format!(
                    "rtt {rtt_ms} ms: server send failed at {:.2} s: {error}",
                    started.elapsed().as_secs_f32()
                ));
            }
            sent_to_client += 1;
            next_send += step;
        }
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        collect_ordered(&mut events[0], &mut got_at_server, "server", rtt_ms)?;
        collect_ordered(&mut events[1], &mut got_at_client, "client", rtt_ms)?;
        if got_at_server.len() as u32 > sent_to_server
            || got_at_client.len() as u32 > sent_to_client
        {
            return Err(format!("rtt {rtt_ms} ms: duplicate delivery"));
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    // Drain the commands still in flight, then verify the queues are empty.
    let drain_started = Instant::now();
    while (got_at_server.len() as u32) < sent_to_server
        || (got_at_client.len() as u32) < sent_to_client
    {
        if abort.load(Ordering::Relaxed) {
            return Ok(());
        }
        if drain_started.elapsed() > Duration::from_secs(10) {
            return Err(format!(
                "rtt {rtt_ms} ms: drain stalled: server {}/{} client {}/{}",
                got_at_server.len(),
                sent_to_server,
                got_at_client.len(),
                sent_to_client
            ));
        }
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        collect_ordered(&mut events[0], &mut got_at_server, "server", rtt_ms)?;
        collect_ordered(&mut events[1], &mut got_at_client, "client", rtt_ms)?;
        std::thread::sleep(Duration::from_millis(2));
    }
    if got_at_server.len() as u32 != sent_to_server
        || got_at_client.len() as u32 != sent_to_client
    {
        return Err(format!(
            "rtt {rtt_ms} ms: unexpected command count: server {}/{} client {}/{}",
            got_at_server.len(),
            sent_to_server,
            got_at_client.len(),
            sent_to_client
        ));
    }

    // Quiet window: queues stay empty, no late duplicates, no further retransmissions,
    // the connection stays up.
    let retransmits_server = server.stats().retransmits;
    let retransmits_client = client.stats().retransmits;
    let quiet_started = Instant::now();
    let quiet = Duration::from_millis(rtt_ms.max(100) * 2 + 600);
    while quiet_started.elapsed() < quiet {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        for event in events[0].drain(..) {
            match event {
                NetEvent::Data { .. } => {
                    return Err(format!("rtt {rtt_ms} ms: late duplicate at the server"))
                }
                NetEvent::Disconnected { reason, .. } => {
                    return Err(format!("rtt {rtt_ms} ms: server disconnected: {reason}"))
                }
                _ => {}
            }
        }
        for event in events[1].drain(..) {
            match event {
                NetEvent::Data { .. } => {
                    return Err(format!("rtt {rtt_ms} ms: late duplicate at the client"))
                }
                NetEvent::Disconnected { reason, .. } => {
                    return Err(format!("rtt {rtt_ms} ms: client disconnected: {reason}"))
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    if server.stats().retransmits != retransmits_server
        || client.stats().retransmits != retransmits_client
    {
        return Err(format!(
            "rtt {rtt_ms} ms: retransmissions still running with empty queues"
        ));
    }
    if server.peers() != vec![peer] || client.peers() != vec![PeerId::SERVER] {
        return Err(format!("rtt {rtt_ms} ms: peer state lost"));
    }
    let server_peer = server
        .peer_stats(peer)
        .ok_or_else(|| format!("rtt {rtt_ms} ms: missing server peer stats"))?;
    let client_peer = client
        .peer_stats(PeerId::SERVER)
        .ok_or_else(|| format!("rtt {rtt_ms} ms: missing client peer stats"))?;
    if server_peer.messages_recv != sent_to_server as u64
        || client_peer.messages_recv != sent_to_client as u64
    {
        return Err(format!(
            "rtt {rtt_ms} ms: messages_recv mismatch: server {}/{sent_to_server} client {}/{sent_to_client}",
            server_peer.messages_recv, client_peer.messages_recv
        ));
    }
    let total_retransmits = server.stats().retransmits + client.stats().retransmits;
    println!(
        "rtt {rtt_ms} ms: {sent_to_server}+{sent_to_client} commands exactly once, \
         retransmits={total_retransmits}, rtt_est server={:.1} client={:.1}",
        server_peer.rtt_ms_estimate, client_peer.rtt_ms_estimate
    );
    Ok(())
}

#[test]
fn zero_loss_connection_survives_sixty_seconds_at_every_rtt() {
    let abort = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<(u64, Result<(), String>)>();
    let handles: Vec<JoinHandle<()>> = RTT_CASES_MS
        .iter()
        .map(|&rtt_ms| {
            let tx = tx.clone();
            let abort = Arc::clone(&abort);
            std::thread::spawn(move || {
                let result = rtt_soak(rtt_ms, &abort);
                let _ = tx.send((rtt_ms, result));
            })
        })
        .collect();
    drop(tx);

    let mut failures = Vec::new();
    for _ in 0..RTT_CASES_MS.len() {
        let (rtt_ms, result) = rx
            .recv_timeout(Duration::from_secs(180))
            .expect("RTT soak thread hung");
        if let Err(message) = result {
            failures.push(message);
            abort.store(true, Ordering::Relaxed);
        }
        let _ = rtt_ms;
    }
    for handle in handles {
        let _ = handle.join();
    }
    assert!(
        failures.is_empty(),
        "RTT soak failures: {}",
        failures.join("; ")
    );
}

// ---------------------------------------------------------------------------------------------
// Controllable UDP relay: one-way delay and deterministic drops in either direction.
// ---------------------------------------------------------------------------------------------

struct Relay {
    addr: SocketAddr,
    delay_ms: Arc<AtomicU64>,
    drop_c2s: Arc<AtomicUsize>,
    drop_s2c: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Relay {
    fn start(server: SocketAddr, delay_ms: u64) -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("relay bind");
        socket.set_nonblocking(true).expect("relay nonblocking");
        let addr = socket.local_addr().expect("relay address");
        let delay_ms = Arc::new(AtomicU64::new(delay_ms));
        let drop_c2s = Arc::new(AtomicUsize::new(0));
        let drop_s2c = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let handle = {
            let delay_ms = Arc::clone(&delay_ms);
            let drop_c2s = Arc::clone(&drop_c2s);
            let drop_s2c = Arc::clone(&drop_s2c);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                // (deliver_at, destination, bytes)
                let mut queue: Vec<(Instant, SocketAddr, Vec<u8>)> = Vec::new();
                let mut client_addr: Option<SocketAddr> = None;
                let mut buf = [0u8; 2048];
                while !stop.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    queue.retain(|(at, dest, bytes)| {
                        if *at <= now {
                            let _ = socket.send_to(bytes, *dest);
                            false
                        } else {
                            true
                        }
                    });
                    loop {
                        match socket.recv_from(&mut buf) {
                            Ok((len, from)) => {
                                let bytes = buf[..len].to_vec();
                                let delay = delay_ms.load(Ordering::Relaxed);
                                if from == server {
                                    if drop_s2c.load(Ordering::Relaxed) > 0 {
                                        drop_s2c.fetch_sub(1, Ordering::Relaxed);
                                        continue;
                                    }
                                    let Some(client) = client_addr else {
                                        continue;
                                    };
                                    if delay == 0 {
                                        let _ = socket.send_to(&bytes, client);
                                    } else {
                                        queue.push((
                                            now + Duration::from_millis(delay),
                                            client,
                                            bytes,
                                        ));
                                    }
                                } else {
                                    client_addr = Some(from);
                                    if drop_c2s.load(Ordering::Relaxed) > 0 {
                                        drop_c2s.fetch_sub(1, Ordering::Relaxed);
                                        continue;
                                    }
                                    if delay == 0 {
                                        let _ = socket.send_to(&bytes, server);
                                    } else {
                                        queue.push((
                                            now + Duration::from_millis(delay),
                                            server,
                                            bytes,
                                        ));
                                    }
                                }
                            }
                            Err(err) if err.kind() == ErrorKind::WouldBlock => break,
                            Err(_) => break,
                        }
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        };
        Self {
            addr,
            delay_ms,
            drop_c2s,
            drop_s2c,
            stop,
            handle: Some(handle),
        }
    }

    fn set_delay_ms(&self, delay_ms: u64) {
        self.delay_ms.store(delay_ms, Ordering::Relaxed);
    }

    fn drop_next_from_client(&self, count: usize) {
        self.drop_c2s.store(count, Ordering::Relaxed);
    }

    fn drop_next_from_server(&self, count: usize) {
        self.drop_s2c.store(count, Ordering::Relaxed);
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Timers for the relay scenarios: short retransmit base (initial RTO 5 * 50 = 250 ms),
/// no idle keep-alive traffic inside the test window, long peer timeout.
fn relay_config() -> TransportConfig {
    let mut config = TransportConfig::new().with_timeouts(50, 5_000, 10_000);
    config.connect_retry_ms = 20;
    config
}

fn pump_for(
    server: &mut UdpTransport,
    client: &mut UdpTransport,
    events: &mut [Vec<NetEvent>; 2],
    duration: Duration,
) {
    let started = Instant::now();
    while started.elapsed() < duration {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        for event in events[0].drain(..) {
            assert!(
                !matches!(event, NetEvent::Disconnected { .. }),
                "server disconnected while idling: {event:?}"
            );
        }
        for event in events[1].drain(..) {
            assert!(
                !matches!(event, NetEvent::Disconnected { .. }),
                "client disconnected while idling: {event:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn lost_single_ack_is_recovered_by_same_seq_retransmission() {
    let config = relay_config();
    let (mut server, server_addr) = bind_server(config);
    let relay = Relay::start(server_addr.parse().expect("server addr"), 10);
    let mut client = connect_client(&relay.addr.to_string(), config);
    handshake(&mut server, &mut client);
    let peer = server.peers()[0];

    // Let handshake stragglers drain so the next server->client datagram is our ACK.
    let mut events = [Vec::new(), Vec::new()];
    pump_for(&mut server, &mut client, &mut events, Duration::from_millis(250));
    let retransmits_before = client.stats().retransmits;

    // The single server->client ACK is dropped: the client retransmits the same `seq`, the
    // server sees a duplicate Data datagram and re-acknowledges it.
    relay.drop_next_from_server(1);
    let payload = seq_payload(0, 16, 0x55);
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
        .expect("send command");

    let mut delivered: Vec<Vec<u8>> = Vec::new();
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(1_500) {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        for event in events[0].drain(..) {
            match event {
                NetEvent::Data {
                    channel, payload, ..
                } => {
                    assert_eq!(channel, Channel::ReliableOrdered);
                    delivered.push(payload);
                }
                NetEvent::Disconnected { reason, .. } => panic!("server disconnected: {reason}"),
                _ => {}
            }
        }
        for event in events[1].drain(..) {
            assert!(
                !matches!(event, NetEvent::Disconnected { .. }),
                "client disconnected: {event:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    assert_eq!(delivered, vec![payload], "delivered exactly once");
    // One same-seq retransmission recovered the lost ACK; no further retransmits follow.
    assert_eq!(
        client.stats().retransmits - retransmits_before,
        1,
        "exactly one retransmission after the lost ACK"
    );
    assert_eq!(server.peers(), vec![peer]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    assert_eq!(
        server.peer_stats(peer).expect("peer alive").messages_recv,
        1
    );
    assert_eq!(
        client
            .peer_stats(PeerId::SERVER)
            .expect("client peer")
            .messages_sent,
        1
    );
}

#[test]
fn simultaneous_retransmissions_of_several_frames_deliver_each_once() {
    let config = relay_config();
    let (mut server, server_addr) = bind_server(config);
    let relay = Relay::start(server_addr.parse().expect("server addr"), 5);
    let mut client = connect_client(&relay.addr.to_string(), config);
    handshake(&mut server, &mut client);
    let peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];
    pump_for(&mut server, &mut client, &mut events, Duration::from_millis(250));

    // Warm-up command: establishes an RTT sample so every later packet uses the same RTO.
    let warmup = seq_payload(0, 16, 0x60);
    client
        .send(PeerId::SERVER, Channel::ReliableOrdered, &warmup)
        .expect("warmup send");
    let mut received: Vec<Vec<u8>> = Vec::new();
    let started = Instant::now();
    while received.len() < 1 && started.elapsed() < Duration::from_secs(2) {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        for event in events[0].drain(..) {
            if let NetEvent::Data { payload, .. } = event {
                received.push(payload);
            }
        }
        events[1].clear();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(received.len(), 1, "warmup must arrive");
    // Let the warm-up ACK reach the client and close the packet.
    pump_for(&mut server, &mut client, &mut events, Duration::from_millis(120));

    let retransmits_before = client.stats().retransmits;
    // Three 1000-byte messages occupy three separate datagrams; all three are dropped and
    // time out together.
    relay.drop_next_from_client(3);
    let messages: Vec<Vec<u8>> = (0..3u32).map(|i| seq_payload(10 + i, 1000, 0x66)).collect();
    for message in &messages {
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, message)
            .expect("send big message");
    }
    let mut received: Vec<Vec<u8>> = Vec::new();
    let started = Instant::now();
    while received.len() < 3 && started.elapsed() < Duration::from_secs(3) {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        for event in events[0].drain(..) {
            match event {
                NetEvent::Data {
                    channel, payload, ..
                } => {
                    assert_eq!(channel, Channel::ReliableOrdered);
                    received.push(payload);
                }
                NetEvent::Disconnected { reason, .. } => panic!("server disconnected: {reason}"),
                _ => {}
            }
        }
        for event in events[1].drain(..) {
            assert!(
                !matches!(event, NetEvent::Disconnected { .. }),
                "client disconnected: {event:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        received, messages,
        "all three messages exactly once, in order"
    );
    assert_eq!(
        client.stats().retransmits - retransmits_before,
        3,
        "each dropped datagram retransmitted once"
    );
    // Quiet window: the ACKs closed all three, nothing is retransmitted again.
    pump_for(&mut server, &mut client, &mut events, Duration::from_millis(600));
    assert_eq!(
        client.stats().retransmits - retransmits_before,
        3,
        "no further retransmissions after the ACKs"
    );
    assert_eq!(server.peers(), vec![peer]);
    assert_eq!(server.peer_stats(peer).expect("peer").messages_recv, 4);
}

#[test]
fn rtt_spike_during_game_keeps_exactly_once_delivery() {
    let config = relay_config();
    let (mut server, server_addr) = bind_server(config);
    let relay = Relay::start(server_addr.parse().expect("server addr"), 0);
    let mut client = connect_client(&relay.addr.to_string(), config);
    handshake(&mut server, &mut client);
    let peer = server.peers()[0];
    let mut events = [Vec::new(), Vec::new()];
    pump_for(&mut server, &mut client, &mut events, Duration::from_millis(250));

    // Low-RTT phase: a few commands establish a small RTT/RTO estimate.
    let mut sent = 0u32;
    let mut received: Vec<Vec<u8>> = Vec::new();
    for _ in 0..5 {
        let payload = seq_payload(sent, 32, 0x31);
        client
            .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
            .expect("send warm command");
        sent += 1;
        let started = Instant::now();
        while received.len() < sent as usize && started.elapsed() < Duration::from_secs(2) {
            server.poll(&mut events[0]);
            client.poll(&mut events[1]);
            for event in events[0].drain(..) {
                if let NetEvent::Data { payload, .. } = event {
                    received.push(payload);
                }
            }
            for event in events[1].drain(..) {
                assert!(
                    !matches!(event, NetEvent::Disconnected { .. }),
                    "client disconnected: {event:?}"
                );
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(received.len(), sent as usize, "warm command not delivered");
    }
    let low_rtt = client
        .peer_stats(PeerId::SERVER)
        .expect("client peer")
        .rtt_ms_estimate;
    assert!(
        low_rtt < 40.0,
        "loopback relay RTT estimate must be small, got {low_rtt}"
    );

    // Sudden RTT spike: 150 ms one way -> 300 ms RTT, far above the current RTO.
    relay.set_delay_ms(150);
    let phase = Instant::now();
    let mut next_send = Instant::now();
    while phase.elapsed() < Duration::from_secs(8) {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        for event in events[0].drain(..) {
            match event {
                NetEvent::Data {
                    channel, payload, ..
                } => {
                    assert_eq!(channel, Channel::ReliableOrdered);
                    let sequence = read_seq(&payload);
                    assert_eq!(
                        sequence,
                        received.len() as u32,
                        "commands must arrive in order exactly once"
                    );
                    received.push(payload);
                }
                NetEvent::Disconnected { reason, .. } => panic!("server disconnected: {reason}"),
                _ => {}
            }
        }
        for event in events[1].drain(..) {
            assert!(
                !matches!(event, NetEvent::Disconnected { .. }),
                "client disconnected: {event:?}"
            );
        }
        if next_send <= Instant::now() {
            let payload = seq_payload(sent, 32, 0x31);
            client
                .send(PeerId::SERVER, Channel::ReliableOrdered, &payload)
                .expect("send during spike");
            sent += 1;
            next_send += Duration::from_millis(120);
        }
        assert!(
            received.len() <= sent as usize,
            "duplicate delivery during the RTT spike"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // Drain the remaining commands (300 ms RTT + retransmission backoff margin).
    let drain_started = Instant::now();
    while received.len() < sent as usize && drain_started.elapsed() < Duration::from_secs(6) {
        server.poll(&mut events[0]);
        client.poll(&mut events[1]);
        for event in events[0].drain(..) {
            match event {
                NetEvent::Data { payload, .. } => received.push(payload),
                NetEvent::Disconnected { reason, .. } => panic!("server disconnected: {reason}"),
                _ => {}
            }
        }
        for event in events[1].drain(..) {
            assert!(
                !matches!(event, NetEvent::Disconnected { .. }),
                "client disconnected: {event:?}"
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(
        received.len(),
        sent as usize,
        "all commands delivered exactly once during the RTT spike"
    );
    assert_eq!(server.peers(), vec![peer]);
    assert_eq!(client.peers(), vec![PeerId::SERVER]);
    assert_eq!(
        server.peer_stats(peer).expect("peer").messages_recv,
        sent as u64
    );
}
