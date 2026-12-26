use std::net::UdpSocket;
use std::time::{Duration, Instant};

use super::*;

fn free_udp_port() -> u16 {
    for _ in 0..64 {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("probe socket");
        let port = socket.local_addr().unwrap().port();
        drop(socket);
        // Make sure nothing else grabbed the port meanwhile (best effort).
        if UdpSocket::bind(("0.0.0.0", port)).is_ok() {
            return port;
        }
    }
    panic!("no free UDP port found");
}

fn sample_beacon() -> Beacon {
    Beacon::new(
        27160,
        8,
        2,
        0x0123_4567_89ab_cdef,
        0xfeed_face_cafe_beef,
        "gwe-dedicated",
        "factory",
    )
}

fn send_raw(socket: &UdpSocket, bytes: &[u8], port: u16) {
    let _ = socket.send_to(bytes, ("127.0.0.1", port));
}

#[test]
fn beacon_encode_decode_roundtrip_and_typical_size() {
    let beacon = sample_beacon();
    let bytes = beacon.encode();
    assert_eq!(
        bytes.len(),
        55,
        "typical v2 beacon size: 33 header + 1+13 name + 1+7 level"
    );
    assert!(bytes.len() <= MAX_BEACON_BYTES);
    assert_eq!(&bytes[0..4], b"GWE1");
    assert_eq!(bytes[4], BEACON_VERSION);
    assert_eq!(BEACON_VERSION, 2, "beacon v2 carries reserved/available slots");
    let decoded = Beacon::decode(&bytes).expect("decode");
    assert_eq!(decoded, beacon);
    assert_eq!(decoded.protocol, PROTOCOL_VERSION as u16);
    assert_eq!(decoded.port, 27160);
    assert_eq!(decoded.max_clients, 8);
    assert_eq!(decoded.players, 2);
    assert_eq!(decoded.reserved, 0);
    assert_eq!(decoded.available(), 6, "8 - 2 joined - 0 reserved");
    assert_eq!(decoded.level_hash, 0x0123_4567_89ab_cdef);
    assert_eq!(decoded.instance, 0xfeed_face_cafe_beef);
    assert_eq!(decoded.name, "gwe-dedicated");
    assert_eq!(decoded.level, "factory");

    // Unicode server name (Cyrillic) and clamped fields survive the roundtrip.
    let mut cyr = Beacon::new(27015, 99, 500, 7, 8, "Сервер №1", "labx8");
    cyr.protocol = PROTOCOL_VERSION as u16;
    let decoded = Beacon::decode(&cyr.encode()).expect("decode cyrillic");
    assert_eq!(decoded.name, "Сервер №1");
    assert_eq!(decoded.max_clients, MAX_BEACON_CLIENTS);
    assert_eq!(decoded.players, MAX_BEACON_CLIENTS);
    assert_eq!(decoded.reserved, 0);
    assert_eq!(decoded.available(), 0);
}

#[test]
fn beacon_v2_reports_reserved_and_available_slots_and_still_decodes_v1() {
    // Plan 66 C4 LAN: 7 joined of 8 with one held reconnect session -> 0 joinable even
    // though `players < max_clients` (admission counts the held slot).
    let mut beacon = Beacon::new(27160, 8, 0, 11, 22, "gwe-dedicated", "factory");
    beacon.set_slots(7, 1);
    assert_eq!(beacon.players, 7);
    assert_eq!(beacon.reserved, 1);
    assert_eq!(beacon.available(), 0, "no slot for a fresh join");
    let bytes = beacon.encode();
    assert_eq!(bytes.len(), 55);
    // Wire fields: max at 9, players at 11, reserved at 13, available at 15.
    assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 8);
    assert_eq!(u16::from_le_bytes([bytes[11], bytes[12]]), 7);
    assert_eq!(u16::from_le_bytes([bytes[13], bytes[14]]), 1);
    assert_eq!(u16::from_le_bytes([bytes[15], bytes[16]]), 0);
    let decoded = Beacon::decode(&bytes).expect("decode v2 slots");
    assert_eq!(decoded, beacon);
    assert_eq!(decoded.available(), 0);

    // After the grace expires the reservation is released and the slot is joinable again.
    beacon.set_slots(7, 0);
    assert_eq!(beacon.available(), 1);
    let decoded = Beacon::decode(&beacon.encode()).expect("decode released slot");
    assert_eq!(decoded.available(), 1);
    assert_eq!(decoded.reserved, 0);
    // Reserved slots are clamped into the configured capacity and stay consistent.
    beacon.set_slots(9, 5);
    assert_eq!((beacon.players, beacon.reserved, beacon.available()), (8, 0, 0));

    // A legacy v1 beacon (joined count only) is still decoded: reserved = 0, available
    // derived from the remaining slots.
    let mut v1 = Vec::new();
    v1.extend_from_slice(b"GWE1");
    v1.push(BEACON_VERSION_V1);
    v1.extend_from_slice(&(PROTOCOL_VERSION as u16).to_le_bytes());
    v1.extend_from_slice(&27160u16.to_le_bytes());
    v1.extend_from_slice(&8u16.to_le_bytes()); // max_clients
    v1.extend_from_slice(&7u16.to_le_bytes()); // players
    v1.extend_from_slice(&0x0123_4567_89ab_cdefu64.to_le_bytes());
    v1.extend_from_slice(&0xfeed_face_cafe_beefu64.to_le_bytes());
    v1.push(1);
    v1.push(b'h');
    v1.push(7);
    v1.extend_from_slice(b"factory");
    assert_eq!(v1.len(), 39, "legacy v1 layout: 29 header + (1+1) name + (1+7) level");
    let decoded = Beacon::decode(&v1).expect("decode v1");
    assert_eq!(decoded.players, 7);
    assert_eq!(decoded.reserved, 0);
    assert_eq!(decoded.available(), 1);
    assert_eq!(decoded.name, "h");
    assert_eq!(decoded.level, "factory");
    // The decoded v1 entry is re-encoded as v2 with the same slot accounting.
    let upgraded = Beacon::decode(&decoded.encode()).expect("re-encode as v2");
    assert_eq!((upgraded.players, upgraded.reserved, upgraded.available()), (7, 0, 1));
}

