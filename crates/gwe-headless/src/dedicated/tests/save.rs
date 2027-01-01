//! Wave 44E: dedicated server saves on the `GWESAVE\0` v1 container — slot names, `Meta`
//! payload, section policy (unknown optional preserved, unknown required refused), corrupt /
//! truncated files, players/items/intents round trip, reconnect after load, legacy `GWESNAP`
//! compatibility and save -> load -> continue determinism.
//!
//! Real-level tests are skipped when `D:\Games\GlobalWarRust` assets are absent.

use std::time::Duration;

use gwe_net::{Intent, PlayerState, Tick};
use gwe_net_session::net_app::intents::ITEM_KEY_BASE;
use gwe_net_session::net_app::NetSession;
use gwe_save::{SaveFile, SaveMetadata, Section};

use super::*;

fn sample_meta() -> DedicatedMeta {
    DedicatedMeta {
        kind: SAVE_KIND.to_owned(),
        meta_version: META_VERSION,
        level: "factory".to_owned(),
        fingerprint: [7u8; 16],
        protocol_version: gwe_net::PROTOCOL_VERSION,
        sim_tick: 123,
        sim_hz: 60,
        agents: 8,
        server_ticks: 40,
        players: 2,
        items: 3,
        tick_rate: 60,
        server_name: "Test Server".to_owned(),
        max_clients: 4,
        reconnect_grace_s: 45,
        snapshot_hz: 20,
        interest_radius: 250.0,
        interest_hysteresis: 25.0,
        send_budget_kbps: 52.0,
        near_fraction: 0.35,
        far_rate_divisor: 2,
        idle_rate_divisor: 4,
        lan_beacon: false,
        lan_port: 27016,
        alife: true,
        lua_module: Some("mp_demo".to_owned()),
        combat: true,
        saved_at_ms: 1_700_000_000_000,
        engine_version: "0.1.0".to_owned(),
    }
}

fn expect_for() -> SaveExpect<'static> {
    SaveExpect {
        level: "factory",
        fingerprint: [7u8; 16],
        agents: 8,
        hz: 60,
        alife: true,
        lua_module: Some("mp_demo".to_owned()),
        combat: true,
        tick_rate: 60,
    }
}

fn valid_container() -> SaveFile {
    let mut file = SaveFile::new(SaveMetadata {
        slot: "unit".to_owned(),
        display_name: "unit".to_owned(),
        level: "factory".to_owned(),
        fingerprint: [7u8; 16],
        tick: 123,
        ..SaveMetadata::default()
    });
    for name in KNOWN_SECTIONS {
        let version = if name == "World" {
            2
        } else {
            SECTION_VERSION
        };
        file.set_section(Section::new(name, version, Vec::new()).required())
            .expect("section");
    }
    file
}

#[test]
fn save_slot_names_are_validated() {
    for good in ["quick", "s1", "A-b_9", "slot"] {
        assert_eq!(validate_save_slot(good).unwrap(), good);
    }
    for bad in ["", "../evil", "a/b", "a\\b", "a b", "out.snap", "CON", "nul"] {
        let err = validate_save_slot(bad).unwrap_err();
        assert!(err.contains("invalid save slot name"), "{bad}: {err}");
    }
    let long = "x".repeat(65);
    assert!(validate_save_slot(&long).is_err());
}

