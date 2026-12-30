//! Wave 44E: unit tests of the `Players` / `Items` / `Intents` server save sections
//! (codecs, validation limits, NaN/hostile inputs, truncation and bit-flip fuzzing).

use gwe_net::Tick;

use super::*;

fn command(seq: u32, jump: bool, run: bool, sprint: bool) -> InputCommand {
    InputCommand {
        tick: Tick::new(u64::from(seq) * 3),
        seq,
        axes: [0.5, -0.25],
        yaw: 0.75,
        pitch: -0.125,
        buttons: 3,
        jump,
        run,
        sprint,
    }
}

fn state(peer: PeerId, position: [f32; 3]) -> PlayerState {
    PlayerState {
        gait_phase: None,
        peer,
        acked_seq: 7,
        position,
        velocity: [1.0, -2.0, 0.5],
        yaw: 1.25,
        pitch: -0.5,
        grounded: true,
        flags: 3,
    }
}

fn sample_session() -> SavedSession {
    let peer1 = PeerId::new(1);
    let peer2 = PeerId::new(2);
    SavedSession {
        players: SavedPlayers {
            tick: 1234,
            host: None,
            peers: vec![
                SavedPeer {
                    peer: peer1,
                    state: state(peer1, [1.5, 2.5, -3.5]),
                    last_accepted_seq: Some(42),
                    last_applied_seq: 40,
                    commands_applied: 40,
                    queue: vec![
                        command(41, true, false, false),
                        command(42, false, true, true),
                    ],
                },
                SavedPeer {
                    peer: peer2,
                    state: state(peer2, [-10.0, 0.0, 20.0]),
                    last_accepted_seq: None,
                    last_applied_seq: 0,
                    commands_applied: 0,
                    queue: Vec::new(),
                },
            ],
        },
        grace: vec![
            SavedGraceEntry {
                token: 0xDEAD_BEEF_CAFE_1234,
                name: "Alice".to_owned(),
                peer: peer1,
                remaining_ms: 12_345,
            },
            SavedGraceEntry {
                token: 7,
                name: "Bob".to_owned(),
                peer: peer2,
                remaining_ms: 0,
            },
        ],
    }
}

fn sample_items() -> SavedItems {
    SavedItems {
        items: vec![
            ServerItem {
                key: ITEM_KEY_BASE + 5,
                spawn_id: 5,
                section: "medkit".to_owned(),
                count: 1,
                position: [3.0, 0.5, -2.0],
                visual_ids: vec![11, 12, 13],
                taken: false,
                taken_by: None,
            },
            ServerItem {
                key: ITEM_KEY_BASE + 999_999,
                spawn_id: 999_999,
                section: "ammo_9x18".to_owned(),
                count: 30,
                position: [-4.0, 0.25, 8.0],
                visual_ids: Vec::new(),
                taken: true,
                taken_by: Some(PeerId::new(2)),
            },
        ],
        inventories: vec![(
            PeerId::new(2),
            vec![("ammo_9x18".to_owned(), 30), ("medkit".to_owned(), 2)],
        )],
    }
}

fn sample_authority() -> SavedAuthority {
    SavedAuthority {
        now_ms: 500_000,
        peers: vec![
            SavedPeerActions {
                peer: PeerId::new(1),
                joined: true,
                alive: true,
                hp: 100.,
                armed: true,
                ammo: 29,
                reload_until_ms: 0,
                last_fire_ms: Some(499_900),
                last_seq: Some(4),
                tokens: 8.5,
                last_token_ms: 499_900,
            },
            SavedPeerActions {
                peer: PeerId::new(2),
                joined: true,
                alive: false,
                hp: 0.,
                armed: false,
                ammo: 0,
                reload_until_ms: 502_000,
                last_fire_ms: None,
                last_seq: None,
                tokens: 10.0,
                last_token_ms: 0,
            },
        ],
    }
}

