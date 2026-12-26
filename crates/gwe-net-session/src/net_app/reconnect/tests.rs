use std::time::{Duration, Instant};

use gwe_net::{Channel, Intent, NetMessage, PeerId, Tick};
use crate::water_field::WaterField;

use super::super::replication;
use super::super::{NetRole, NetSession, LevelIdentity};
use super::*;

fn test_identity(name: &str) -> LevelIdentity {
    LevelIdentity {
        name: name.to_owned(),
        configs_hash: 0x1111_2222_3333_4444,
        geom_hash: 0x5555_6666_7777_8888,
        cform_hash: 0x9999_aaaa_bbbb_cccc,
    }
}

fn loopback_addr(host: &NetSession) -> String {
    host.local_addr()
        .expect("host local address")
        .replace("0.0.0.0", "127.0.0.1")
}

fn pump_host_client(
    host: &mut NetSession,
    client: &mut NetSession,
    mut done: impl FnMut(&NetSession, &NetSession) -> bool,
) -> bool {
    for _ in 0..4000 {
        host.poll();
        client.poll();
        if done(host, client) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}

fn flat_server_players() -> super::super::players::ServerPlayers {
    use crate::player::PlayerConfig;
    use gwe_assets_xray::FoliageField;
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PVec3};
    use gwe_physics_rapier::RapierPhysicsWorld;
    use gwe_render::ViewFocus;
    let cfg = PlayerConfig::default();
    let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(80.0, 0.5, 80.0))
                .at(PVec3::new(0.0, -0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    world.step(1.0 / 60.0);
    let focus = ViewFocus {
        center: glam::Vec3::new(0.0, 1.2, 0.0),
        radius: 3.0,
    };
    super::super::players::ServerPlayers::from_world(
        world,
        cfg,
        focus,
        FoliageField::empty(),
        WaterField::default(),
    )
}

fn peer_state(peer: PeerId, position: [f32; 3]) -> gwe_net::PlayerState {
    gwe_net::PlayerState {
        peer,
        acked_seq: 0,
        position,
        velocity: [0.0; 3],
        yaw: 0.0,
        pitch: 0.0,
        grounded: true,
        flags: crate::net_app::players::PLAYER_FLAG_ALIVE,
    }
}

fn npc_object(key: u64, x: f32) -> replication::ReplicatedObject {
    replication::ReplicatedObject {
        key,
        kind: replication::KIND_NPC,
        state: gwe_net::ObjectState {
            position: [x, 0.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            velocity: [0.0; 3],
            anim_clip: 0,
            anim_phase: 0.0,
            hp: 100.0,
            flags: replication::FLAG_ALIVE,
        },
        sector: None,
    }
}

fn connect_host(grace: Duration) -> (NetSession, LevelIdentity) {
    let identity = test_identity("factory");
    let mut host = NetSession::host(0, 4, "Host", identity.clone()).expect("host");
    host.set_reconnect_grace(grace);
    host.install_server_players(flat_server_players())
        .expect("server players");
    (host, identity)
}

fn join_resumable(
    host: &mut NetSession,
    addr: &str,
    identity: &LevelIdentity,
    name: &str,
) -> NetSession {
    let mut client = NetSession::client(addr, name, identity.clone()).expect("client");
    client.enable_session_resume();
    let joined = pump_host_client(host, &mut client, |host, client| {
        host.joined_count() == 1 && client.is_connected() && client.session_token().is_some()
    });
    assert!(joined, "client '{}' must join and receive a token", name);
    client
}

#[test]
fn resume_within_grace_restores_player_authority_inventory_and_full_snapshot() {
    use gwe_physics::PhysicsWorld;
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable(&mut host, &addr, &identity, "Alice");
    let peer = alice.assigned_peer().expect("assigned peer");
    let token = alice.session_token().expect("session token");
    assert_ne!(token, 0);
    assert_eq!(host.peer_session_token(peer), Some(token));
    assert_eq!(host.reconnect_stats().tokens_issued, 1);

    // Authoritative state before the drop: player position, inventory, ammo (fire once).
    let held_pos = [5.0f32, 0.0, 2.0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(peer, peer_state(peer, held_pos));
    let item_key = host
        .add_demo_item("medkit", [1.0, 0.0, 1.0])
        .expect("demo item");
    assert!(host
        .authority_mut()
        .items_mut()
        .pickup(item_key, peer)
        .is_some());
    alice
        .send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("fire intent");
    for _ in 0..20 {
        host.poll();
        alice.poll();
        host.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.authority().peer_ammo(peer), Some(29));
    assert_eq!(host.authority().stats().accepted, 1);
    assert_eq!(
        host.authority().items().peer_inventory(peer),
        &[("medkit".to_owned(), 1)]
    );

    // Replicate one object and let the client receive the initial full snapshot.
    host.replicate_tick(Tick::new(1), &[npc_object(7, 1.0)]);
    for _ in 0..30 {
        host.poll();
        alice.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(alice.replicated_count(), 1, "initial full snapshot");
    assert_eq!(alice.replicated_tick(), Tick::new(1));

    // Drop the client (simulated loss): state is held, no leave/despawn yet.
    alice.shutdown();
    let dropped_at = Instant::now();
    let entered_grace = pump_host_client(&mut host, &mut alice, |host, _| {
        host.joined_count() == 0 && host.reconnect_stats().active_grace == 1
    });
    assert!(entered_grace, "host must hold the session in grace");
    assert_eq!(host.host_session_counts(), (1, 0, 0), "no leave counted yet");
    let held = host.server_players().unwrap();
    assert!(held.has_peer(peer), "player simulation state is held");
    assert_eq!(held.state_of(peer).unwrap().position, held_pos);
    // S1: holding a disconnected session keeps exactly its one capsule in the shared world.
    let held_world = held.world();
    assert_eq!(held_world.stats().characters, 1, "held capsule still simulated");
    assert_eq!(held_world.stats().colliders, 2, "floor + held capsule");
    assert!(host.authority().has_peer(peer), "authority state is held");

    // Reconnect within grace with the same token.
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("client 2");
    alice2.resume_with_token(token);
    let resumed = pump_host_client(&mut host, &mut alice2, |host, client| {
        host.joined_count() == 1 && client.is_connected() && client.session_token().is_some()
    });
    let reconnect_ms = dropped_at.elapsed().as_secs_f64() * 1e3;
    assert!(resumed, "reconnect within grace must complete");
    assert_eq!(alice2.session_token(), Some(token), "same token kept");
    assert!(alice2.resumed_from_peer().is_some(), "client knows it resumed");
    let new_peer = alice2.assigned_peer().expect("new peer");
    assert_eq!(host.joined_names(), vec!["Alice".to_owned()]);
    let stats = host.reconnect_stats();
    assert_eq!(stats.resumed, 1);
    assert_eq!(stats.active_grace, 0);
    assert_eq!(host.host_session_counts().1, 0, "resume cancels the leave");

    // Player state restored (same peer id reused by the transport, or re-keyed).
    let restored = host
        .server_players()
        .unwrap()
        .state_of(new_peer)
        .expect("restored player state");
    assert_eq!(restored.position, held_pos, "player position restored");
    // S1: resume re-keyed the same capsule (move_peer), it was neither leaked nor doubled.
    let resumed_world = host.server_players().unwrap().world();
    assert_eq!(resumed_world.stats().characters, 1, "resume keeps one capsule");
    assert_eq!(resumed_world.stats().colliders, 2, "floor + resumed capsule");
    assert_eq!(host.authority().peer_ammo(new_peer), Some(29), "ammo restored");
    assert_eq!(
        host.authority().items().peer_inventory(new_peer),
        &[("medkit".to_owned(), 1)],
        "inventory restored"
    );
    let picked = host
        .authority()
        .items()
        .item(item_key)
        .expect("item still tracked");
    assert_eq!(picked.taken_by, Some(new_peer));

    // Duplicate/late intent from the old session (seq 1) is rejected before any effect.
    alice2
        .send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("replay intent");
    for _ in 0..20 {
        host.poll();
        alice2.poll();
        host.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.authority().peer_ammo(new_peer), Some(29), "no double shot");
    assert_eq!(host.intent_stats().accepted, 1);
    assert_eq!(
        host.intent_stats().rejected_by.get("duplicate").copied(),
        Some(1),
        "replayed seq must be rejected as duplicate: {:?}",
        host.intent_stats().rejected_by
    );
    // A new seq is accepted normally (after the 250 ms fire cooldown).
    std::thread::sleep(Duration::from_millis(300));
    alice2
        .send_intent(Intent::fire(2, Tick::new(2), 0, 0.0, 0.0))
        .expect("new intent");
    for _ in 0..20 {
        host.poll();
        alice2.poll();
        host.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.authority().peer_ammo(new_peer), Some(28));

    // World resync: the next publish for the resumed peer is a full snapshot again.
    let before_full = alice2.client_replication_stats().full_snapshots;
    host.replicate_tick(Tick::new(3), &[npc_object(7, 2.0)]);
    for _ in 0..30 {
        host.poll();
        alice2.poll();
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(alice2.replicated_count(), 1);
    assert_eq!(alice2.replicated_tick(), Tick::new(3));
    assert!(
        alice2.client_replication_stats().full_snapshots > before_full,
        "resume must force a full snapshot: {:?}",
        alice2.client_replication_stats()
    );
    let obj = alice2.replicated_object(1).or_else(|| {
        alice2
            .replicated_objects()
            .into_iter()
            .find(|(_, kind, _)| *kind == replication::KIND_NPC)
            .map(|(_, _, state)| state)
    });
    let obj = obj.expect("replicated NPC after resume");
    assert!((obj.position[0] - 2.0).abs() <= 0.01, "resynced position {}", obj.position[0]);
    println!(
        "reconnect test: drop -> restored in {reconnect_ms:.1} ms (peer {} -> {}, token {:#x}, held {:.2} s)",
        peer.raw(),
        new_peer.raw(),
        token,
        reconnect_ms / 1e3
    );
    alice2.shutdown();
    host.shutdown();
    assert!(host.is_closed());
    assert_eq!(host.role(), NetRole::Host);
}

#[test]
fn reconnect_after_grace_is_a_fresh_join_with_full_spawn() {
    use gwe_physics::PhysicsWorld;
    let (mut host, identity) = connect_host(Duration::from_millis(150));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable(&mut host, &addr, &identity, "Alice");
    let old_peer = alice.assigned_peer().unwrap();
    let old_token = alice.session_token().unwrap();
    let moved = [7.0f32, 0.0, 3.0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(old_peer, peer_state(old_peer, moved));
    alice
        .send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("fire");
    for _ in 0..20 {
        host.poll();
        alice.poll();
        host.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.authority().peer_ammo(old_peer), Some(29));

    alice.shutdown();
    assert!(pump_host_client(&mut host, &mut alice, |host, _| {
        host.reconnect_stats().active_grace == 1 && host.joined_count() == 0
    }));
    // Let the grace expire while pumping the host timers.
    let deadline = Instant::now() + Duration::from_secs(2);
    while host.reconnect_stats().expired == 0 && Instant::now() < deadline {
        host.poll();
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(host.reconnect_stats().expired, 1, "grace must expire");
    assert_eq!(host.reconnect_stats().active_grace, 0);
    assert_eq!(host.host_session_counts().1, 1, "leave counted on expiry");
    assert!(
        !host.server_players().unwrap().has_peer(old_peer),
        "expired player state must be removed"
    );
    // S1: the reconnect-grace timeout path releases the capsule from the shared world.
    let expired_world = host.server_players().unwrap().world();
    assert_eq!(
        expired_world.stats().characters, 0,
        "expired grace must release the held capsule"
    );
    assert_eq!(
        expired_world.stats().colliders, 1,
        "only the floor collider remains after expiry"
    );

    // Presenting the expired token joins as a brand new client (full spawn, fresh ammo).
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("client 2");
    alice2.resume_with_token(old_token);
    let joined = pump_host_client(&mut host, &mut alice2, |host, client| {
        host.joined_count() == 1 && client.is_connected() && client.session_token().is_some()
    });
    assert!(joined, "expired token must still join as a fresh client");
    assert_eq!(alice2.resumed_from_peer(), None, "not a resume");
    let new_token = alice2.session_token().unwrap();
    assert_ne!(new_token, old_token, "fresh token issued");
    assert_eq!(host.reconnect_stats().resumed, 0);
    assert_eq!(host.reconnect_stats().expired, 1);
    let new_peer = alice2.assigned_peer().unwrap();
    let fresh_world = host.server_players().unwrap().world();
    assert_eq!(fresh_world.stats().characters, 1, "fresh join spawns one capsule");
    assert_eq!(fresh_world.stats().colliders, 2, "floor + fresh capsule");
    let spawn_state = host
        .server_players()
        .unwrap()
        .state_of(new_peer)
        .expect("fresh spawn state");
    assert!(
        (spawn_state.position[0] - moved[0]).abs() > 1.0,
        "fresh spawn must not restore the old position: {:?}",
        spawn_state.position
    );
    assert_eq!(
        host.authority().peer_ammo(new_peer),
        Some(crate::net_app::intents::MAX_AMMO),
        "fresh join starts with full ammo"
    );
    assert!(host.authority().items().peer_inventory(new_peer).is_empty());
    alice2.shutdown();
    host.shutdown();
}

#[test]
fn duplicate_active_token_is_rejected_and_original_stays_connected() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable(&mut host, &addr, &identity, "Alice");
    let token = alice.session_token().unwrap();
    let peer = alice.assigned_peer().unwrap();

    let mut impostor = NetSession::client(&addr, "Alice2", identity.clone()).expect("impostor");
    impostor.resume_with_token(token);
    let rejected = pump_host_client(&mut host, &mut impostor, |_, client| {
        client.fatal().is_some()
    });
    assert!(rejected, "duplicate active token must be rejected");
    let fatal = impostor.take_fatal().expect("reject fatal");
    assert!(
        fatal.contains("already active") || fatal.contains("handshake rejected"),
        "{fatal}"
    );
    assert_eq!(host.joined_count(), 1, "original client stays joined");
    assert_eq!(host.joined_peers(), vec![peer]);
    assert_eq!(host.reconnect_stats().rejected, 1);
    assert!(alice.is_connected());
    impostor.shutdown();
    alice.shutdown();
    host.shutdown();
}

#[test]
fn clients_without_resume_and_zero_grace_leave_immediately() {
    let identity = test_identity("factory");
    // Old-style client (no ResumeHello): immediate leave, no grace entry, no token.
    let mut host = NetSession::host(0, 4, "Host", identity.clone()).expect("host");
    let addr = loopback_addr(&host);
    let mut old = NetSession::client(&addr, "Old", identity.clone()).expect("old client");
    assert!(pump_host_client(&mut host, &mut old, |host, client| {
        host.joined_count() == 1 && client.is_connected()
    }));
    assert_eq!(old.session_token(), None);
    assert_eq!(host.peer_session_token(PeerId::FIRST_CLIENT), None);
    old.shutdown();
    assert!(pump_host_client(&mut host, &mut old, |host, _| {
        host.joined_count() == 0
    }));
    let stats = host.reconnect_stats();
    assert_eq!(stats.tokens_issued, 0);
    assert_eq!(stats.active_grace, 0);
    assert_eq!(host.host_session_counts().1, 1, "old client leave unchanged");
    host.shutdown();

    // Grace zero disables holding even for resume-capable clients.
    let (mut host0, identity0) = connect_host(Duration::ZERO);
    let addr0 = loopback_addr(&host0);
    let mut alice = join_resumable(&mut host0, &addr0, &identity0, "Alice");
    assert!(alice.session_token().is_some());
    alice.shutdown();
    assert!(pump_host_client(&mut host0, &mut alice, |host, _| {
        host.joined_count() == 0
    }));
    assert_eq!(host0.reconnect_stats().active_grace, 0);
    assert_eq!(host0.host_session_counts().1, 1);
    assert_eq!(host0.reconnect_stats().expired, 0);
    host0.shutdown();
}

#[test]
fn resume_rekeys_state_when_the_transport_assigns_a_new_peer_id() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable(&mut host, &addr, &identity, "Alice");
    let token = alice.session_token().unwrap();
    alice.shutdown();
    assert!(pump_host_client(&mut host, &mut alice, |host, _| {
        host.reconnect_stats().active_grace == 1
    }));
    // A second client takes the lowest free transport peer id while Alice is in grace.
    let mut bob = NetSession::client(&addr, "Bob", identity.clone()).expect("bob");
    let joined = pump_host_client(&mut host, &mut bob, |host, client| {
        host.joined_count() == 1 && client.is_connected()
    });
    assert!(joined);
    let bob_peer = bob.assigned_peer().unwrap();
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice 2");
    alice2.resume_with_token(token);
    let resumed = pump_host_client(&mut host, &mut alice2, |host, client| {
        host.joined_count() == 2 && client.is_connected() && client.session_token().is_some()
    });
    assert!(resumed, "resume while another client joined");
    let new_peer = alice2.assigned_peer().unwrap();
    assert_ne!(new_peer, bob_peer);
    assert_eq!(host.reconnect_stats().resumed, 1);
    // The resumed peer is simulated and has a state under its new id.
    assert!(host.server_players().unwrap().has_peer(new_peer));
    let status = host.status_line();
    assert!(status.contains("players 2 simulated"), "{status}");
    // Direct message utilities stay wire-compatible with the v4 envelope.
    let token_msg = NetMessage::SessionToken(gwe_net::SessionToken {
        token,
        resumed: true,
        previous_peer: PeerId::FIRST_CLIENT,
    });
    assert_eq!(
        NetMessage::decode_envelope(&token_msg.encode_envelope()).unwrap(),
        token_msg
    );
    let _ = Channel::ReliableOrdered;
    bob.shutdown();
    alice2.shutdown();
    host.shutdown();
}
