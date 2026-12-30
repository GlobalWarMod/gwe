//! Wave 23C: co-op scenario on `factory` + client reconnect/resume on the dedicated server.
//!
//! Deterministic scripted scenario (fixed synthetic inputs, no RNG in the loop): headless
//! dedicated server (`DedicatedServer`) + two `NetSession` clients with the shared Lua `gwe.net`
//! bridge installed:
//!
//! * both clients join, move (client prediction + authoritative `ServerPlayers`), see each
//!   other as remote players and the replicated NPCs/items;
//! * Bob shoots a `factory` NPC with line of sight until it dies (Damage/Death/Sound events);
//! * Alice picks up the demo `medkit` (ItemPicked, inventory, despawn);
//! * Alice sends a `coop_ready` RPC through the Lua bridge and receives the host `coop_ack`;
//! * both clients' replicated state for the killed NPC agrees and all events/state converge;
//! * a client dropping and reconnecting within grace restores its player/authority state and
//!   forces a full snapshot; after the grace expires a reconnect is a fresh join.
//!
//! Skipped when `D:\Games\GlobalWarRust` level assets are absent.

use std::time::{Duration, Instant};

use gwe_lua_api::{NetRpcValue, SharedNet};
use gwe_net_session::net_app::{replication, NetSession};
use gwe_net_session::player::PlayerConfig;
use gwe_net_session::water_field::WaterField;

use super::*;

fn replicated_id_of_kind(session: &NetSession, kind: u16) -> Option<u32> {
    session
        .replicated_objects()
        .into_iter()
        .find(|(_, k, _)| *k == kind)
        .map(|(id, _, _)| id)
}

fn auto_input(frame: u64) -> gwe_net_session::player::PlayerInput {
    use gwe_net_session::player::PlayerInput;
    PlayerInput {
        forward: 1.0,
        strafe: if frame % 90 > 55 { 0.4 } else { 0.0 },
        run: true,
        sprint: false,
        jump: frame % 170 == 40,
        jump_held: frame % 170 == 40,
        jump_release: false,
    }
}

#[test]
fn dedicated_coop_factory_scenario_consistency() {
    factory_coop(false);
}

#[test]
#[ignore = "requires installed GW campaign XML and scripts"]
fn dedicated_campaign_giver_death() {
    assert!(real_assets());
    factory_coop(true);
}