#[test]
fn players_section_roundtrip_is_bit_exact() {
    let session = sample_session();
    let bytes = encode_players_section(&session).expect("encode players");
    let decoded = decode_players_section(&bytes).expect("decode players");
    assert_eq!(decoded, session);
    // Deterministic encoding.
    assert_eq!(encode_players_section(&decoded).unwrap(), bytes);
    // Host state is optional and survives a round trip too.
    let mut with_host = sample_session();
    with_host.players.host = Some(state(PeerId::SERVER, [0.0, 1.0, 2.0]));
    let bytes = encode_players_section(&with_host).unwrap();
    let decoded = decode_players_section(&bytes).unwrap();
    assert_eq!(decoded.players.host, with_host.players.host);
    // Command flags survive (jump/run/sprint).
    let queue = &decoded.players.peers[0].queue;
    assert!(queue[0].jump && !queue[0].run && !queue[0].sprint);
    assert!(!queue[1].jump && queue[1].run && queue[1].sprint);
}

#[test]
fn items_section_roundtrip_is_bit_exact() {
    let items = sample_items();
    let bytes = encode_items_section(&items).expect("encode items");
    let decoded = decode_items_section(&bytes).expect("decode items");
    assert_eq!(decoded, items);
    assert_eq!(encode_items_section(&decoded).unwrap(), bytes);
    // Empty store round trips.
    let empty = SavedItems::default();
    let bytes = encode_items_section(&empty).unwrap();
    assert_eq!(decode_items_section(&bytes).unwrap(), empty);
}

#[test]
fn intents_section_roundtrip_is_bit_exact() {
    let authority = sample_authority();
    let bytes = encode_intents_section(&authority).expect("encode intents");
    let decoded = decode_intents_section(&bytes).expect("decode intents");
    assert_eq!(decoded, authority);
    assert_eq!(encode_intents_section(&decoded).unwrap(), bytes);
}

#[test]
fn decode_rejects_truncated_prefixes_and_trailing_bytes() {
    let players = encode_players_section(&sample_session()).unwrap();
    let items = encode_items_section(&sample_items()).unwrap();
    let intents = encode_intents_section(&sample_authority()).unwrap();
    for (what, bytes) in [("players", &players), ("items", &items), ("intents", &intents)] {
        for cut in 0..bytes.len() {
            let result = match what {
                "players" => decode_players_section(&bytes[..cut]).map(|_| ()),
                "items" => decode_items_section(&bytes[..cut]).map(|_| ()),
                _ => decode_intents_section(&bytes[..cut]).map(|_| ()),
            };
            assert!(result.is_err(), "{what}: prefix of {cut} bytes must be rejected");
        }
        let mut extra = bytes.clone();
        extra.push(0);
        let result = match what {
            "players" => decode_players_section(&extra).map(|_| ()),
            "items" => decode_items_section(&extra).map(|_| ()),
            _ => decode_intents_section(&extra).map(|_| ()),
        };
        assert!(result.is_err(), "{what}: trailing byte must be rejected");
        let err = result.unwrap_err();
        assert!(err.contains("trailing"), "{what}: {err}");
    }
}