#[test]
fn meta_payload_roundtrip_and_validation() {
    let meta = sample_meta();
    let bytes = encode_meta(&meta).expect("encode meta");
    let decoded = decode_meta(&bytes).unwrap();
    assert_eq!(decoded, meta);
    // Validate against the matching expectation, then every mismatch is reported clearly.
    assert!(validate_meta(&decoded, &expect_for()).is_ok());
    for protocol_version in [7, 9, 10, 12] {
        let mut previous = sample_meta();
        previous.protocol_version = protocol_version;
        let previous = decode_meta(&encode_meta(&previous).unwrap()).unwrap();
        assert_eq!(previous.protocol_version, protocol_version);
        assert!(validate_meta(&previous, &expect_for()).is_ok());
    }
    let mut obsolete = sample_meta();
    obsolete.protocol_version = 6;
    assert!(validate_meta(&obsolete, &expect_for()).unwrap_err().contains("protocol version"));
    let mut wrong = expect_for();
    wrong.level = "labx8";
    assert!(validate_meta(&decoded, &wrong).unwrap_err().contains("level"));
    let mut wrong = expect_for();
    wrong.fingerprint = [9u8; 16];
    assert!(validate_meta(&decoded, &wrong).unwrap_err().contains("fingerprint mismatch"));
    let mut wrong = expect_for();
    wrong.agents = 4;
    assert!(validate_meta(&decoded, &wrong).unwrap_err().contains("agent count mismatch"));
    let mut wrong = expect_for();
    wrong.hz = 30;
    assert!(validate_meta(&decoded, &wrong).unwrap_err().contains("tick rate mismatch"));
    let mut wrong = expect_for();
    wrong.alife = false;
    assert!(validate_meta(&decoded, &wrong).unwrap_err().contains("ALife mismatch"));
    let mut wrong = expect_for();
    wrong.lua_module = None;
    assert!(validate_meta(&decoded, &wrong).unwrap_err().contains("Lua mismatch"));
    let mut wrong = expect_for();
    wrong.combat = false;
    assert!(validate_meta(&decoded, &wrong).unwrap_err().contains("combat mismatch"));
    // Wrong kind / version / trailing bytes / truncated.
    let mut other = sample_meta();
    other.kind = "gwe-app".to_owned();
    assert!(decode_meta(&encode_meta(&other).expect("encode meta")).unwrap_err().contains("save kind"));
    let mut other = sample_meta();
    other.meta_version = 2;
    assert!(decode_meta(&encode_meta(&other).expect("encode meta")).unwrap_err().contains("payload version 2"));
    let mut extra = bytes.clone();
    extra.push(0);
    assert!(decode_meta(&extra).unwrap_err().contains("trailing"));
    for cut in 0..bytes.len() {
        assert!(decode_meta(&bytes[..cut]).is_err(), "prefix {cut}");
    }
    // NaN settings are rejected by the writer (plan 67 T3: the reader keeps
    // its own finiteness check, see `meta.rs` tests).
    let mut other = sample_meta();
    other.interest_radius = f32::NAN;
    assert!(encode_meta(&other).unwrap_err().contains("not finite"));
    // Fingerprint is deterministic and derived from the level identity hashes.
    let a = net_app::LevelIdentity {
        name: "factory".to_owned(),
        configs_hash: 11,
        geom_hash: 22,
        cform_hash: 33,
        manifest_version: 1,
        manifest_hash: 44,
    };
    let fp = save_fingerprint(&a);
    assert_eq!(fp, save_fingerprint(&a));
    assert_eq!(fp[..8], a.combined_hash().to_le_bytes());
    let b = net_app::LevelIdentity {
        name: "factory".to_owned(),
        geom_hash: 23,
        ..a.clone()
    };
    assert_ne!(fp, save_fingerprint(&b));
}

#[test]
fn section_policy_preserves_unknown_optional_and_refuses_required() {
    // Clean container: no unknown sections.
    let file = valid_container();
    assert!(validate_sections(&file).unwrap().is_empty());
    // Unknown optional section is preserved with its version and bytes.
    let mut file = valid_container();
    file.set_section(Section::new("Mods", 3, b"payload".to_vec()))
        .unwrap();
    let unknown = validate_sections(&file).unwrap();
    assert_eq!(unknown.len(), 1);
    assert_eq!(unknown[0].name, "Mods");
    assert_eq!(unknown[0].version, 3);
    assert_eq!(unknown[0].bytes, b"payload");
    // Unknown required section is refused.
    let mut file = valid_container();
    file.set_section(Section::new("Future", 1, vec![1, 2, 3]).required())
        .unwrap();
    let err = validate_sections(&file).unwrap_err();
    assert!(err.contains("unknown required section 'Future'"), "{err}");
    // Known section with a different payload version is refused.
    let mut file = valid_container();
    file.set_section(Section::new("World", 3, Vec::new()).required())
        .unwrap();
    let err = validate_sections(&file).unwrap_err();
    assert!(err.contains("section 'World' has payload version 3"), "{err}");
    // Missing required section is refused.
    let mut file = valid_container();
    assert!(file.remove_section("Items").is_some());
    let err = validate_sections(&file).unwrap_err();
    assert!(err.contains("missing required section 'Items'"), "{err}");
    // Container corruption: bad CRC, truncation and bad magic never panic.
    let encoded = valid_container().encode().unwrap();
    let mut bad_crc = encoded.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    let err = SaveFile::parse(&bad_crc).unwrap_err().to_string();
    assert!(err.to_lowercase().contains("checksum"), "{err}");
    assert!(SaveFile::parse(&encoded[..encoded.len() / 2]).is_err());
    let mut bad_magic = encoded.clone();
    bad_magic[0] = b'X';
    assert!(SaveFile::parse(&bad_magic).is_err());
}