#[test]
fn beacon_rejects_hostile_truncated_and_trailing_packets() {
    let beacon = sample_beacon();
    let bytes = beacon.encode();
    for cut in 0..bytes.len() {
        assert!(
            Beacon::decode(&bytes[..cut]).is_err(),
            "truncated to {cut} must fail"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert_eq!(Beacon::decode(&trailing), Err(BeaconError::Trailing));

    let mut bad_magic = bytes.clone();
    bad_magic[0] = b'X';
    assert_eq!(Beacon::decode(&bad_magic), Err(BeaconError::BadMagic));
    let mut bad_version = bytes.clone();
    bad_version[4] = 9;
    assert_eq!(
        Beacon::decode(&bad_version),
        Err(BeaconError::UnsupportedVersion(9))
    );
    let mut zero_port = bytes.clone();
    zero_port[7] = 0;
    zero_port[8] = 0;
    assert_eq!(Beacon::decode(&zero_port), Err(BeaconError::InvalidPort));
    let mut zero_clients = bytes.clone();
    zero_clients[9] = 0;
    zero_clients[10] = 0;
    assert_eq!(
        Beacon::decode(&zero_clients),
        Err(BeaconError::InvalidClients)
    );
    let mut too_many_clients = bytes.clone();
    too_many_clients[9] = 65;
    assert_eq!(
        Beacon::decode(&too_many_clients),
        Err(BeaconError::InvalidClients)
    );
    let mut players_over = bytes.clone();
    players_over[11] = 9; // players = 9 > max_clients 8
    assert_eq!(
        Beacon::decode(&players_over),
        Err(BeaconError::PlayersExceedClients)
    );
    // v2 slot fields: reserved + players must fit the capacity and available must agree
    // with `max_clients - players - reserved`.
    let mut reserved_over = bytes.clone();
    reserved_over[13] = 7; // players 2 + reserved 7 > max 8
    assert_eq!(
        Beacon::decode(&reserved_over),
        Err(BeaconError::PlayersExceedClients)
    );
    let mut bad_available = bytes.clone();
    bad_available[15] = 7; // max 8 - players 2 - reserved 0 = 6
    assert_eq!(
        Beacon::decode(&bad_available),
        Err(BeaconError::SlotsInconsistent)
    );
    // Text length field out of range / control character / empty.
    let name_len_offset = 33usize;
    let mut zero_len = bytes.clone();
    zero_len[name_len_offset] = 0;
    assert!(matches!(
        Beacon::decode(&zero_len),
        Err(BeaconError::InvalidText(_))
    ));
    let mut control_name = bytes.clone();
    control_name[name_len_offset] = 3;
    // Replace payload: [len=3]"a\nb"...
    let mut rebuilt = Vec::new();
    rebuilt.extend_from_slice(&bytes[..name_len_offset]);
    rebuilt.push(3);
    rebuilt.extend_from_slice(b"a\nb");
    rebuilt.push(7);
    rebuilt.extend_from_slice(b"factory");
    assert!(matches!(
        Beacon::decode(&rebuilt),
        Err(BeaconError::InvalidText(_))
    ));
    control_name.clear();
    let level_sep = {
        let mut b = Vec::new();
        b.extend_from_slice(&bytes[..name_len_offset]);
        b.push(1);
        b.push(b's');
        b.push(5);
        b.extend_from_slice(b"a/b\\c");
        b
    };
    assert!(matches!(
        Beacon::decode(&level_sep),
        Err(BeaconError::InvalidText(_))
    ));
    // Oversized datagram (never parsed).
    let oversized = vec![0x47u8; MAX_BEACON_BYTES + 1];
    assert_eq!(Beacon::decode(&oversized), Err(BeaconError::TooLarge));
    // Untrusted length byte > MAX text bytes.
    let mut huge_name = bytes.clone();
    huge_name[name_len_offset] = 129;
    assert!(matches!(
        Beacon::decode(&huge_name),
        Err(BeaconError::InvalidText(_))
    ));

    // Deterministic fuzz: random payloads never panic.
    let mut rng = gwe_net::SplitMix64::new(0x23c0_beac0);
    let mut accepted = 0usize;
    for round in 0..4096u32 {
        let len = (round % 400) as usize;
        let mut packet = Vec::with_capacity(len);
        for _ in 0..len {
            packet.push((rng.next_u64() & 0xff) as u8);
        }
        if round % 3 == 0 && packet.len() >= 5 {
            packet[..4].copy_from_slice(b"GWE1");
            packet[4] = BEACON_VERSION;
        }
        if Beacon::decode(&packet).is_ok() {
            accepted += 1;
        }
    }
    assert_eq!(accepted, 0, "random noise must not decode as a beacon");
}

#[test]
fn discovery_finds_local_beacon_dedups_and_expires_by_ttl() {
    let port = free_udp_port();
    let mut discovery = LanDiscovery::bind(port).expect("bind discovery");
    let mut beacon_sender = LanBeacon::start(port).expect("beacon socket");
    let beacon = sample_beacon();
    let started = Instant::now();
    let mut tick_ms = 0u64;
    let mut found = Vec::new();
    for _ in 0..200 {
        let now = started.elapsed().as_millis() as u64;
        let _ = beacon_sender.tick(&beacon, now, 200);
        discovery.poll(now);
        found = discovery.servers(now);
        if found.len() == 1 && found[0].addr.ip().is_loopback() {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(found.len(), 1, "local beacon must be discovered: {found:?}");
    let server = &found[0];
    assert_eq!(server.addr, format!("127.0.0.1:{}", beacon.port).parse().unwrap());
    assert_eq!(server.beacon, beacon);
    assert!(server.updates >= 1, "updates {}", server.updates);
    let first_ms = server.first_seen_ms;

    // A second beacon from the same server dedups into the same entry.
    let deadline = Instant::now() + Duration::from_secs(1);
    while discovery.stats().valid == 1 && discovery.stats().deduped == 0 && Instant::now() < deadline {
        let now = started.elapsed().as_millis() as u64;
        let _ = beacon_sender.tick(&beacon, now, 100);
        discovery.poll(now);
        tick_ms = now;
        std::thread::sleep(Duration::from_millis(5));
    }
    let list = discovery.servers(tick_ms.max(started.elapsed().as_millis() as u64));
    assert_eq!(list.len(), 1, "dedup must keep one entry: {list:?}");
    assert_eq!(list[0].first_seen_ms, first_ms);
    assert!(list[0].updates >= 2, "updates {}", list[0].updates);
    let stats = discovery.stats();
    assert_eq!(stats.valid, 1, "valid {}", stats.valid);
    assert!(stats.deduped >= 1, "deduped {}", stats.deduped);
    assert!(stats.servers == 1);
    assert_eq!(beacon_sender.sent() % 2, 0, "broadcast + loopback per tick");

    // TTL: after 3 s without beacons the entry expires.
    let future = tick_ms.max(started.elapsed().as_millis() as u64) + DEFAULT_TTL_MS + 10;
    let expired = discovery.servers(future);
    assert!(expired.is_empty(), "entry must expire by TTL: {expired:?}");
    assert!(discovery.stats().expired >= 1, "expired {}", discovery.stats().expired);
    println!(
        "discovery test: beacon payload {} bytes, sent {} datagrams ({} B), dedup stats {:?}",
        beacon.encode().len(),
        beacon_sender.sent(),
        beacon_sender.bytes(),
        discovery.stats()
    );
}

#[test]
fn blocking_discover_finds_beaconing_server_within_timeout() {
    let port = free_udp_port();
    let beacon = Beacon::new(27015, 4, 1, 42, 99, "LanHost", "factory");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_thread = stop.clone();
    let sender = std::thread::spawn(move || {
        let mut beacon_sender = LanBeacon::start(port).expect("beacon socket");
        let started = Instant::now();
        while !stop_thread.load(std::sync::atomic::Ordering::Relaxed) {
            let now = started.elapsed().as_millis() as u64;
            let _ = beacon_sender.tick(&beacon, now, 100);
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    std::thread::sleep(Duration::from_millis(40));
    let found = discover(port, Duration::from_millis(600)).expect("discover");
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    sender.join().expect("beacon thread");
    assert_eq!(found.len(), 1, "one beaconing server: {found:?}");
    assert_eq!(found[0].beacon.name, "LanHost");
    assert_eq!(found[0].beacon.port, 27015);
    assert_eq!(found[0].addr.port(), 27015);
    assert!(found[0].updates >= 1);
    // Nothing listens on another port: discover returns an empty list after the timeout.
    let empty_port = free_udp_port();
    if empty_port != port {
        let started = Instant::now();
        let empty = discover(empty_port, Duration::from_millis(120)).expect("discover empty");
        assert!(empty.is_empty());
        assert!(started.elapsed() >= Duration::from_millis(100));
    }
}

#[test]
fn discovery_rate_limits_sources_and_ignores_hostile_or_foreign_beacons() {
    let port = free_udp_port();
    let mut discovery = LanDiscovery::bind(port)
        .expect("bind discovery")
        .with_ttl_ms(10_000);
    let raw = UdpSocket::bind("127.0.0.1:0").expect("raw sender");
    let beacon = sample_beacon();
    let valid = beacon.encode();
    // 40 valid beacons from one source within the same second: 16 allowed, 24 rate limited.
    for _ in 0..40 {
        send_raw(&raw, &valid, port);
    }
    let mut processed = 0usize;
    for _ in 0..100 {
        processed += discovery.poll(1000);
        if processed >= 40 {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(processed, 40, "all sent datagrams processed");
    let stats = discovery.stats();
    assert_eq!(stats.packets, 40);
    assert_eq!(stats.rate_limited, 24, "rate limit allows {RATE_LIMIT_PER_SEC}/s: {stats:?}");
    assert_eq!(stats.valid, 1, "one deduped server entry");
    assert_eq!(stats.deduped, 15);

    // A new one-second window accepts another packet; hostile packets are counted invalid.
    let mut hostile = 0u64;
    for cookie in [
        vec![0u8; 1],
        vec![0xff; 64],
        vec![0u8; MAX_BEACON_BYTES + 50],
        b"GWE1".to_vec(),
    ] {
        send_raw(&raw, &cookie, port);
        hostile += 1;
    }
    // Foreign protocol version: valid beacon format but PROTOCOL_VERSION mismatch.
    let mut foreign = beacon;
    foreign.protocol = PROTOCOL_VERSION as u16 + 1;
    let foreign_bytes = foreign.encode();
    assert!(Beacon::decode(&foreign_bytes).is_ok());
    send_raw(&raw, &foreign_bytes, port);
    let mut consumed = 0usize;
    for _ in 0..100 {
        consumed += discovery.poll(5000);
        if consumed >= (hostile as usize + 1) {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let stats = discovery.stats();
    assert!(
        stats.invalid >= hostile,
        "hostile packets counted invalid: {stats:?}"
    );
    assert!(
        stats.ignored_protocol >= 1,
        "foreign protocol ignored: {stats:?}"
    );
    let list = discovery.servers(5000);
    assert_eq!(list.len(), 1, "only the compatible server is listed");
    assert_eq!(list[0].beacon.protocol, PROTOCOL_VERSION as u16);
}

#[test]
fn disabled_beacon_branch_is_zero_overhead() {
    // Disabled (None) beacon slot: the dedicated tick only checks the Option.
    let iterations = 2_000_000u32;
    let slot: Option<LanBeacon> = None;
    let started = Instant::now();
    let mut sink = 0u64;
    for _ in 0..iterations {
        if let Some(beacon) = slot.as_ref() {
            sink += beacon.sent();
        }
    }
    let disabled_ns = started.elapsed().as_secs_f64() * 1e9 / f64::from(iterations);
    assert_eq!(sink, 0);
    // Enabled but not due: tick() returns 0 after the timer comparison only.
    let port = free_udp_port();
    let mut beacon_sender = LanBeacon::start(port).expect("beacon socket");
    let beacon = sample_beacon();
    let now = Instant::now();
    let now_ms = now.elapsed().as_millis() as u64;
    let _ = beacon_sender.tick(&beacon, now_ms, 1000);
    let started = Instant::now();
    let mut written = 0usize;
    for _ in 0..200_000u32 {
        written += beacon_sender.tick(&beacon, now_ms, 1000).unwrap_or(0);
    }
    let not_due_ns = started.elapsed().as_secs_f64() * 1e9 / 200_000.0;
    assert_eq!(written, 0);
    assert!(disabled_ns < 5.0, "disabled branch {disabled_ns:.2} ns/iter");
    assert!(not_due_ns < 1_000.0, "not-due tick {not_due_ns:.1} ns/call");
    println!(
        "discovery test: disabled slot {disabled_ns:.2} ns/iter, enabled not-due tick {not_due_ns:.1} ns/call"
    );
}