#[test]
fn decode_never_panics_on_bit_flips_or_garbage() {
    let players = encode_players_section(&sample_session()).unwrap();
    let items = encode_items_section(&sample_items()).unwrap();
    let intents = encode_intents_section(&sample_authority()).unwrap();
    for (what, bytes) in [("players", &players), ("items", &items), ("intents", &intents)] {
        for index in 0..bytes.len() {
            for bit in [0x01u8, 0x80u8] {
                let mut corrupted = bytes.clone();
                corrupted[index] ^= bit;
                let result = match what {
                    "players" => decode_players_section(&corrupted).map(|_| ()),
                    "items" => decode_items_section(&corrupted).map(|_| ()),
                    _ => decode_intents_section(&corrupted).map(|_| ()),
                };
                // A flip may still be a valid payload only when it lands in a value field;
                // it must never panic.
                let _ = result;
            }
        }
        // Hostile counter: a huge peer/item count must fail fast, not allocate.
        let mut hostile = Vec::new();
        hostile.extend_from_slice(&SERVER_SECTION_VERSION.to_le_bytes());
        hostile.extend_from_slice(&u32::MAX.to_le_bytes());
        let result = match what {
            "players" => decode_players_section(&hostile).map(|_| ()),
            "items" => decode_items_section(&hostile).map(|_| ()),
            _ => decode_intents_section(&hostile).map(|_| ()),
        };
        assert!(result.is_err(), "{what}: hostile count must be rejected");
        // Pure garbage.
        assert!(match what {
            "players" => decode_players_section(&[0xFF; 64]).map(|_| ()),
            "items" => decode_items_section(&[0xFF; 64]).map(|_| ()),
            _ => decode_intents_section(&[0xFF; 64]).map(|_| ()),
        }
        .is_err());
    }
}

#[test]
fn payload_version_mismatch_is_rejected() {
    let mut players = encode_players_section(&sample_session()).unwrap();
    players[..4].copy_from_slice(&2u32.to_le_bytes());
    let err = decode_players_section(&players).unwrap_err();
    assert!(err.contains("payload version 2"), "{err}");
    let mut items = encode_items_section(&sample_items()).unwrap();
    items[..4].copy_from_slice(&9u32.to_le_bytes());
    assert!(decode_items_section(&items).unwrap_err().contains("payload version 9"));
    let mut intents = encode_intents_section(&sample_authority()).unwrap();
    intents[..4].copy_from_slice(&0u32.to_le_bytes());
    assert!(decode_intents_section(&intents).unwrap_err().contains("payload version 0"));
}

#[test]
fn players_validation_rejects_nan_bad_peers_duplicates_and_long_queues() {
    // NaN in the authoritative position.
    let mut session = sample_session();
    session.players.peers[0].state.position[1] = f32::NAN;
    let err = encode_players_section(&session).unwrap_err();
    assert!(err.contains("non-finite"), "{err}");
    // Infinite yaw.
    let mut session = sample_session();
    session.players.peers[0].state.yaw = f32::INFINITY;
    assert!(encode_players_section(&session).unwrap_err().contains("non-finite"));
    // NaN in a queued command axis.
    let mut session = sample_session();
    session.players.peers[0].queue[0].axes[0] = f32::NAN;
    assert!(encode_players_section(&session).unwrap_err().contains("non-finite"));
    // Out-of-range axis.
    let mut session = sample_session();
    session.players.peers[0].queue[0].axes[0] = 1.5;
    assert!(encode_players_section(&session).unwrap_err().contains("out of range"));
    // SERVER / NONE peer ids are not client peers.
    for peer in [PeerId::SERVER, PeerId::NONE] {
        let mut session = sample_session();
        session.players.peers[0].peer = peer;
        session.players.peers[0].state.peer = peer;
        session.grace.clear();
        let err = encode_players_section(&session).unwrap_err();
        assert!(err.contains("not a client peer"), "{err}");
    }
    // State peer mismatch.
    let mut session = sample_session();
    session.players.peers[0].state.peer = PeerId::new(9);
    assert!(encode_players_section(&session).unwrap_err().contains("does not match"));
    // Duplicate peer.
    let mut session = sample_session();
    let duplicate = session.players.peers[0].clone();
    session.players.peers[1] = duplicate;
    assert!(encode_players_section(&session).unwrap_err().contains("duplicate peer"));
    // Queue longer than MAX_INPUT_QUEUE.
    let mut session = sample_session();
    session.players.peers[0].queue = (0..=MAX_INPUT_QUEUE as u32).map(|s| command(s, false, false, false)).collect();
    let err = encode_players_section(&session).unwrap_err();
    assert!(err.contains("queued commands exceed"), "{err}");
    // Grace entries: zero token, duplicate token, missing player, bad remaining.
    let mut session = sample_session();
    session.grace[0].token = 0;
    assert!(encode_players_section(&session).unwrap_err().contains("zero resume token"));
    let mut session = sample_session();
    session.grace[1].token = session.grace[0].token;
    assert!(encode_players_section(&session).unwrap_err().contains("duplicate resume token"));
    let mut session = sample_session();
    session.grace[0].peer = PeerId::new(9);
    assert!(encode_players_section(&session).unwrap_err().contains("no saved player state"));
    let mut session = sample_session();
    session.grace[0].remaining_ms = u64::from(MAX_RECONNECT_GRACE_S) * 1000 + 1;
    assert!(encode_players_section(&session).unwrap_err().contains("exceeds the maximum grace"));
    let mut session = sample_session();
    session.grace[0].name = String::new();
    assert!(encode_players_section(&session).unwrap_err().contains("empty string"));
    let mut session = sample_session();
    session.grace[0].name = "bad\nname".to_owned();
    assert!(encode_players_section(&session).unwrap_err().contains("control"));
}