fn factory_coop(campaign: bool) {
    use gwe_net::{Intent, Tick};
    if !real_assets() {
        return;
    }
    let level = "factory";
    let mut options = dedicated_options(level);
    options.sim.agents = 64;
    options.sim.no_nav = true;
    options.sim.combat = true;
    options.demo_item = true;
    if campaign {
        options.sim.lua_module = Some("gwe_campaign".into());
        options.sim.lua_tick_interval = 1;
    }
    let mut server = DedicatedServer::start(&options).expect("start dedicated server");
    let addr = server.connect_addr().expect("connect addr");
    let identity = real_identity(level);
    let player_cfg = PlayerConfig::from_root(REAL_ROOT);
    let focus = level_focus(REAL_ROOT, level);

    // Lua `gwe.net` bridges on the host and both clients (RPC + named events).
    let host_net = SharedNet::new();
    server.session_mut().install_net_shared(host_net.clone());
    let alice_net = SharedNet::new();
    let bob_net = SharedNet::new();
    let mut alice = NetSession::client(&addr, "Alice", identity.clone()).expect("alice");
    let mut bob = NetSession::client(&addr, "Bob", identity.clone()).expect("bob");
    alice.install_net_shared(alice_net.clone());
    bob.install_net_shared(bob_net.clone());
    alice
        .configure_players(REAL_ROOT, level, player_cfg, focus, WaterField::default())
        .expect("alice predictor");
    bob.configure_players(REAL_ROOT, level, player_cfg, focus, WaterField::default())
        .expect("bob predictor");

    let joined = pump_until(&mut server, &mut [&mut alice, &mut bob], |session, clients| {
        session.joined_count() == 2 && clients.iter().all(|c| c.is_connected())
    });
    assert!(joined, "both clients must join the dedicated server");
    let alice_peer = alice.assigned_peer().expect("alice peer");
    let bob_peer = bob.assigned_peer().expect("bob peer");
    assert_ne!(alice_peer, bob_peer);

    // Alice's prediction world (same factory trimesh as the server) for movement.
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

    // Pick an NPC with a clear line of sight from ~1 m and place Bob next to it.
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
    let (target_agent, shot_from) = shot.expect("factory agent with LOS from ~1 m");
    let order = campaign.then(|| {
        let sim = server.sim();
        let (id, generation) = sim.agent_identity(target_agent).unwrap();
        let api = &sim.lua().unwrap().api;
        let d = api.dialogs();
        d.bind_supply_giver(Some((level, id.into(), generation.into())), "stalker");
        d.open("gwe_dynamic").unwrap();
        let task = d.live_delivery().unwrap().0;
        d.select(0).unwrap();
        d.close();
        assert!(d.quest_journal(None).iter().any(|q| q.id == task && q.stage == "active"));
        (task, api.inventory().money())
    });
    let target_pos = server
        .sim()
        .agent_position(target_agent)
        .expect("target position");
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

    let started = Instant::now();
    let fixed_dt = 1.0f32 / 60.0;
    let mut alice_seq = 0u32;
    let mut bob_seq = 0u32;
    let mut pickup_sent = false;
    let mut rpc_sent = false;
    let mut ack_seen = false;
    let mut target_object: Option<u32> = None;
    let mut item_object: Option<(u32, [f32; 3])> = None;
    let mut saw_npcs = false;
    let mut saw_other = false;
    let frames = 190u64;
    for frame in 0..frames {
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
        server.tick_once();
        alice.poll();
        bob.poll();

        // RPC: one coop_ready from Alice after both joined/heartbeat started.
        if !rpc_sent && frame >= 5 {
            let _ = alice_net.queue_rpc(None, "coop_ready", vec![NetRpcValue::Num(frame as f64)]);
            rpc_sent = true;
        }
        // Host answers coop_ready -> coop_ack back to the sender; pump into the bridge.
        if rpc_sent && !ack_seen {
            if let Some(call) = host_net
                .take_incoming_rpc()
                .into_iter()
                .find(|call| call.name == "coop_ready")
            {
                let _ = host_net.queue_rpc(
                    Some(call.sender),
                    "coop_ack",
                    vec![NetRpcValue::Num(call.sender as f64)],
                );
            }
            if alice_net
                .take_incoming_rpc()
                .iter()
                .any(|call| call.name == "coop_ack" && call.sender == 0)
            {
                ack_seen = true;
            }
        }
        let _ = bob_net.take_incoming_rpc();

        let alice_objs = alice.replicated_objects();
        let bob_objs = bob.replicated_objects();
        if alice_objs
            .iter()
            .any(|(_, kind, _)| *kind == replication::KIND_NPC)
        {
            saw_npcs = true;
        }
        if alice.remote_players().contains(bob_peer) && bob.remote_players().contains(alice_peer) {
            saw_other = true;
        }
        if item_object.is_none() {
            item_object = alice_objs
                .iter()
                .find(|(_, kind, _)| *kind == replication::KIND_ITEM)
                .map(|(id, _, state)| (*id, state.position));
        }
        if target_object.is_none() {
            target_object = alice_objs
                .iter()
                .filter(|(_, kind, state)| {
                    *kind == replication::KIND_NPC
                        && state.flags & replication::FLAG_ALIVE != 0
                })
                .min_by(|a, b| {
                    let pa = a.2.position;
                    let pb = b.2.position;
                    let da = (pa[0] - target_pos.x).powi(2)
                        + (pa[1] - target_pos.y).powi(2)
                        + (pa[2] - target_pos.z).powi(2);
                    let db = (pb[0] - target_pos.x).powi(2)
                        + (pb[1] - target_pos.y).powi(2)
                        + (pb[2] - target_pos.z).powi(2);
                    da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                })
                .map(|(id, _, _)| *id)
                .or_else(|| replicated_id_of_kind(&alice, replication::KIND_NPC));
        }

        // Alice picks up the medkit when in range.
        let a_pos = alice
            .predictor()
            .and_then(|p| p.authoritative_position())
            .unwrap_or([0.0; 3]);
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
        // Bob fires at the target every ~22 frames (330 ms > 250 ms cooldown) until dead.
        if frame >= 3 && frame % 22 == 5 && bob_seq < 8 {
            if let Some(obj) = target_object {
                let target_dead = bob_objs
                    .iter()
                    .find(|(id, _, _)| *id == obj)
                    .map(|(_, _, state)| state.flags & replication::FLAG_ALIVE == 0 || state.hp <= 0.1)
                    .unwrap_or(false);
                if !target_dead {
                    bob_seq += 1;
                    let _ = bob.send_intent(Intent::fire(
                        bob_seq,
                        Tick::new(u64::from(bob_seq)),
                        obj,
                        0.0,
                        0.0,
                    ));
                }
            }
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    // Drain pending events/snapshots.
    for _ in 0..25 {
        server.tick_once();
        alice.poll();
        bob.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    let elapsed = started.elapsed();

    // Server authoritative end state: Alice moved, target dead, item taken.
    let alice_spawn = server
        .session()
        .server_players()
        .unwrap()
        .state_of(alice_peer)
        .map(|s| s.position)
        .unwrap_or([0.0; 3]);
    let alice_stats = alice.client_event_stats();
    let bob_stats = bob.client_event_stats();
    let alice_repl = alice.client_replication_stats();
    let bob_repl = bob.client_replication_stats();
    let target_id = target_object.expect("target NPC object id");
    let alice_target = alice.replicated_object(target_id);
    let bob_target = bob.replicated_object(target_id);
    let both_dead = |state: Option<gwe_net::ObjectState>| {
        state.map_or(true, |s| s.flags & replication::FLAG_ALIVE == 0 || s.hp <= 0.1)
    };
    if let Some((task, money)) = order {
        let api = &server.sim().lua().unwrap().api;
        let journal = api.dialogs().quest_journal(None);
        assert!(journal.iter().any(|q| q.id == task && q.stage == "failed"));
        assert_eq!(api.inventory().money(), money);
        eprintln!("dedicated campaign {task} failed after giver death, no payout");
    }
    let summary = server.finish();
    eprintln!(
        "coop scenario ({} frames, {:.2} s): alice moved from spawn {:.2?} | alice {:?} repl {:?} | bob {:?} repl {:?} | target {} alice {:?} bob {:?} | summary joins={} leaves={} intents acc={} [fire={} pickup={}] dmg={:.1} kills={} events={} snapshots={} full={} tx={} B",
        frames,
        elapsed.as_secs_f64(),
        alice_spawn,
        alice_stats,
        alice_repl,
        bob_stats,
        bob_repl,
        target_agent,
        alice_target,
        bob_target,
        summary.joins,
        summary.leaves,
        summary.intents_accepted,
        summary.intents_by_kind[0],
        summary.intents_by_kind[4],
        summary.damage,
        summary.kills,
        summary.events_sent,
        summary.snapshots_sent,
        summary.full_snapshots,
        summary.bytes_tx
    );

    assert!(saw_npcs, "clients must see replicated NPCs");
    assert!(saw_other, "clients must see each other as remote players");
    assert!(rpc_sent && ack_seen, "Lua bridge RPC round trip coop_ready -> coop_ack");
    assert!(
        alice.predictor_stats().map_or(false, |s| s.acks_received > 20),
        "server acknowledged Alice's movement input: {:?}",
        alice.predictor_stats()
    );
    assert!(
        alice_repl.deltas_applied > 0 || alice_repl.full_snapshots > 0,
        "alice applied snapshots: {alice_repl:?}"
    );
    assert!(
        bob_repl.deltas_applied > 0 || bob_repl.full_snapshots > 0,
        "bob applied snapshots: {bob_repl:?}"
    );
    assert!(alice_stats.sounds >= 1 || bob_stats.sounds >= 1, "fire -> Sound events");
    assert!(
        alice_stats.damage >= 1 && bob_stats.damage >= 1,
        "both clients receive Damage events: alice {:?}, bob {:?}",
        alice_stats,
        bob_stats
    );
    assert!(
        alice_stats.deaths >= 1 && bob_stats.deaths >= 1,
        "both clients receive the Death event: alice {:?}, bob {:?}",
        alice_stats,
        bob_stats
    );
    assert!(both_dead(alice_target) && both_dead(bob_target));
    let picked_on = alice_stats.picked + bob_stats.picked;
    assert!(picked_on >= 1, "ItemPicked event reaches a client (alice {:?}, bob {:?})", alice_stats, bob_stats);
    if let (Some(a), Some(b)) = (alice_target, bob_target) {
        for axis in 0..3 {
            assert!(
                (a.position[axis] - b.position[axis]).abs() <= 0.2,
                "clients agree on NPC position: {} vs {}",
                a.position[axis],
                b.position[axis]
            );
        }
        assert_eq!(a.flags & replication::FLAG_ALIVE, b.flags & replication::FLAG_ALIVE);
    }
    assert_eq!(summary.joins, 2);
    assert_eq!(summary.kills, 1, "single authoritative death");
    assert!(summary.intents_by_kind[0] >= 5, "fire shots accepted {}", summary.intents_by_kind[0]);
    assert!(summary.intents_by_kind[4] >= 1, "pickup accepted");
    assert!(summary.full_snapshots >= 2, "full snapshot per client at join");
    assert!(summary.events_sent >= 4, "events broadcast {}", summary.events_sent);
    assert!(summary.player_ticks > 0);
    assert_eq!(summary.reconnect_resumed, 0);
    assert!(!summary.lan_beacon && summary.beacon_packets == 0);
}

#[test]
fn dedicated_factory_reconnect_resumes_then_fresh_after_grace() {
    use gwe_net::{Intent, Tick};
    if !real_assets() {
        return;
    }
    let level = "factory";
    let mut options = dedicated_options(level);
    options.sim.agents = 16;
    options.sim.no_nav = true;
    options.demo_item = false;
    options.cli.reconnect_grace_s = Some(5);
    let mut server = DedicatedServer::start(&options).expect("start dedicated");
    assert_eq!(server.session().reconnect_grace(), Duration::from_secs(5));
    let addr = server.connect_addr().expect("addr");
    let identity = real_identity(level);

    let mut alice = NetSession::client(&addr, "Alice", identity.clone()).expect("alice");
    alice.enable_session_resume();
    let joined = pump_until(&mut server, &mut [&mut alice], |session, clients| {
        session.joined_count() == 1
            && clients[0].is_connected()
            && clients[0].session_token().is_some()
    });
    assert!(joined, "resumable client must join");
    let old_peer = alice.assigned_peer().unwrap();
    let token = alice.session_token().unwrap();
    assert_eq!(server.session().peer_session_token(old_peer), Some(token));

    // Authoritative state: move the peer to a known place and fire once (ammo 29).
    let spawn_pos = server
        .session()
        .server_players()
        .unwrap()
        .state_of(old_peer)
        .unwrap()
        .position;
    let moved = [spawn_pos[0] + 3.0, spawn_pos[1], spawn_pos[2] + 2.0];
    server
        .session_mut()
        .server_players_mut()
        .unwrap()
        .set_peer_state(
            old_peer,
            gwe_net::PlayerState {
                gait_phase: None,
                peer: old_peer,
                acked_seq: 0,
                position: moved,
                velocity: [0.0; 3],
                yaw: 0.0,
                pitch: 0.0,
                grounded: true,
                flags: 1,
            },
        );
    alice
        .send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("fire");
    for _ in 0..30 {
        server.tick_once();
        alice.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(server.session().authority().peer_ammo(old_peer), Some(29));
    assert!(alice.replicated_count() > 0, "client has world snapshots");

    // Drop and reconnect within grace.
    alice.shutdown();
    let dropped_at = Instant::now();
    let waiting = pump_until(&mut server, &mut [&mut alice], |session, _| {
        session.reconnect_stats().active_grace == 1 && session.joined_count() == 0
    });
    assert!(waiting, "session must be held in grace");
    assert_eq!(server.session().host_session_counts().1, 0, "no leave yet");
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice2");
    alice2.resume_with_token(token);
    let resumed = pump_until(&mut server, &mut [&mut alice2], |session, clients| {
        session.joined_count() == 1
            && clients[0].is_connected()
            && clients[0].session_token().is_some()
    });
    let reconnect_ms = dropped_at.elapsed().as_secs_f64() * 1e3;
    assert!(resumed, "reconnect within grace must complete");
    assert_eq!(alice2.session_token(), Some(token));
    assert!(alice2.resumed_from_peer().is_some());
    let new_peer = alice2.assigned_peer().unwrap();
    let stats = server.session().reconnect_stats();
    assert_eq!(stats.resumed, 1);
    assert_eq!(stats.active_grace, 0);
    let restored = server
        .session()
        .server_players()
        .unwrap()
        .state_of(new_peer)
        .expect("restored state");
    assert_eq!(restored.position, moved, "player position restored after resume");
    assert_eq!(
        server.session().authority().peer_ammo(new_peer),
        Some(29),
        "ammo restored after resume"
    );

    // Replication baseline is rebuilt with a full snapshot for the resumed peer.
    for _ in 0..20 {
        server.tick_once();
        alice2.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(alice2.replicated_count() > 0, "full resync after resume");
    assert!(alice2.client_replication_stats().full_snapshots >= 1);

    // Replay of the old intent seq 1 is rejected; seq 2 is delayed past the fire cooldown.
    alice2
        .send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("replay");
    for _ in 0..25 {
        server.tick_once();
        alice2.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(server.session().authority().peer_ammo(new_peer), Some(29));
    assert!(server
        .session()
        .intent_stats()
        .rejected_by
        .get("duplicate")
        .copied()
        .unwrap_or(0)
        >= 1);
    std::thread::sleep(Duration::from_millis(300));
    alice2
        .send_intent(Intent::fire(2, Tick::new(2), 0, 0.0, 0.0))
        .expect("new intent");
    for _ in 0..25 {
        server.tick_once();
        alice2.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(server.session().authority().peer_ammo(new_peer), Some(28));

    // Short grace: a second drop expires and the same token joins as a fresh client.
    server
        .session_mut()
        .set_reconnect_grace(Duration::from_millis(120));
    alice2.shutdown();
    let expired = pump_until(&mut server, &mut [&mut alice2], |session, _| {
        session.reconnect_stats().expired == 1 && session.joined_count() == 0
    });
    assert!(expired, "short grace must expire");
    assert_eq!(server.session().host_session_counts().1, 1, "expired leave counted");
    let mut alice3 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice3");
    alice3.resume_with_token(token);
    let rejoined = pump_until(&mut server, &mut [&mut alice3], |session, clients| {
        session.joined_count() == 1
            && clients[0].is_connected()
            && clients[0].session_token().is_some()
    });
    assert!(rejoined, "expired token joins as fresh client");
    assert_eq!(alice3.resumed_from_peer(), None, "not a resume");
    assert_ne!(alice3.session_token(), Some(token), "new token issued");
    let fresh_peer = alice3.assigned_peer().unwrap();
    assert_eq!(
        server.session().authority().peer_ammo(fresh_peer),
        Some(gwe_net_session::net_app::intents::MAX_AMMO),
        "fresh join starts with full ammo"
    );
    let fresh_pos = server
        .session()
        .server_players()
        .unwrap()
        .state_of(fresh_peer)
        .unwrap()
        .position;
    assert!(
        (fresh_pos[0] - moved[0]).abs() > 1.0,
        "fresh spawn must not restore the old position: {fresh_pos:?}"
    );
    let summary = server.finish();
    eprintln!(
        "dedicated reconnect scenario: drop->resumed in {reconnect_ms:.1} ms (peer {} -> {}) | summary joins={} leaves={} resumed={} expired={} tokens={}",
        old_peer.raw(),
        new_peer.raw(),
        summary.joins,
        summary.leaves,
        summary.reconnect_resumed,
        summary.reconnect_expired,
        server.session().reconnect_stats().tokens_issued
    );
    assert_eq!(summary.joins, 2, "resume was not a new join; expired token join is");
    assert_eq!(summary.reconnect_resumed, 1);
    assert_eq!(summary.reconnect_expired, 1);
    assert!(summary.reconnect_grace_s == 5);
    assert!(summary.leaves >= 1);
    assert!(summary.full_snapshots >= 2);
}
