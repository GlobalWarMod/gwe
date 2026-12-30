use std::sync::atomic::AtomicBool;
use std::time::Duration;

use gwe_net_session::net_app::{self, replication};
use gwe_net_session::player::PlayerConfig;
use gwe_net_session::water_field::WaterField;

use super::*;

#[test]
fn dedicated_two_clients_move_intents_events_replication_and_limits() {
    use gwe_net::{Intent, Tick};
    if !real_assets() {
        return;
    }
    let level = "factory";
    let options = dedicated_options(level);
    let mut server = DedicatedServer::start(&options).expect("start dedicated server");
    assert_eq!(server.settings().max_clients, 2);
    assert_eq!(server.level(), level);
    let addr = server.connect_addr().expect("connect addr");
    assert!(addr.starts_with("127.0.0.1:"), "{addr}");
    let identity = real_identity(level);
    let player_cfg = PlayerConfig::from_root(REAL_ROOT);
    let focus = level_focus(REAL_ROOT, level);

    // ---- level mismatch rejections while a free slot exists (application handshake) --
    let mut wrong_level = NetSession::client(
        &addr,
        "WrongLevel",
        net_app::LevelIdentity {
            name: "labx8".to_owned(),
            ..identity.clone()
        },
    )
    .expect("wrong level client");
    let rejected_level = pump_until(&mut server, &mut [&mut wrong_level], |_, clients| {
        clients[0].fatal().is_some()
    });
    assert!(rejected_level, "wrong level client must be rejected");
    let fatal = wrong_level.take_fatal().expect("reject fatal");
    assert!(fatal.contains("level mismatch"), "{fatal}");
    let mut wrong_geom_identity = identity.clone();
    wrong_geom_identity.geom_hash ^= 0xdead_beef;
    let mut wrong_geom =
        NetSession::client(&addr, "WrongGeom", wrong_geom_identity).expect("wrong geom client");
    let rejected_geom = pump_until(&mut server, &mut [&mut wrong_geom], |_, clients| {
        clients[0].fatal().is_some()
    });
    assert!(rejected_geom, "wrong geom hash client must be rejected");
    let fatal = wrong_geom.take_fatal().expect("reject fatal");
    assert!(fatal.contains("level.geom hash mismatch"), "{fatal}");
    assert_eq!(
        server.session().host_session_counts().2,
        2,
        "two rejected handshakes"
    );
    assert_eq!(server.session().joined_count(), 0);
    wrong_level.shutdown();
    wrong_geom.shutdown();

    // ---- two clients join ------------------------------------------------------------
    let mut alice = NetSession::client(&addr, "Alice", identity.clone()).expect("alice");
    let mut bob = NetSession::client(&addr, "Bob", identity.clone()).expect("bob");
    alice
        .configure_players(REAL_ROOT, level, player_cfg, focus, WaterField::default())
        .expect("alice predictor");
    bob.configure_players(REAL_ROOT, level, player_cfg, focus, WaterField::default())
        .expect("bob predictor");
    let joined = pump_until(&mut server, &mut [&mut alice, &mut bob], |session, clients| {
        session.joined_count() == 2 && clients.iter().all(|c| c.is_connected())
    });
    assert!(joined, "both clients must join the dedicated server");
    let (alice_peer, bob_peer) = (
        alice.assigned_peer().expect("alice peer"),
        bob.assigned_peer().expect("bob peer"),
    );
    assert_ne!(alice_peer, bob_peer);

    // ---- max clients: a third transport connection has no slot and never joins ------
    let mut third = NetSession::client(&addr, "Third", identity.clone()).expect("third");
    for _ in 0..200 {
        server.tick_once();
        third.poll();
        alice.poll();
        bob.poll();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !third.is_connected(),
        "third client must not join a full server"
    );
    assert_eq!(server.session().joined_count(), 2);
    third.shutdown();

    // ---- malformed / oversized datagrams are ignored --------------------------------
    {
        let raw = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port: u16 = addr.rsplit(':').next().unwrap().parse().unwrap();
        let dest = format!("127.0.0.1:{port}");
        let garbage: [&[u8]; 4] =
            [&[0u8; 1], &[0xff; 8], &[0x04, 0x00, 0x00, 0x00], &[0x5a; 64]];
        for _ in 0..4 {
            for bytes in garbage {
                let _ = raw.send_to(bytes, &dest);
            }
            // Oversized datagram (> MTU) and a burst of zeroed payloads.
            let _ = raw.send_to(&vec![0xa5u8; 1400], &dest);
            let _ = raw.send_to(&vec![0u8; 200], &dest);
        }
    }

    // ---- authoritative spawn of the joined clients ----------------------------------
    let spawn = server
        .session()
        .server_players()
        .expect("server players")
        .state_of(alice_peer)
        .expect("alice server state")
        .position;

    // Pick an agent with a clear line of sight from ~1 m away (same probe the 22C fire
    // tests use) and place Bob next to it: the dedicated spawn is enclosed on `factory`
    // (no LOS to any agent from there), and a client's authoritative state can be set
    // from the host side (`ServerPlayers::set_peer_state`) as long as it sends no input.
    let shot = {
        let sim = server.sim();
        (0..sim.agent_count()).find_map(|agent| {
            let pos = sim.agent_position(agent)?;
            for offset in [
                [0.8f32, 0.6, 0.0],
                [0.0, 0.6, 0.8],
                [-0.8, 0.6, 0.0],
                [0.0, 1.0, 0.0],
            ] {
                let from = [pos.x + offset[0], pos.y + offset[1], pos.z + offset[2]];
                if sim.net_line_of_sight(from, agent) {
                    return Some((agent, from));
                }
            }
            None
        })
    };
    let (target_agent, shot_from) = shot.expect("a factory agent with LOS from ~1 m");
    let target_pos = server
        .sim()
        .agent_position(target_agent)
        .expect("target position");
    eprintln!(
        "dedicated test: spawn [{:.2}, {:.2}, {:.2}], target agent {target_agent} at {:.2?}, shot from {:.2?}",
        spawn[0], spawn[1], spawn[2], target_pos, shot_from
    );
    // Bob's authoritative feet: 0.9 m below the computed chest/eye origin.
    server
        .session_mut()
        .server_players_mut()
        .expect("server players")
        .set_peer_state(
            bob_peer,
            gwe_net::PlayerState {
                gait_phase: None,
                peer: bob_peer,
                acked_seq: 0,
                position: [shot_from[0], shot_from[1] - 0.9, shot_from[2]],
                velocity: [0.0; 3],
                yaw: 0.0,
                pitch: 0.0,
                grounded: true,
                flags: 0,
            },
        );

    // Alice predicts on the same level geometry as the server (real cform trimesh).
    let (mut world_a, mut player_a) = {
        let (mut world, foliage) =
            gwe_net_session::player::load_level_physics_with_foliage(REAL_ROOT, level, &player_cfg)
                .expect("alice level physics");
        let player = gwe_net_session::player::PlayerSystem::new_shared(
            &mut world,
            player_cfg,
            focus,
            foliage,
            WaterField::default(),
        )
        .expect("alice player");
        (world, player)
    };


    let fixed_dt = 1.0f32 / 60.0;
    let mut alice_seq = 0u32;
    let mut bob_seq = 0u32;
    let mut pickup_sent = false;
    let mut sound_sent = false;
    let mut target_shot_sent = false;
    let mut damage_shots = 0u32;
    let mut target_object = None;
    let mut item_object: Option<(u32, [f32; 3])> = None;
    let mut saw_npcs = false;
    let mut saw_other_player = false;
    let frames = 200u64;
    for frame in 0..frames {
        // Clients: poll, then predict one 60 Hz step with synthetic movement input.
        alice.poll();
        if let Err(error) = alice.step_local_player(
            &auto_input(frame),
            fixed_dt,
            false,
            &mut player_a,
            Some(&mut world_a),
        ) {
            panic!("alice step failed: {error}");
        }
        bob.poll();
        // Server tick: poll (handshake/input/player pump) + intents + world + replication.
        server.tick_once();
        alice.poll();
        bob.poll();

        let alice_objs = alice.replicated_objects();
        if alice_objs
            .iter()
            .any(|(_, kind, _)| *kind == replication::KIND_NPC)
        {
            saw_npcs = true;
        }
        if alice.remote_players().contains(bob_peer)
            && bob.remote_players().contains(alice_peer)
        {
            saw_other_player = true;
        }
        if item_object.is_none() {
            item_object = alice_objs
                .iter()
                .find(|(_, kind, _)| *kind == replication::KIND_ITEM)
                .map(|(id, _, state)| (*id, state.position));
        }
        if target_object.is_none() {
            // Nearest alive NPC to the target position at the first snapshot (agents move
            // after spawn; the nearest by position is the chosen target).
            target_object = alice_objs
                .iter()
                .filter(|(_, kind, state)| {
                    *kind == replication::KIND_NPC
                        && state.flags & replication::FLAG_ALIVE != 0
                })
                .min_by(|a, b| {
                    let pa = a.2.position;
                    let pb = b.2.position;
                    let da = (pa[0] - target_pos[0]).powi(2)
                        + (pa[1] - target_pos[1]).powi(2)
                        + (pa[2] - target_pos[2]).powi(2);
                    let db = (pb[0] - target_pos[0]).powi(2)
                        + (pb[1] - target_pos[1]).powi(2)
                        + (pb[2] - target_pos[2]).powi(2);
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(id, _, _)| *id);
        }
        // Pickup: once the demo item is replicated and the player is within 4 m.
        let a_pos = alice
            .predictor()
            .and_then(|p| p.authoritative_position())
            .unwrap_or(spawn);
        if !pickup_sent {
            if let Some((item_id, item_pos)) = item_object {
                let d = ((item_pos[0] - a_pos[0]).powi(2)
                    + (item_pos[1] - a_pos[1]).powi(2)
                    + (item_pos[2] - a_pos[2]).powi(2))
                .sqrt();
                if d <= 3.5 && alice.client_event_stats().picked == 0 {
                    alice_seq += 1;
                    let _ = alice.send_intent(Intent::pickup(
                        alice_seq,
                        Tick::new(u64::from(alice_seq)),
                        item_id,
                    ));
                    pickup_sent = true;
                }
            }
        }
        // Bob's intents: first shot at the target (Damage), then one aim-only shot
        // (Sound), then more shots at the target — all ~300 ms apart (> 250 ms cooldown).
        if frame >= 2 && frame % 18 == 3 {
            if !target_shot_sent {
                if let Some(obj) = target_object {
                    bob_seq += 1;
                    let _ = bob.send_intent(Intent::fire(
                        bob_seq,
                        Tick::new(u64::from(bob_seq)),
                        obj,
                        0.0,
                        0.0,
                    ));
                    damage_shots += 1;
                    target_shot_sent = true;
                }
            } else if !sound_sent {
                bob_seq += 1;
                let _ = bob.send_intent(Intent::fire(
                    bob_seq,
                    Tick::new(u64::from(bob_seq)),
                    0,
                    0.0,
                    0.0,
                ));
                sound_sent = true;
            } else if damage_shots < 8 && damage_shots > 0 {
                if let Some(obj) = target_object {
                    bob_seq += 1;
                    let _ = bob.send_intent(Intent::fire(
                        bob_seq,
                        Tick::new(u64::from(bob_seq)),
                        obj,
                        0.0,
                        0.0,
                    ));
                    damage_shots += 1;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }

    // Let pending events/acks drain.
    for _ in 0..20 {
        server.tick_once();
        alice.poll();
        bob.poll();
        std::thread::sleep(Duration::from_millis(2));
    }

    // Authoritative movement from the server's own player state (stable after the drain).
    let alice_end = server
        .session()
        .server_players()
        .expect("server players")
        .state_of(alice_peer)
        .expect("alice end state")
        .position;
    let alice_moved =
        ((alice_end[0] - spawn[0]).powi(2) + (alice_end[2] - spawn[2]).powi(2)).sqrt();
    let alice_stats = alice.client_event_stats();
    let bob_stats = bob.client_event_stats();
    let alice_pred = alice.predictor_stats().expect("alice predictor stats");
    let alice_repl = alice.client_replication_stats();
    eprintln!(
        "dedicated test after {frames} frames: alice moved {alice_moved:.2} m (pred err {:.3} m, acks {}, snap {}), alice stats {:?}, bob stats {:?}, alice repl {:?}, pickup_sent {pickup_sent}, target_shot_sent {target_shot_sent}, damage_shots {damage_shots}",
        alice_pred.max_error_m,
        alice_pred.acks_received,
        alice_pred.snapped,
        alice_stats,
        bob_stats,
        alice_repl
    );
    assert!(saw_npcs, "clients must see replicated NPCs");
    assert!(
        saw_other_player,
        "clients must see each other as remote players"
    );
    assert!(alice_moved > 1.0, "alice moved {alice_moved} m on the server");
    assert!(
        alice_pred.acks_received > 30,
        "server acknowledged alice input commands: {}",
        alice_pred.acks_received
    );
    assert!(
        alice_stats.sounds >= 1 || bob_stats.sounds >= 1,
        "aim-only fire => Sound event (alice {alice_stats:?}, bob {bob_stats:?})"
    );
    assert!(
        alice_stats.picked >= 1 || bob_stats.picked >= 1,
        "pickup event must reach a client (alice {alice_stats:?}, bob {bob_stats:?}, item {item_object:?})"
    );
    assert!(
        alice_stats.damage >= 1 || bob_stats.damage >= 1,
        "fire at NPC => Damage event (alice {alice_stats:?}, bob {bob_stats:?}, target {target_agent}, shots {damage_shots})"
    );
    assert!(
        alice_repl.deltas_applied > 0 || alice_repl.full_snapshots > 0,
        "alice applied snapshots: {alice_repl:?}"
    );

    // ---- leave: both clients disconnect, the server cleans up ------------------------
    alice.shutdown();
    bob.shutdown();
    for _ in 0..120 {
        server.tick_once();
        if server.session().joined_count() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        server.session().joined_count(),
        0,
        "server removes disconnected clients"
    );
    let summary = server.finish();
    eprintln!("{}", format_summary(&summary, server.settings()));
    assert!(summary.joins >= 2, "joins {}", summary.joins);
    assert!(summary.leaves >= 2, "leaves {}", summary.leaves);
    assert!(summary.rejects >= 2, "rejects {}", summary.rejects);
    assert_eq!(summary.clients, 0);
    assert!(
        summary.intents_received >= 1,
        "intents {}",
        summary.intents_received
    );
    assert!(
        summary.intents_accepted >= 1,
        "accepted {}",
        summary.intents_accepted
    );
    assert!(
        summary.intents_by_kind[4] >= 1,
        "pickup accepted {}",
        summary.intents_by_kind[4]
    );
    assert!(summary.damage > 0.0, "damage {}", summary.damage);
    assert!(summary.snapshots_sent > 0);
    assert!(summary.full_snapshots >= 1);
    assert!(summary.events_sent >= 2, "events {}", summary.events_sent);
    assert!(
        summary.player_ticks > 0,
        "player ticks {}",
        summary.player_ticks
    );
    assert!(summary.bytes_tx > 0 && summary.bytes_rx > 0);
    assert!(summary.tick_avg_ms > 0.0);
    assert!(summary.elapsed_s > 0.0);
}
#[test]
fn dedicated_shutdown_is_idempotent_and_logs_stopped() {
    if !real_assets() {
        return;
    }
    let mut options = dedicated_options("factory");
    options.sim.agents = 2;
    options.demo_item = false;
    let mut server = DedicatedServer::start(&options).expect("start");
    let summary = server.finish();
    assert!(summary.snapshots_sent == 0);
    assert_eq!(summary.joins, 0);
    let again = server.finish();
    assert_eq!(summary, again);
}

#[test]
fn dedicated_save_and_load_slot_roundtrip() {
    if !real_assets() {
        return;
    }
    let slot = format!("gwe-test-ded-snap-{}", std::process::id());
    let profile = TempProfile::new("int-snap");
    let manager = profile.slot_manager();
    let mut options = dedicated_options("factory");
    options.root = profile.path_str();
    options.sim.agents = 8;
    options.sim.no_nav = true;
    options.demo_item = false;
    options.frames = 20;
    options.save = Some(slot.clone());
    let mut first = DedicatedServer::start(&options).expect("start save run");
    let stop = AtomicBool::new(false);
    let summary = first.run_paced(&stop);
    assert_eq!(summary.ticks, 20);
    let saved = summary.save.clone().expect("save written");
    assert_eq!(saved.slot, slot);
    assert!(saved.bytes > 0, "save bytes {}", saved.bytes);
    assert!(
        saved.path.ends_with(&format!("{slot}.gwesave")),
        "{}",
        saved.path
    );
    assert_eq!(
        saved.sections,
        vec!["Intents", "Items", "Meta", "Players", "World"],
        "container sections (sorted by the container)"
    );
    assert_eq!(saved.players, 0);
    assert_eq!(saved.items, 0);
    let saved_tick = summary.sim_tick;
    assert!(saved_tick >= 20, "sim tick {saved_tick}");
    let saved_positions: Vec<[f32; 3]> = (0..first.sim().agent_count())
        .filter_map(|agent| {
            first
                .sim()
                .agent_position(agent)
                .map(|p| [p.x, p.y, p.z])
        })
        .collect();
    assert!(!saved_positions.is_empty());
    drop(first);

    // `--load <slot>`: the restored world starts at the saved tick with bit-identical positions.
    let mut options2 = options.clone();
    options2.frames = 3;
    options2.save = None;
    options2.load = Some(slot.clone());
    let mut second = DedicatedServer::start(&options2).expect("start load run");
    let info = second.loaded_save().expect("loaded save info").clone();
    assert!(!info.legacy);
    assert_eq!(info.slot, slot);
    assert_eq!(info.tick, saved_tick);
    assert_eq!(info.players, 0);
    assert_eq!(info.held_players, 0);
    assert_eq!(info.dropped_players, 0);
    assert_eq!(info.items, 0);
    assert_eq!(info.sections, saved.sections);
    assert_eq!(second.sim().tick, saved_tick, "restored tick");
    let loaded_positions: Vec<[f32; 3]> = (0..second.sim().agent_count())
        .filter_map(|agent| {
            second
                .sim()
                .agent_position(agent)
                .map(|p| [p.x, p.y, p.z])
        })
        .collect();
    assert_eq!(loaded_positions.len(), saved_positions.len());
    for (index, (a, b)) in saved_positions
        .iter()
        .zip(loaded_positions.iter())
        .enumerate()
    {
        assert_eq!(
            a.map(f32::to_bits),
            b.map(f32::to_bits),
            "agent {index} position must round-trip exactly"
        );
    }
    let summary2 = second.run_paced(&AtomicBool::new(false));
    assert_eq!(summary2.ticks, 3);
    assert_eq!(summary2.sim_tick, saved_tick + 3);
    assert!(summary2.save.is_none());
    drop(second);

    // Missing slot is a clear startup error.
    let mut options3 = options.clone();
    options3.save = None;
    options3.load = Some("gwe-missing-slot".to_owned());
    let err = DedicatedServer::start(&options3).err().expect("missing slot");
    assert!(err.contains("not found"), "{err}");

    // A file path is not a valid save slot name (`--save` writes GWESAVE slots only).
    let mut options4 = options;
    options4.save = Some("out.snap".to_owned());
    options4.load = None;
    options4.frames = 1;
    let err = DedicatedServer::start(&options4).err().expect("bad slot name");
    assert!(err.contains("invalid save slot name"), "{err}");
    let _ = manager.delete(&slot);
}