#[test]
fn items_validation_rejects_bad_keys_counts_and_floats() {
    let mut items = sample_items();
    items.items[0].key += 1;
    assert!(encode_items_section(&items).unwrap_err().contains("does not match ITEM_KEY_BASE"));
    let mut items = sample_items();
    items.items[1].key = items.items[0].key;
    items.items[1].spawn_id = items.items[0].spawn_id;
    assert!(encode_items_section(&items).unwrap_err().contains("duplicate item key"));
    let mut items = sample_items();
    items.items[0].position[2] = f32::NAN;
    assert!(encode_items_section(&items).unwrap_err().contains("non-finite"));
    let mut items = sample_items();
    items.items[0].count = MAX_SAVED_COUNT + 1;
    assert!(encode_items_section(&items).unwrap_err().contains("exceeds"));
    let mut items = sample_items();
    items.items[0].section = String::new();
    assert!(encode_items_section(&items).unwrap_err().contains("empty string"));
    let mut items = sample_items();
    items.items[0].section = "x".repeat(MAX_SAVED_STRING_BYTES + 1);
    assert!(encode_items_section(&items).unwrap_err().contains("exceeds"));
    let mut items = sample_items();
    items.items[0].taken_by = Some(PeerId::SERVER);
    assert!(encode_items_section(&items).unwrap_err().contains("not a client peer"));
    let mut items = sample_items();
    items.inventories[0].0 = PeerId::NONE;
    assert!(encode_items_section(&items).unwrap_err().contains("not a client peer"));
    let mut items = sample_items();
    items.inventories.push(items.inventories[0].clone());
    assert!(encode_items_section(&items).unwrap_err().contains("duplicate peer"));
    let mut items = sample_items();
    items.inventories[0].1[0].0 = String::new();
    assert!(encode_items_section(&items).unwrap_err().contains("empty string"));
}

#[test]
fn intents_validation_rejects_ammo_tokens_peers_and_nan() {
    let mut authority = sample_authority();
    authority.peers[0].ammo = MAX_AMMO + 1;
    assert!(encode_intents_section(&authority).unwrap_err().contains("MAX_AMMO"));
    let mut authority = sample_authority();
    authority.peers[0].tokens = f32::NAN;
    assert!(encode_intents_section(&authority).unwrap_err().contains("non-finite"));
    let mut authority = sample_authority();
    authority.peers[0].tokens = INTENT_RATE_BURST + 0.5;
    assert!(encode_intents_section(&authority).unwrap_err().contains("out of range"));
    let mut authority = sample_authority();
    authority.peers[0].tokens = -1.0;
    assert!(encode_intents_section(&authority).unwrap_err().contains("out of range"));
    let mut authority = sample_authority();
    authority.peers[1].peer = PeerId::SERVER;
    assert!(encode_intents_section(&authority).unwrap_err().contains("not a client peer"));
    let mut authority = sample_authority();
    authority.peers[1].peer = authority.peers[0].peer;
    assert!(encode_intents_section(&authority).unwrap_err().contains("duplicate peer"));
}