// ---- real-level tests ----------------------------------------------------------------

fn unique_slot(tag: &str) -> String {
    format!("gwe-test-ded-{tag}-{}", std::process::id())
}

fn resumable_client(addr: &str, name: &str, identity: &net_app::LevelIdentity) -> NetSession {
    let mut client = NetSession::client(addr, name, identity.clone()).expect("client");
    client.enable_session_resume();
    client
}

fn moved_state(peer: gwe_net::PeerId, position: [f32; 3]) -> PlayerState {
    PlayerState {
        gait_phase: None,
        peer,
        acked_seq: 0,
        position,
        velocity: [0.0; 3],
        yaw: 0.5,
        pitch: -0.25,
        grounded: true,
        flags: 1,
    }
}

#[test]
fn dedicated_save_slot_players_items_intents_and_resume_after_load() {
    if !real_assets() {
        return;
    }
    let level = "factory";
    let slot = unique_slot("players");
    let profile = TempProfile::new("save-players");
    let manager = profile.slot_manager();
    let mut options = dedicated_options(level);
    options.root = profile.path_str();
    options.sim.agents = 16;
    options.sim.no_nav = true;
    options.sim.combat = true;
    options.demo_item = true;
    options.cli.reconnect_grace_s = Some(30);
    options.save = Some(slot.clone());
    let mut server = DedicatedServer::start(&options).expect("start");
    let addr = server.connect_addr().expect("addr");
    let identity = real_identity(level);
    let mut alice = resumable_client(&addr, "Alice", &identity);
    let joined = pump_until(&mut server, &mut [&mut alice], |session, clients| {
        session.joined_count() == 1
            && clients[0].is_connected()
            && clients[0].session_token().is_some()
    });
    assert!(joined, "resumable client must join");
    let peer = alice.assigned_peer().unwrap();
    let token = alice.session_token().unwrap();
    // Let the demo item be placed next to the first joined client.
    for _ in 0..6 {
        server.tick_once();
        alice.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    let spawn = server
        .session()
        .server_players()
        .unwrap()
        .state_of(peer)
        .unwrap()
        .position;
    let moved = [spawn[0] + 2.0, spawn[1], spawn[2] + 1.0];
    server
        .session_mut()
        .server_players_mut()
        .unwrap()
        .set_peer_state(peer, moved_state(peer, moved));
    // One accepted shot -> ammo 29, last intent seq 1, fire cooldown recorded.
    alice
        .send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("fire");
    for _ in 0..30 {
        server.tick_once();
        alice.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(server.session().authority().peer_ammo(peer), Some(29));
    // Pick up the demo item through the authoritative store (taken_by + inventory).
    let demo_key = ITEM_KEY_BASE + 999_999;
    assert_eq!(server.session().authority().items().items().len(), 1);
    let picked = server
        .session_mut()
        .authority_mut()
        .items_mut()
        .pickup(demo_key, peer)
        .expect("demo item pickup");
    assert_eq!(picked.taken_by, Some(peer));
    // Disconnect so the session is held in grace (token), then save at shutdown.
    alice.shutdown();
    let held = pump_until(&mut server, &mut [&mut alice], |session, _| {
        session.reconnect_stats().active_grace == 1 && session.joined_count() == 0
    });
    assert!(held, "session held in grace before the save");
    let summary = server.finish();
    let saved = summary.save.clone().expect("save written");
    assert_eq!(saved.slot, slot);
    assert_eq!(saved.players, 1);
    assert_eq!(saved.items, 1);
    assert_eq!(
        saved.sections,
        vec!["Intents", "Items", "Meta", "Players", "World"]
    );
    assert_eq!(saved.tick, summary.sim_tick);
    assert!(saved.bytes > 0);
    drop(server);

    // ---- load into a fresh server ----
    let mut options2 = options.clone();
    options2.save = None;
    options2.load = Some(slot.clone());
    let mut server2 = DedicatedServer::start(&options2).expect("load");
    let info = server2.loaded_save().expect("loaded info").clone();
    assert!(!info.legacy);
    assert_eq!(info.slot, slot);
    assert_eq!(info.players, 1);
    assert_eq!(info.held_players, 1);
    assert_eq!(info.dropped_players, 0);
    assert_eq!(info.items, 1);
    assert_eq!(info.tick, summary.sim_tick);
    let restored = server2
        .session()
        .server_players()
        .unwrap()
        .state_of(peer)
        .expect("restored peer state");
    assert_eq!(restored.position, moved, "player position restored");
    assert_eq!(restored.yaw, 0.5);
    assert_eq!(restored.pitch, -0.25);
    assert_eq!(server2.session().authority().peer_ammo(peer), Some(29));
    let item = server2
        .session()
        .authority()
        .items()
        .item(demo_key)
        .expect("item restored");
    assert_eq!(item.taken_by, Some(peer));
    assert_eq!(
        server2.session().authority().items().peer_inventory(peer),
        &[("medkit".to_owned(), 1)]
    );
    assert_eq!(server2.session().reconnect_stats().active_grace, 1);
    // No duplicate pickup after the load: the item stays taken, the inventory unchanged.
    assert!(server2
        .session_mut()
        .authority_mut()
        .items_mut()
        .pickup(demo_key, peer)
        .is_none());
    assert_eq!(
        server2.session().authority().items().peer_inventory(peer),
        &[("medkit".to_owned(), 1)]
    );

    // ---- reconnect with the saved token resumes into the restored state ----
    let addr2 = server2.connect_addr().expect("addr2");
    let mut alice2 = NetSession::client(&addr2, "Alice", identity.clone()).expect("alice2");
    alice2.resume_with_token(token);
    let resumed = pump_until(&mut server2, &mut [&mut alice2], |session, clients| {
        session.joined_count() == 1
            && clients[0].is_connected()
            && clients[0].session_token().is_some()
    });
    assert!(resumed, "saved token must resume after a load");
    assert_eq!(alice2.session_token(), Some(token));
    assert!(alice2.resumed_from_peer().is_some());
    let new_peer = alice2.assigned_peer().unwrap();
    let resumed_state = server2
        .session()
        .server_players()
        .unwrap()
        .state_of(new_peer)
        .expect("resumed state");
    assert_eq!(resumed_state.position, moved, "position restored on resume");
    assert_eq!(server2.session().authority().peer_ammo(new_peer), Some(29));
    // Full baseline resync after the resume.
    for _ in 0..20 {
        server2.tick_once();
        alice2.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(alice2.replicated_count() > 0, "full resync after resume");
    assert!(alice2.client_replication_stats().full_snapshots >= 1);
    // Replay of the old intent seq 1 is rejected as a duplicate (seq watermark persisted).
    alice2
        .send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("replay");
    for _ in 0..25 {
        server2.tick_once();
        alice2.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(server2.session().authority().peer_ammo(new_peer), Some(29));
    assert!(
        server2
            .session()
            .intent_stats()
            .rejected_by
            .get("duplicate")
            .copied()
            .unwrap_or(0)
            >= 1,
        "replayed seq must be rejected as duplicate"
    );
    let summary2 = server2.finish();
    eprintln!(
        "dedicated save/load: slot '{}' bytes={} sections={:?} tick={} players={} items={} | load: players={} held={} dropped={} items={} read={:.2} ms decode={:.2} ms world={:.2} ms session={:.2} ms | resumed={}",
        saved.slot,
        saved.bytes,
        saved.sections,
        saved.tick,
        saved.players,
        saved.items,
        info.players,
        info.held_players,
        info.dropped_players,
        info.items,
        info.read_ms,
        info.decode_ms,
        info.apply_world_ms,
        info.apply_session_ms,
        summary2.reconnect_resumed
    );
    assert_eq!(summary2.reconnect_resumed, 1);
    let _ = manager.delete(&slot);
}

#[test]
fn dedicated_save_load_without_grace_drops_players_but_keeps_items() {
    if !real_assets() {
        return;
    }
    let level = "factory";
    let slot = unique_slot("nograce");
    let profile = TempProfile::new("save-nograce");
    let manager = profile.slot_manager();
    let mut options = dedicated_options(level);
    options.root = profile.path_str();
    options.sim.agents = 16;
    options.sim.no_nav = true;
    options.demo_item = true;
    options.cli.reconnect_grace_s = Some(30);
    options.save = Some(slot.clone());
    let mut server = DedicatedServer::start(&options).expect("start");
    let addr = server.connect_addr().expect("addr");
    let identity = real_identity(level);
    let mut alice = resumable_client(&addr, "Alice", &identity);
    let joined = pump_until(&mut server, &mut [&mut alice], |session, clients| {
        session.joined_count() == 1
            && clients[0].is_connected()
            && clients[0].session_token().is_some()
    });
    assert!(joined);
    let peer = alice.assigned_peer().unwrap();
    for _ in 0..6 {
        server.tick_once();
        alice.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    let spawn = server
        .session()
        .server_players()
        .unwrap()
        .state_of(peer)
        .unwrap()
        .position;
    let moved = [spawn[0] + 3.0, spawn[1], spawn[2]];
    server
        .session_mut()
        .server_players_mut()
        .unwrap()
        .set_peer_state(peer, moved_state(peer, moved));
    let demo_key = ITEM_KEY_BASE + 999_999;
    server
        .session_mut()
        .authority_mut()
        .items_mut()
        .pickup(demo_key, peer)
        .expect("pickup");
    // Save while the client is still joined (it owns a token -> full grace window stored).
    let summary = server.finish();
    let saved = summary.save.clone().expect("save written");
    assert_eq!(saved.players, 1);
    drop(server);

    // Load with the reconnect grace disabled: players start fresh, items stay taken.
    let mut options2 = options.clone();
    options2.save = None;
    options2.load = Some(slot.clone());
    options2.cli.reconnect_grace_s = Some(0);
    options2.demo_item = true;
    let mut server2 = DedicatedServer::start(&options2).expect("load");
    let info = server2.loaded_save().expect("loaded info").clone();
    assert_eq!(info.players, 1);
    assert_eq!(info.held_players, 0);
    assert_eq!(info.dropped_players, 1);
    assert_eq!(server2.session().reconnect_stats().active_grace, 0);
    let item = server2
        .session()
        .authority()
        .items()
        .item(demo_key)
        .expect("item restored");
    // Plan 69 C1: the dropped owner leaves no binding; the item stays taken.
    assert!(item.taken, "taken state persists");
    assert_eq!(item.taken_by, None, "dropped owner leaves no binding");
    assert!(
        server2
            .session()
            .authority()
            .items()
            .peer_inventory(peer)
            .is_empty(),
        "dropped peer inventory is gone"
    );
    assert!(
        server2
            .session()
            .server_players()
            .unwrap()
            .state_of(peer)
            .is_none(),
        "no stale player state"
    );
    // A fresh client spawns at the level focus with full ammo.
    let addr2 = server2.connect_addr().expect("addr2");
    let mut bob = NetSession::client(&addr2, "Bob", identity.clone()).expect("bob");
    let joined = pump_until(&mut server2, &mut [&mut bob], |session, clients| {
        session.joined_count() == 1 && clients[0].is_connected()
    });
    assert!(joined);
    let bob_peer = bob.assigned_peer().unwrap();
    assert_eq!(
        server2.session().authority().peer_ammo(bob_peer),
        Some(gwe_net_session::net_app::intents::MAX_AMMO)
    );
    let bob_pos = server2
        .session()
        .server_players()
        .unwrap()
        .state_of(bob_peer)
        .unwrap()
        .position;
    assert!(
        (bob_pos[0] - moved[0]).abs() > 1.0,
        "fresh spawn must not inherit the saved position: {bob_pos:?}"
    );
    // The item is still taken: the fresh client cannot pick it up either.
    assert!(server2
        .session_mut()
        .authority_mut()
        .items_mut()
        .pickup(demo_key, bob_peer)
        .is_none());
    let summary2 = server2.finish();
    assert_eq!(summary2.reconnect_resumed, 0);
    let _ = manager.delete(&slot);
}

#[test]
fn dedicated_save_load_continuation_is_deterministic() {
    if !real_assets() {
        return;
    }
    let slot = unique_slot("det");
    let profile = TempProfile::new("save-det");
    let mut options = dedicated_options("factory");
    options.root = profile.path_str();
    options.sim.agents = 8;
    options.sim.no_nav = true;
    options.demo_item = false;
    // Reference run: 14 ticks from scratch without any save/load.
    let mut reference = DedicatedServer::start(&options).expect("reference");
    for _ in 0..14 {
        reference.tick_once();
    }
    let ref_tick = reference.sim().tick;
    let ref_positions: Vec<[f32; 3]> = (0..reference.sim().agent_count())
        .filter_map(|agent| reference.sim().agent_position(agent).map(|p| [p.x, p.y, p.z]))
        .collect();
    let _ = reference.finish();
    // Saved run: 10 ticks, save, load, 4 more ticks.
    let mut first = DedicatedServer::start(&DedicatedOptions {
        save: Some(slot.clone()),
        ..options.clone()
    })
    .expect("first");
    for _ in 0..10 {
        first.tick_once();
    }
    let saved_tick = first.sim().tick;
    let summary = first.finish();
    assert!(summary.save.is_some());
    drop(first);
    let mut second = DedicatedServer::start(&DedicatedOptions {
        load: Some(slot.clone()),
        ..options.clone()
    })
    .expect("second");
    assert_eq!(second.sim().tick, saved_tick);
    for _ in 0..4 {
        second.tick_once();
    }
    assert_eq!(second.sim().tick, ref_tick, "continued tick equals the reference run");
    let loaded_positions: Vec<[f32; 3]> = (0..second.sim().agent_count())
        .filter_map(|agent| second.sim().agent_position(agent).map(|p| [p.x, p.y, p.z]))
        .collect();
    assert_eq!(loaded_positions.len(), ref_positions.len());
    for (index, (a, b)) in ref_positions.iter().zip(loaded_positions.iter()).enumerate() {
        assert_eq!(
            a.map(f32::to_bits),
            b.map(f32::to_bits),
            "agent {index} position after save -> load -> 4 ticks must match the reference"
        );
    }
    let summary2 = second.finish();
    assert_eq!(summary2.sim_tick, ref_tick);
}

#[test]
fn dedicated_save_load_legacy_unknown_sections_and_corruption() {
    if !real_assets() {
        return;
    }
    let slot = unique_slot("compat");
    let profile = TempProfile::new("save-compat");
    let manager = profile.slot_manager();
    let mut options = dedicated_options("factory");
    options.sim.agents = 8;
    options.root = profile.path_str();
    options.sim.no_nav = true;
    options.demo_item = false;
    // Create a base save slot (10 ticks).
    let mut base = DedicatedServer::start(&DedicatedOptions {
        save: Some(slot.clone()),
        ..options.clone()
    })
    .expect("base");
    for _ in 0..10 {
        base.tick_once();
    }
    let base_tick = base.sim().tick;
    let _ = base.finish();
    drop(base);
    let file = manager.load(&slot).expect("slot parse");
    let world_bytes = file.section_bytes("World").expect("world section").to_vec();

    // ---- legacy GWESNAP file by path: world-only load with a warning ----
    let legacy_dir = profile.root().join("legacy");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    let legacy_path = legacy_dir.join("server.snap");
    std::fs::write(&legacy_path, &world_bytes).unwrap();
    let mut legacy = DedicatedServer::start(&DedicatedOptions {
        load: Some(legacy_path.to_string_lossy().to_string()),
        ..options.clone()
    })
    .expect("legacy load");
    let info = legacy.loaded_save().expect("legacy info").clone();
    assert!(info.legacy);
    assert_eq!(info.tick, base_tick);
    assert_eq!(info.players, 0);
    assert_eq!(legacy.sim().tick, base_tick);
    let _ = legacy.finish();

    // ---- a slot holding a legacy GWESNAP file is refused with a clear message ----
    let legacy_slot = unique_slot("legacy");
    let legacy_slot_path = manager.path_for(&legacy_slot).unwrap();
    std::fs::create_dir_all(legacy_slot_path.parent().unwrap()).unwrap();
    std::fs::write(&legacy_slot_path, &world_bytes).unwrap();
    let err = DedicatedServer::start(&DedicatedOptions {
        load: Some(legacy_slot.clone()),
        ..options.clone()
    })
    .err()
    .expect("legacy slot refused");
    assert!(err.contains("legacy GWESNAP snapshot"), "{err}");
    let _ = std::fs::remove_file(&legacy_slot_path);

    // ---- unknown optional section is preserved and written back ----
    let mut patched = manager.load(&slot).expect("reload");
    patched
        .set_section(Section::new("Mods", 4, b"mod-payload".to_vec()))
        .unwrap();
    manager.save(&slot, &patched).expect("rewrite with Mods");
    let mut with_mods = DedicatedServer::start(&DedicatedOptions {
        load: Some(slot.clone()),
        save: Some(slot.clone()),
        ..options.clone()
    })
    .expect("load with unknown optional section");
    let info = with_mods.loaded_save().expect("info").clone();
    assert_eq!(info.unknown_sections, vec!["Mods".to_owned()]);
    assert_eq!(info.sections.len(), 6);
    let summary = with_mods.finish();
    let saved = summary.save.expect("save written");
    assert_eq!(saved.unknown_sections, vec!["Mods".to_owned()]);
    let rewritten = manager.load(&slot).expect("parse rewritten slot");
    let mods = rewritten.section("Mods").expect("Mods preserved on re-save");
    assert_eq!(mods.version, 4);
    assert_eq!(mods.bytes, b"mod-payload");

    // ---- unknown required section is refused ----
    let mut patched = manager.load(&slot).expect("reload");
    patched
        .set_section(Section::new("Future", 1, b"x".to_vec()).required())
        .unwrap();
    manager.save(&slot, &patched).expect("rewrite with Future");
    let err = DedicatedServer::start(&DedicatedOptions {
        load: Some(slot.clone()),
        ..options.clone()
    })
    .err()
    .expect("unknown required refused");
    assert!(err.contains("unknown required section 'Future'"), "{err}");

    // ---- corrupted CRC and truncation are rejected before any state change ----
    let mut patched = manager.load(&slot).expect("reload");
    patched.remove_section("Future");
    manager.save(&slot, &patched).expect("clean rewrite");
    let raw = std::fs::read(manager.path_for(&slot).unwrap()).unwrap();
    let mut bad_crc = raw.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;
    std::fs::write(manager.path_for(&slot).unwrap(), &bad_crc).unwrap();
    let err = DedicatedServer::start(&DedicatedOptions {
        load: Some(slot.clone()),
        ..options.clone()
    })
    .err()
    .expect("bad crc refused");
    assert!(err.to_lowercase().contains("checksum"), "{err}");
    std::fs::write(manager.path_for(&slot).unwrap(), &raw[..raw.len() / 2]).unwrap();
    let err = DedicatedServer::start(&DedicatedOptions {
        load: Some(slot.clone()),
        ..options.clone()
    })
    .err()
    .expect("truncated refused");
    assert!(err.contains("--load"), "{err}");
    // Restore the valid slot for the config mismatch checks.
    std::fs::write(manager.path_for(&slot).unwrap(), &raw).unwrap();

    // ---- configuration mismatches ----
    let mut wrong_level = options.clone();
    wrong_level.cli.level = Some("labx8".to_owned());
    wrong_level.load = Some(slot.clone());
    let labx8 = std::path::Path::new(REAL_ROOT)
        .join("gamedata")
        .join("levels")
        .join("labx8")
        .join("level.cform")
        .is_file();
    if labx8 {
        let err = DedicatedServer::start(&wrong_level).err().expect("level mismatch");
        assert!(err.contains("is for level 'factory'"), "{err}");
    }
    let mut wrong_agents = options.clone();
    wrong_agents.sim.agents = 4;
    wrong_agents.load = Some(slot.clone());
    let err = DedicatedServer::start(&wrong_agents).err().expect("agents mismatch");
    assert!(err.contains("agent count mismatch"), "{err}");
    let mut wrong_fp = options.clone();
    wrong_fp.load = Some(slot.clone());
    let _ = wrong_fp;
    let _ = std::fs::remove_dir_all(&legacy_dir);
    let _ = manager.delete(&slot);
}

/// Plan 66 §8 C6: a refused mandatory `--save` must be distinguishable from "not requested"
/// and "written", must keep the final summary and the previous working slot intact, must be
/// idempotent in `finish`, and must make `run_cli` fail (the CLI maps that to a non-zero
/// exit code).
#[test]
fn dedicated_refused_save_is_reported_and_leaves_previous_slot_intact() {
    if !real_assets() {
        return;
    }
    // Isolated temp root whose `gamedata` is linked to the real assets (read-only use); the
    // `appdata/saves` directory can then be replaced by a regular file as in plan 66 §8.
    let root = temp_root("savefail");
    let gamedata = std::path::Path::new(REAL_ROOT).join("gamedata");
    let link = root.join("gamedata");
    let linked = {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&gamedata)
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&gamedata, &link).is_ok()
        }
        #[cfg(not(any(windows, unix)))]
        {
            false
        }
    };
    if !linked || !link.exists() {
        eprintln!("skipping refused-save test: cannot link gamedata into {}", root.display());
        let _ = std::fs::remove_dir_all(&root);
        return;
    }
    let finish_root = |root: &std::path::Path| {
        let _ = std::fs::remove_dir(root.join("gamedata"));
        let _ = std::fs::remove_dir_all(root);
    };

    let base = DedicatedOptions {
        root: root.to_string_lossy().to_string(),
        sim: SimSettings {
            agents: 2,
            no_nav: true,
            ..dedicated_options("factory").sim
        },
        demo_item: false,
        travel_route: Vec::new(),
        travel_wait_peers: 1,
        travel_squad: Vec::new(),
        ..dedicated_options("factory")
    };

    // 1) No --save requested: neither written nor failed.
    let mut clean = DedicatedServer::start(&DedicatedOptions {
        save: None,
        ..base.clone()
    })
    .expect("start without --save");
    let summary = clean.finish();
    assert!(summary.save.is_none(), "no save written: {:?}", summary.save);
    assert!(summary.save_failure.is_none(), "no save failure: {:?}", summary.save_failure);
    assert_eq!(clean.finish(), summary, "finish is idempotent");

    // 2) Successful save: recorded as written with no failure.
    let good_slot = format!("gwe-test-good-{}", std::process::id());
    let mut good = DedicatedServer::start(&DedicatedOptions {
        save: Some(good_slot.clone()),
        ..base.clone()
    })
    .expect("start good save");
    good.tick_once();
    let good_summary = good.finish();
    let written = good_summary.save.clone().expect("good slot written");
    assert_eq!(written.slot, good_slot);
    assert!(good_summary.save_failure.is_none());
    let good_file = root
        .join("appdata")
        .join("saves")
        .join(format!("{good_slot}.gwesave"));
    let good_bytes = std::fs::read(&good_file).expect("good slot file");
    assert!(!good_bytes.is_empty());

    // 3) A previous working slot stays intact when the next save is refused: block the
    // target path with a directory so the atomic rename cannot replace it.
    let bad_slot = format!("gwe-test-bad-{}", std::process::id());
    let bad_file = root
        .join("appdata")
        .join("saves")
        .join(format!("{bad_slot}.gwesave"));
    std::fs::create_dir(&bad_file).unwrap();
    let mut failing = DedicatedServer::start(&DedicatedOptions {
        save: Some(bad_slot.clone()),
        ..base.clone()
    })
    .expect("start failing save");
    for _ in 0..3 {
        failing.tick_once();
    }
    let failed_summary = failing.finish();
    let failure = failed_summary
        .save_failure
        .clone()
        .expect("refused save must be recorded with its reason");
    assert_eq!(failure.slot, bad_slot);
    assert!(!failure.error.is_empty(), "failure reason must be kept");
    assert!(failed_summary.save.is_none(), "failed save must not claim success");
    assert!(failed_summary.ticks >= 3, "ticks kept in the summary");
    assert_eq!(
        failing.finish(),
        failed_summary,
        "second finish returns the same failure summary"
    );
    assert!(
        std::fs::read(&good_file).expect("previous slot file") == good_bytes,
        "the previous working slot must stay untouched"
    );
    let line = format_summary(&failed_summary, failing.settings());
    assert!(
        line.contains("save failed") && line.contains(&bad_slot),
        "summary line must show the refused save: {line}"
    );
    drop(failing);

    // 4) §8 exact failure shape: `appdata/saves` itself is a regular file → every save is
    // refused and `run_cli` returns an error (main maps it to a non-zero exit code).
    let broken_root = temp_root("savefail-broken");
    let broken_link = broken_root.join("gamedata");
    let linked = {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&broken_link)
                .arg(&gamedata)
                .status()
                .map(|status| status.success())
                .unwrap_or(false)
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&gamedata, &broken_link).is_ok()
        }
        #[cfg(not(any(windows, unix)))]
        {
            false
        }
    };
    if linked && broken_link.exists() {
        let saves_path = broken_root.join("appdata").join("saves");
        std::fs::write(&saves_path, b"regular file in place of saves dir").unwrap();
        let broken_options = DedicatedOptions {
            root: broken_root.to_string_lossy().to_string(),
            frames: 1,
            save: Some(format!("smoke-{}", std::process::id())),
            ..base.clone()
        };
        // `run_cli` installs the signal handler, runs `--frames 1` and must return an error.
        let error = run_cli(&broken_options)
            .err()
            .expect("refused mandatory --save must make run_cli fail");
        assert!(error.contains("--save"), "{error}");
        assert!(error.contains("failed"), "{error}");
        assert_eq!(
            std::fs::read(&saves_path).unwrap(),
            b"regular file in place of saves dir",
            "the blocking file must stay untouched"
        );
        let _ = std::fs::remove_dir(&broken_link);
        let _ = std::fs::remove_dir_all(&broken_root);
    } else {
        eprintln!("skipping §8 blocked-saves check: cannot link gamedata");
    }

    let _ = std::fs::remove_dir_all(&bad_file);
    finish_root(&root);
}
#[path = "orders_restart.rs"]
mod orders_restart;

#[path = "orders_travel.rs"]
mod orders_travel;