#[test]
fn validation_limits_match_the_protocol_bounds() {
    assert_eq!(MAX_SAVED_PEERS, 64);
    assert_eq!(MAX_INPUT_QUEUE, 64);
    assert_eq!(MAX_AMMO, 30);
    assert_eq!(MAX_SAVED_ITEMS, 65_536);
    assert_eq!(MAX_SAVED_INVENTORY_ENTRIES, 1_024);
    assert_eq!(MAX_SAVED_VISUAL_IDS, 1_024);
    assert_eq!(MAX_SAVED_STRING_BYTES, 128);
}

/// `count` unique items with `spawn_id`s `0..count` (the key of each item is
/// `ITEM_KEY_BASE + spawn_id`).
fn unique_items(count: u32) -> SavedItems {
    SavedItems {
        items: (0..count)
            .map(|spawn_id| ServerItem {
                key: ITEM_KEY_BASE + u64::from(spawn_id),
                spawn_id,
                section: "medkit".to_owned(),
                count: 1,
                position: [1.0, 2.0, 3.0],
                visual_ids: Vec::new(),
                taken: false,
                taken_by: None,
            })
            .collect(),
        inventories: Vec::new(),
    }
}

#[test]
fn duplicate_item_key_is_reported_at_the_first_repeat_for_any_position() {
    // Review 95 N2: the duplicate key is found through a set of the keys seen
    // so far; the reported index and message stay those of the prefix scan
    // for duplicates in the first pair, the middle and the last pair.
    for (first, second) in [(0usize, 1usize), (8_190, 8_191), (65_534, 65_535)] {
        let mut items = unique_items(65_536);
        items.items[second].spawn_id = items.items[first].spawn_id;
        items.items[second].key = items.items[first].key;
        let error = validate_items(&items).expect_err("duplicate key must be rejected");
        assert_eq!(
            error,
            format!(
                "items[{second}]: duplicate item key {}",
                items.items[first].key
            ),
            "duplicate at ({first}, {second})"
        );
    }
}

#[test]
fn validate_items_is_linear_on_a_full_store() {
    // The maximum saved store (65 536 items) validated in well under a second:
    // the quadratic prefix scan took 1.5 s on its own and planned 2.1e9
    // comparisons (review 95 N2). The bound is deliberately loose so the test
    // only fails on a return to quadratic behaviour.
    let items = unique_items(65_536);
    let started = std::time::Instant::now();
    validate_items(&items).expect("65 536 unique items are valid");
    let elapsed = started.elapsed();
    println!("validate_items(65 536 items) took {elapsed:?}");
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "65 536 items took {elapsed:?}"
    );
    // A store one past the limit is rejected before any per-item work.
    let mut too_many = unique_items(65_536);
    too_many.items.push(too_many.items[0].clone());
    assert_eq!(
        validate_items(&too_many).unwrap_err(),
        "items: 65537 items exceed the limit of 65536"
    );
}
#[test]
fn intent_health_roundtrip_and_legacy_defaults() {
    let mut state = sample_authority();
    let legacy = encode_intents_section(&state).unwrap();
    assert_eq!(&legacy[..4], &1u32.to_le_bytes());
    assert_eq!(decode_intents_section(&legacy).unwrap(), state);
    state.peers[0].hp = 62.5;
    let bytes = encode_intents_section(&state).unwrap();
    assert_eq!(&bytes[..4], &2u32.to_le_bytes());
    assert_eq!(decode_intents_section(&bytes).unwrap(), state);
    for invalid in [0., f32::NAN, 101.] {
        state.peers[0].hp = invalid;
        assert!(encode_intents_section(&state).is_err());
    }
}
