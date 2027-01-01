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
        manifest_version: gwe_configs::manifest::MANIFEST_VERSION,
        manifest_hash: 0xdddd_eeee_ffff_0001,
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
        gait_phase: None,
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
            npc: None,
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
    join_resumable_n(host, addr, identity, name, 1)
}

fn join_resumable_n(
    host: &mut NetSession,
    addr: &str,
    identity: &LevelIdentity,
    name: &str,
    expected_joined: usize,
) -> NetSession {
    let mut client = NetSession::client(addr, name, identity.clone()).expect("client");
    client.enable_session_resume();
    let joined = pump_host_client(host, &mut client, |host, client| {
        host.joined_count() == expected_joined
            && client.is_connected()
            && client.session_token().is_some()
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
        intent_boundary: 30,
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

// ---------------------------------------------------------------------------------------------
// Plan 66 C1 / C2 / C4: atomic relocation, generations, input stream continuation, join slots
// ---------------------------------------------------------------------------------------------

fn pump_all(
    host: &mut NetSession,
    clients: &mut [&mut NetSession],
    mut done: impl FnMut(&NetSession) -> bool,
) -> bool {
    for _ in 0..6000 {
        host.poll();
        for client in clients.iter_mut() {
            client.poll();
        }
        if done(host) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}

fn drop_into_grace(host: &mut NetSession, client: &mut NetSession, held: usize) -> bool {
    client.shutdown();
    pump_all(host, &mut [client], |host| {
        host.reconnect_stats().active_grace == held
    })
}

fn wait_client(
    host: &mut NetSession,
    client: &mut NetSession,
    mut cond: impl FnMut(&NetSession) -> bool,
) -> bool {
    for _ in 0..4000 {
        host.poll();
        client.poll();
        if cond(client) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    false
}

fn wait_fatal(host: &mut NetSession, client: &mut NetSession) -> bool {
    wait_client(host, client, |client| client.fatal().is_some())
}

/// Adds a distinct authoritative world item (the demo hook reuses one fixed spawn id).
fn add_item(host: &mut NetSession, spawn_id: u32, section: &str) -> u64 {
    host.authority_mut().items_mut().add_item(
        spawn_id,
        section,
        1,
        [spawn_id as f32, 0.0, 1.0],
    )
}

#[test]
fn held_sessions_resume_in_reverse_order_and_keep_their_own_state() {
    use gwe_physics::PhysicsWorld;
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    let (alice_peer, bob_peer) = (
        alice.assigned_peer().expect("alice peer"),
        bob.assigned_peer().expect("bob peer"),
    );
    assert_eq!((alice_peer.raw(), bob_peer.raw()), (1, 2), "transport ids from one");
    let (alice_token, bob_token) = (
        alice.session_token().expect("alice token"),
        bob.session_token().expect("bob token"),
    );
    // Distinct poses, inventories and ammo.
    let alice_pos = [6.0f32, 0.0, 2.0];
    let bob_pos = [-4.0f32, 0.0, 5.0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(alice_peer, peer_state(alice_peer, alice_pos));
    host.server_players_mut()
        .unwrap()
        .set_peer_state(bob_peer, peer_state(bob_peer, bob_pos));
    let medkit = add_item(&mut host, 1, "medkit");
    let ammo = add_item(&mut host, 2, "ammo_9x18");
    assert!(host
        .authority_mut()
        .items_mut()
        .pickup(medkit, alice_peer)
        .is_some());
    assert!(host
        .authority_mut()
        .items_mut()
        .pickup(ammo, bob_peer)
        .is_some());
    bob.send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("bob fire");
    for _ in 0..20 {
        host.poll();
        bob.poll();
        host.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.authority().peer_ammo(bob_peer), Some(29));
    assert_eq!(host.authority().peer_ammo(alice_peer), Some(30));
    let world_before = host.server_players().unwrap().world().stats();
    assert_eq!((world_before.characters, world_before.colliders), (2, 3));

    // Both players drop: both sessions held, no leave, no confirmed resume yet.
    alice.shutdown();
    bob.shutdown();
    assert!(pump_all(&mut host, &mut [&mut alice, &mut bob], |host| {
        host.joined_count() == 0 && host.reconnect_stats().active_grace == 2
    }));
    assert_eq!(host.host_session_counts(), (2, 0, 0));
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (0, 2, 2));

    // Bob returns first: the transport hands him id 1, which still holds Alice's session.
    let mut bob2 = NetSession::client(&addr, "Bob", identity.clone()).expect("bob2");
    bob2.resume_with_token(bob_token);
    assert!(
        pump_all(&mut host, &mut [&mut bob2], |host| {
            host.joined_count() == 1 && host.reconnect_stats().resumed == 1
        }),
        "Bob must resume into the reused peer id"
    );
    let bob_new = bob2.assigned_peer().expect("bob new peer");
    assert_eq!(bob_new.raw(), 1, "transport reused the lowest free id");
    assert_eq!(bob2.session_token(), Some(bob_token), "same token kept");
    assert_eq!(host.reconnect_stats().active_grace, 1, "Alice still held");
    let bob_state = host
        .server_players()
        .unwrap()
        .state_of(bob_new)
        .expect("bob state");
    assert_eq!(bob_state.position, bob_pos, "Bob keeps his own pose");
    assert_eq!(host.authority().peer_ammo(bob_new), Some(29), "Bob keeps his ammo");
    assert_eq!(
        host.authority().items().peer_inventory(bob_new),
        &[("ammo_9x18".to_owned(), 1)],
        "Bob keeps his own inventory"
    );
    assert_eq!(host.authority().items().item(ammo).unwrap().taken_by, Some(bob_new));
    // Alice's held state was parked, not dropped: both player simulations still exist.
    assert_eq!(host.server_players().unwrap().peer_count(), 2);
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (1, 1, 2));
    assert_eq!(host.reconnect_stats().resumed, 1);

    // Alice returns next: transport id 2 (Bob's old id), her own state comes back.
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice2");
    alice2.resume_with_token(alice_token);
    assert!(
        pump_all(&mut host, &mut [&mut alice2], |host| {
            host.joined_count() == 2 && host.reconnect_stats().resumed == 2
        }),
        "Alice must resume from her parked session"
    );
    let alice_new = alice2.assigned_peer().expect("alice new peer");
    assert_eq!(alice_new.raw(), 2, "Alice gets the next free transport id");
    assert_eq!(alice2.session_token(), Some(alice_token), "Alice token kept");
    let alice_state = host
        .server_players()
        .unwrap()
        .state_of(alice_new)
        .expect("alice state");
    assert_eq!(alice_state.position, alice_pos, "Alice keeps her own pose");
    assert_eq!(host.authority().peer_ammo(alice_new), Some(30));
    assert_eq!(
        host.authority().items().peer_inventory(alice_new),
        &[("medkit".to_owned(), 1)],
        "Alice keeps her own inventory"
    );
    assert_eq!(host.authority().items().item(medkit).unwrap().taken_by, Some(alice_new));
    // Bob's active session was not touched by Alice's relocation.
    assert_eq!(
        host.server_players().unwrap().state_of(bob_new).unwrap().position,
        bob_pos
    );
    assert_eq!(host.authority().peer_ammo(bob_new), Some(29));
    assert_eq!(
        host.authority().items().peer_inventory(bob_new),
        &[("ammo_9x18".to_owned(), 1)],
        "inventories stay separate"
    );
    assert_eq!(host.authority().items().item(ammo).unwrap().taken_by, Some(bob_new));
    // One capsule per held/resumed player, none leaked or doubled by the relocations.
    let world = host.server_players().unwrap().world().stats();
    assert_eq!((world.characters, world.colliders), (2, 3));
    let stats = host.reconnect_stats();
    assert_eq!(
        (stats.resumed, stats.expired, stats.relocation_failures, stats.active_grace),
        (2, 0, 0, 0),
        "counters move once per completed resume"
    );
    assert_eq!(host.host_session_counts(), (2, 0, 0));

    alice2.shutdown();
    bob2.shutdown();
    host.shutdown();
}

#[test]
fn three_held_players_expiry_keeps_the_active_sessions_untouched() {
    use gwe_physics::PhysicsWorld;
    let (mut host, identity) = connect_host(Duration::from_millis(1200));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable(&mut host, &addr, &identity, "Alice");
    let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    let mut carol = join_resumable_n(&mut host, &addr, &identity, "Carol", 3);
    let peers = [
        alice.assigned_peer().unwrap(),
        bob.assigned_peer().unwrap(),
        carol.assigned_peer().unwrap(),
    ];
    assert_eq!(peers.map(|p| p.raw()), [1, 2, 3]);
    let tokens = [
        alice.session_token().unwrap(),
        bob.session_token().unwrap(),
        carol.session_token().unwrap(),
    ];
    let poses = [[7.0f32, 0.0, 1.0], [-7.0f32, 0.0, 1.0], [3.0f32, 0.0, -6.0]];
    for (peer, pose) in peers.iter().zip(poses.iter()) {
        host.server_players_mut()
            .unwrap()
            .set_peer_state(*peer, peer_state(*peer, *pose));
    }
    let items = [
        add_item(&mut host, 1, "medkit"),
        add_item(&mut host, 2, "ammo_9x18"),
        add_item(&mut host, 3, "bandage"),
    ];
    for (peer, (key, section)) in peers.iter().zip([
        (items[0], "medkit"),
        (items[1], "ammo_9x18"),
        (items[2], "bandage"),
    ]) {
        assert!(host.authority_mut().items_mut().pickup(key, *peer).is_some());
        assert_eq!(
            host.authority().items().peer_inventory(*peer),
            &[(section.to_owned(), 1)]
        );
    }
    // Bob fires once so his ammo differs from the others.
    bob.send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("bob fire");
    for _ in 0..20 {
        host.poll();
        bob.poll();
        host.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.authority().peer_ammo(peers[1]), Some(29));

    alice.shutdown();
    bob.shutdown();
    carol.shutdown();
    assert!(pump_all(
        &mut host,
        &mut [&mut alice, &mut bob, &mut carol],
        |host| host.joined_count() == 0 && host.reconnect_stats().active_grace == 3
    ));
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (0, 3, 1));

    // Bob resumes first into the reused id 1 (Alice is parked), then Carol into id 2.
    let mut bob2 = NetSession::client(&addr, "Bob", identity.clone()).expect("bob2");
    bob2.resume_with_token(tokens[1]);
    assert!(pump_all(&mut host, &mut [&mut bob2], |host| {
        host.joined_count() == 1 && host.reconnect_stats().resumed == 1
    }));
    let bob_new = bob2.assigned_peer().unwrap();
    assert_eq!(bob_new.raw(), 1);
    let mut carol2 = NetSession::client(&addr, "Carol", identity.clone()).expect("carol2");
    carol2.resume_with_token(tokens[2]);
    assert!(pump_all(&mut host, &mut [&mut carol2], |host| {
        host.joined_count() == 2 && host.reconnect_stats().resumed == 2
    }));
    let carol_new = carol2.assigned_peer().unwrap();
    assert_eq!(carol_new.raw(), 2);
    assert_eq!(host.reconnect_stats().active_grace, 1, "only Alice still held");
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (2, 1, 1));
    assert_eq!(
        host.server_players().unwrap().state_of(bob_new).unwrap().position,
        poses[1]
    );
    assert_eq!(
        host.server_players().unwrap().state_of(carol_new).unwrap().position,
        poses[2]
    );
    assert_eq!(host.authority().peer_ammo(bob_new), Some(29));
    assert_eq!(host.authority().peer_ammo(carol_new), Some(30));
    assert_eq!(
        host.authority().items().peer_inventory(bob_new),
        &[("ammo_9x18".to_owned(), 1)]
    );
    assert_eq!(
        host.authority().items().peer_inventory(carol_new),
        &[("bandage".to_owned(), 1)]
    );

    // Alice's deadline passes: only her state goes; the active players keep everything.
    assert!(
        pump_all(&mut host, &mut [&mut bob2, &mut carol2], |host| {
            host.reconnect_stats().expired == 1
        }),
        "Alice's grace must expire"
    );
    let stats = host.reconnect_stats();
    assert_eq!((stats.resumed, stats.expired, stats.relocation_failures), (2, 1, 0));
    assert_eq!(stats.active_grace, 0);
    assert_eq!(host.joined_count(), 2);
    assert_eq!(host.host_session_counts().1, 1, "only Alice left");
    let players = host.server_players().unwrap();
    assert_eq!(players.peer_count(), 2, "two active players remain simulated");
    assert_eq!(players.state_of(bob_new).unwrap().position, poses[1]);
    assert_eq!(players.state_of(carol_new).unwrap().position, poses[2]);
    assert_eq!(host.authority().peer_ammo(bob_new), Some(29));
    assert_eq!(host.authority().peer_ammo(carol_new), Some(30));
    assert_eq!(
        host.authority().items().peer_inventory(bob_new),
        &[("ammo_9x18".to_owned(), 1)]
    );
    assert_eq!(
        host.authority().items().peer_inventory(carol_new),
        &[("bandage".to_owned(), 1)]
    );
    let world = players.world().stats();
    assert_eq!((world.characters, world.colliders), (2, 3));
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (2, 0, 2));

    // Alice resumes after her deadline: an ordinary fresh join, not a resume.
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice2");
    alice2.resume_with_token(tokens[0]);
    assert!(pump_all(&mut host, &mut [&mut alice2], |host| {
        host.joined_count() == 3
    }));
    assert!(wait_client(&mut host, &mut alice2, |c| c.session_token().is_some()));
    assert_eq!(alice2.resumed_from_peer(), None, "expired token joins fresh");
    assert_ne!(alice2.session_token(), Some(tokens[0]), "fresh token issued");
    let fresh_peer = alice2.assigned_peer().unwrap();
    assert_eq!(host.authority().peer_ammo(fresh_peer), Some(30));
    assert!(host.authority().items().peer_inventory(fresh_peer).is_empty());
    let fresh_pos = host
        .server_players()
        .unwrap()
        .state_of(fresh_peer)
        .unwrap()
        .position;
    assert!(
        (fresh_pos[0] - poses[0][0]).abs() > 1.0,
        "fresh spawn must not restore the expired pose: {fresh_pos:?}"
    );
    assert_eq!(host.reconnect_stats().resumed, 2, "no resume counted for the fresh join");
    // The active Bob and Carol are still untouched.
    assert_eq!(host.authority().peer_ammo(bob_new), Some(29));
    assert_eq!(host.authority().peer_ammo(carol_new), Some(30));
    assert_eq!(
        host.server_players().unwrap().state_of(carol_new).unwrap().position,
        poses[2]
    );
    alice2.shutdown();
    bob2.shutdown();
    carol2.shutdown();
    host.shutdown();
}

#[test]
fn held_sessions_survive_a_restart_and_resume_in_reverse_order() {
    use gwe_physics::PhysicsWorld;
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    let (alice_peer, bob_peer) = (
        alice.assigned_peer().unwrap(),
        bob.assigned_peer().unwrap(),
    );
    let (alice_token, bob_token) = (
        alice.session_token().unwrap(),
        bob.session_token().unwrap(),
    );
    // Valid resting poses (same height as the spawn, moved apart horizontally) so the
    // restarted host can restore both capsules without an overlap report.
    let alice_spawn = host
        .server_players()
        .unwrap()
        .state_of(alice_peer)
        .unwrap()
        .position;
    let bob_spawn = host
        .server_players()
        .unwrap()
        .state_of(bob_peer)
        .unwrap()
        .position;
    let alice_pos = [alice_spawn[0] + 4.0, alice_spawn[1], alice_spawn[2]];
    let bob_pos = [bob_spawn[0] - 4.0, bob_spawn[1], bob_spawn[2]];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(alice_peer, peer_state(alice_peer, alice_pos));
    host.server_players_mut()
        .unwrap()
        .set_peer_state(bob_peer, peer_state(bob_peer, bob_pos));
    let medkit = add_item(&mut host, 1, "medkit");
    let ammo = add_item(&mut host, 2, "ammo_9x18");
    assert!(host.authority_mut().items_mut().pickup(medkit, alice_peer).is_some());
    assert!(host.authority_mut().items_mut().pickup(ammo, bob_peer).is_some());
    bob.send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("bob fire");
    for _ in 0..20 {
        host.poll();
        bob.poll();
        host.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.authority().peer_ammo(bob_peer), Some(29));

    // Save the live session (both clients joined with resume tokens) and shut the server
    // down; a restarted host restores the held sessions from the same sections.
    let players = host.encode_players_section().expect("players section");
    let items = host.encode_items_section().expect("items section");
    let intents = host.encode_intents_section().expect("intents section");
    alice.shutdown();
    bob.shutdown();
    host.shutdown();

    let restarted_identity = identity.clone();
    let mut host2 = NetSession::host(0, 4, "Host", restarted_identity.clone()).expect("host2");
    host2.set_reconnect_grace(Duration::from_secs(5));
    host2
        .install_server_players(flat_server_players())
        .expect("host2 players");
    let decoded = NetSession::decode_server_sections(&players, &items, &intents)
        .expect("decode server sections");
    let applied = host2.apply_server_sections(decoded).expect("apply sections");
    assert_eq!((applied.peers, applied.held, applied.dropped), (2, 2, 0));
    assert_eq!(host2.reconnect_stats().active_grace, 2);
    let slot = host2.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (0, 2, 2));

    let addr2 = loopback_addr(&host2);
    // Bob returns first into the reused id 1 (Alice's restored held state is parked).
    let mut bob2 = NetSession::client(&addr2, "Bob", restarted_identity.clone()).expect("bob2");
    bob2.resume_with_token(bob_token);
    assert!(
        pump_all(&mut host2, &mut [&mut bob2], |host| {
            host.joined_count() == 1 && host.reconnect_stats().resumed == 1
        }),
        "Bob must resume after the restart"
    );
    let bob_new = bob2.assigned_peer().unwrap();
    assert_eq!(bob_new.raw(), 1);
    assert_eq!(
        host2.server_players().unwrap().state_of(bob_new).unwrap().position,
        bob_pos
    );
    assert_eq!(host2.authority().peer_ammo(bob_new), Some(29));
    assert_eq!(
        host2.authority().items().peer_inventory(bob_new),
        &[("ammo_9x18".to_owned(), 1)]
    );
    // The intent boundary survived the restart: replaying seq 1 is a duplicate.
    bob2.send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("replay intent");
    for _ in 0..20 {
        host2.poll();
        bob2.poll();
        host2.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host2.authority().peer_ammo(bob_new), Some(29), "replay did not fire");
    assert!(host2
        .intent_stats()
        .rejected_by
        .get("duplicate")
        .copied()
        .unwrap_or(0)
        >= 1);
    assert_eq!(host2.authority().peer_intent_boundary(bob_new), Some(1));

    // Alice returns next (id 2): her pose, item and full ammo are intact.
    let mut alice2 = NetSession::client(&addr2, "Alice", restarted_identity.clone()).expect("alice2");
    alice2.resume_with_token(alice_token);
    assert!(
        pump_all(&mut host2, &mut [&mut alice2], |host| {
            host.joined_count() == 2 && host.reconnect_stats().resumed == 2
        }),
        "Alice must resume after the restart"
    );
    let alice_new = alice2.assigned_peer().unwrap();
    assert_eq!(alice_new.raw(), 2);
    assert_eq!(
        host2.server_players().unwrap().state_of(alice_new).unwrap().position,
        alice_pos
    );
    assert_eq!(host2.authority().peer_ammo(alice_new), Some(30));
    assert_eq!(
        host2.authority().items().peer_inventory(alice_new),
        &[("medkit".to_owned(), 1)]
    );
    assert_eq!(host2.authority().items().item(medkit).unwrap().taken_by, Some(alice_new));
    assert_eq!(host2.authority().items().item(ammo).unwrap().taken_by, Some(bob_new));
    let world = host2.server_players().unwrap().world().stats();
    assert_eq!((world.characters, world.colliders), (2, 3));
    let stats = host2.reconnect_stats();
    assert_eq!((stats.resumed, stats.expired, stats.relocation_failures), (2, 0, 0));
    alice2.shutdown();
    bob2.shutdown();
    host2.shutdown();
}

#[test]
fn refused_relocation_keeps_both_sessions_and_does_not_confirm_the_resume() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    let mut carol = join_resumable_n(&mut host, &addr, &identity, "Carol", 3);
    let (alice_peer, bob_peer, carol_peer) = (
        alice.assigned_peer().unwrap(),
        bob.assigned_peer().unwrap(),
        carol.assigned_peer().unwrap(),
    );
    assert_eq!(carol_peer.raw(), 3);
    let (_alice_token, bob_token, carol_token) = (
        alice.session_token().unwrap(),
        bob.session_token().unwrap(),
        carol.session_token().unwrap(),
    );
    let alice_pos = [6.0f32, 0.0, 2.0];
    let bob_pos = [-4.0f32, 0.0, 5.0];
    let carol_pos = [2.0f32, 0.0, -6.0];
    for (peer, pos) in [
        (alice_peer, alice_pos),
        (bob_peer, bob_pos),
        (carol_peer, carol_pos),
    ] {
        host.server_players_mut()
            .unwrap()
            .set_peer_state(peer, peer_state(peer, pos));
    }
    let medkit = add_item(&mut host, 1, "medkit");
    let ammo = add_item(&mut host, 2, "ammo_9x18");
    assert!(host.authority_mut().items_mut().pickup(medkit, carol_peer).is_some());
    assert!(host.authority_mut().items_mut().pickup(ammo, carol_peer).is_some());
    // Carol fires once: her authoritative state (pose, ammo, inventory) is the landmark
    // that must survive every refused relocation of the other sessions.
    carol
        .send_intent(Intent::fire(1, Tick::new(1), 0, 0.0, 0.0))
        .expect("carol fire");
    for _ in 0..20 {
        host.poll();
        carol.poll();
        host.service_world(None);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(host.authority().peer_ammo(carol_peer), Some(29));
    assert_eq!(
        host.authority().items().peer_inventory(carol_peer),
        &[("medkit".to_owned(), 1), ("ammo_9x18".to_owned(), 1)]
    );

    // All three drop: three held sessions, no leaves.
    alice.shutdown();
    bob.shutdown();
    carol.shutdown();
    assert!(pump_all(
        &mut host,
        &mut [&mut alice, &mut bob, &mut carol],
        |host| host.joined_count() == 0 && host.reconnect_stats().active_grace == 3
    ));
    assert_eq!(host.host_session_counts(), (3, 0, 0));

    // (a) Refusal on the intent authority mapping: Alice's held authority state is missing,
    // so parking her session before Bob's resume must fail without touching either session.
    host.authority_mut().peer_left(alice_peer);
    let mut bob2 = NetSession::client(&addr, "Bob", identity.clone()).expect("bob2");
    bob2.resume_with_token(bob_token);
    assert!(
        pump_all(&mut host, &mut [&mut bob2], |host| {
            host.reconnect_stats().relocation_failures == 1
        }),
        "the refused relocation must be counted"
    );
    assert!(
        wait_fatal(&mut host, &mut bob2),
        "the refused relocation must reject the handshake, not hang"
    );
    let fatal = bob2.take_fatal().expect("reject fatal");
    assert!(
        fatal.contains("session resume failed"),
        "reject reason must name the refusal: {fatal}"
    );
    let stats = host.reconnect_stats();
    assert_eq!(stats.resumed, 0, "no resume counted on refusal");
    assert_eq!(stats.active_grace, 3, "all held sessions kept");
    assert_eq!(host.joined_count(), 0, "no client published");
    assert_eq!(host.host_session_counts().0, 3, "no join counted");
    let players = host.server_players().unwrap();
    assert!(players.has_peer(alice_peer), "Alice's player state untouched");
    assert!(players.has_peer(bob_peer), "Bob's player state untouched");
    assert_eq!(players.state_of(bob_peer).unwrap().position, bob_pos);
    assert_eq!(players.state_of(alice_peer).unwrap().position, alice_pos);
    assert_eq!(players.peer_count(), 3, "no state moved by the refusal");
    assert!(host.authority().has_peer(bob_peer));
    assert!(host.authority().has_peer(carol_peer));
    assert_eq!(
        host.authority().items().peer_inventory(carol_peer),
        &[("medkit".to_owned(), 1), ("ammo_9x18".to_owned(), 1)],
        "Carol's inventory untouched by the refusal"
    );
    bob2.shutdown();
    pump_all(&mut host, &mut [&mut bob2], |_| true);

    // (b) Refusal on the player simulation mapping: Bob's held player state is missing, so
    // the resume rolls the parked Alice session back and keeps both records.
    host.authority_mut().peer_joined(alice_peer);
    host.server_players_mut().unwrap().remove_peer(bob_peer);
    let mut bob3 = NetSession::client(&addr, "Bob", identity.clone()).expect("bob3");
    bob3.resume_with_token(bob_token);
    assert!(
        pump_all(&mut host, &mut [&mut bob3], |host| {
            host.reconnect_stats().relocation_failures == 2
        }),
        "refusal on the player mapping must be counted"
    );
    assert!(
        wait_fatal(&mut host, &mut bob3),
        "refusal on the player mapping must reject the handshake"
    );
    let players = host.server_players().unwrap();
    assert!(players.has_peer(alice_peer), "Alice's state kept after rollback");
    assert!(players.has_peer(carol_peer), "Carol still simulated");
    assert_eq!(
        players.peer_count(),
        2,
        "parked copy rolled back, nothing moved (Alice + Carol)"
    );
    assert_eq!(
        players.state_of(alice_peer).unwrap().position,
        alice_pos,
        "Alice stays under her own peer id"
    );
    assert_eq!(host.reconnect_stats().resumed, 0);
    assert_eq!(host.reconnect_stats().active_grace, 3);
    bob3.shutdown();
    pump_all(&mut host, &mut [&mut bob3], |_| true);

    // (c) Fresh join refusing to park a broken held session: the join is refused with a
    // reason, the held records stay, and the untouched sessions are not touched.
    host.server_players_mut().unwrap().remove_peer(alice_peer);
    let mut dave = NetSession::client(&addr, "Dave", identity.clone()).expect("dave");
    assert!(
        pump_all(&mut host, &mut [&mut dave], |host| {
            host.reconnect_stats().relocation_failures == 3
        }),
        "the fresh join must be refused while a held session cannot be parked"
    );
    assert!(
        wait_fatal(&mut host, &mut dave),
        "the refused fresh join must reject the handshake"
    );
    let fatal = dave.take_fatal().expect("dave fatal");
    assert!(
        fatal.contains("cannot keep held session") || fatal.contains("handshake rejected"),
        "{fatal}"
    );
    assert_eq!(host.joined_count(), 0);
    assert_eq!(host.host_session_counts().0, 3, "refused fresh join is not a join");
    assert_eq!(host.reconnect_stats().active_grace, 3, "held sessions kept");
    assert_eq!(host.reconnect_stats().resumed, 0);
    dave.shutdown();
    pump_all(&mut host, &mut [&mut dave], |_| true);

    // (d) Repair Alice's player state: Carol (whose state was never damaged) resumes and
    // keeps her pose, ammo and inventory; Alice is parked aside, not dropped.
    host.server_players_mut()
        .unwrap()
        .add_peer(alice_peer)
        .expect("re-add alice");
    let mut carol2 = NetSession::client(&addr, "Carol", identity.clone()).expect("carol2");
    carol2.resume_with_token(carol_token);
    assert!(
        pump_all(&mut host, &mut [&mut carol2], |host| {
            host.joined_count() == 1 && host.reconnect_stats().resumed == 1
        }),
        "Carol must resume once the parking works again"
    );
    let carol_new = carol2.assigned_peer().unwrap();
    assert_eq!(carol_new.raw(), 1, "transport reused the lowest free id");
    assert_eq!(
        host.server_players().unwrap().state_of(carol_new).unwrap().position,
        carol_pos,
        "Carol's pose survived the failed attempts"
    );
    assert_eq!(host.authority().peer_ammo(carol_new), Some(29));
    assert_eq!(
        host.authority().items().peer_inventory(carol_new),
        &[("medkit".to_owned(), 1), ("ammo_9x18".to_owned(), 1)],
        "Carol's inventory survived the failed attempts"
    );
    assert_eq!(host.authority().items().item(ammo).unwrap().taken_by, Some(carol_new));
    assert_eq!(host.authority().items().item(medkit).unwrap().taken_by, Some(carol_new));
    let stats = host.reconnect_stats();
    assert_eq!((stats.resumed, stats.expired, stats.relocation_failures), (1, 0, 3));
    assert_eq!(stats.active_grace, 2, "Alice and Bob still held");
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (1, 2, 1));
    assert_eq!(
        host.server_players().unwrap().peer_count(),
        2,
        "Carol active + parked Alice"
    );
    carol2.shutdown();
    host.shutdown();
}

#[test]
fn refused_player_spawn_keeps_no_client_record_and_a_retry_joins() {
    use crate::player::PlayerConfig;
    use gwe_assets_xray::FoliageField;
    use gwe_net::PROTOCOL_VERSION;
    use gwe_physics::{PhysicsWorld, Vec3 as PVec3};
    use gwe_physics_rapier::RapierPhysicsWorld;
    use gwe_render::ViewFocus;

    // Plan 66 C4: a host whose world has no free capsule refuses the join with a reason
    // instead of registering a client without a player.
    let identity = test_identity("factory");
    let mut host = NetSession::host(0, 4, "Host", identity.clone()).expect("host");
    host.set_reconnect_grace(Duration::from_secs(5));
    let cfg = PlayerConfig::default();
    // Empty world: no walkable floor under the focus, the spawn search has no candidate.
    let empty_world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
    let blocked = super::super::players::ServerPlayers::from_world(
        empty_world,
        cfg,
        ViewFocus {
            center: glam::Vec3::new(0.0, 1.2, 0.0),
            radius: 3.0,
        },
        FoliageField::empty(),
        WaterField::default(),
    );
    host.install_server_players(blocked).expect("blocked players");
    let addr = loopback_addr(&host);
    let mut carol = NetSession::client(&addr, "Carol", identity.clone()).expect("carol");
    carol.enable_session_resume();
    assert!(
        wait_fatal(&mut host, &mut carol),
        "the refused join must answer with a reason, not hang"
    );
    let fatal = carol.take_fatal().expect("fatal");
    assert!(
        fatal.contains("cannot prepare player") || fatal.contains("handshake rejected"),
        "refusal reason must reach the client: {fatal}"
    );
    assert_eq!(host.joined_count(), 0, "no client slot is left occupied");
    assert_eq!(host.host_session_counts(), (0, 0, 1));
    assert_eq!(host.reconnect_stats().tokens_issued, 0, "no token for a refused join");
    assert_eq!(host.reconnect_stats().active_grace, 0, "no held record for a refused join");
    assert!(host.joined_peers().is_empty());
    assert!(host.authority().stats().accepted == 0);
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (0, 0, 4));
    let attempted = carol.assigned_peer().unwrap_or(PeerId::FIRST_CLIENT);
    assert!(!host.authority().has_peer(attempted), "no authority record kept");
    assert!(!host.server_players().unwrap().has_peer(attempted), "no player kept");
    assert_eq!(
        host.server_players().unwrap().world().stats().characters,
        0,
        "no capsule reserved for the refused client"
    );
    assert!(PROTOCOL_VERSION >= 7, "resumed intent boundary");
    carol.shutdown();
    pump_all(&mut host, &mut [&mut carol], |_| true);

    // The map is fixed (a player layer with a free capsule): a new join succeeds.
    host.install_server_players(flat_server_players())
        .expect("flat players");
    let mut dave = NetSession::client(&addr, "Dave", identity.clone()).expect("dave");
    dave.enable_session_resume();
    assert!(
        pump_all(&mut host, &mut [&mut dave], |host| host.joined_count() == 1),
        "a join must succeed once a capsule can be prepared"
    );
    assert!(wait_client(&mut host, &mut dave, |c| c.session_token().is_some()));
    assert_eq!(host.host_session_counts(), (1, 0, 1));
    assert!(host.server_players().unwrap().has_peer(dave.assigned_peer().unwrap()));
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (1, 0, 3));
    dave.shutdown();
    host.shutdown();
}

#[test]
fn resumed_client_input_continues_after_the_acknowledged_boundary() {
    use crate::player::{PlayerConfig, PlayerInput, PlayerSystem};
    use gwe_assets_xray::FoliageField;
    use gwe_net::PROTOCOL_VERSION;
    use gwe_physics::{BodyDesc, ColliderShape, PhysicsWorld, Vec3 as PVec3};
    use gwe_physics_rapier::RapierPhysicsWorld;
    use gwe_render::ViewFocus;

    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let cfg = PlayerConfig::default();
    let focus = ViewFocus {
        center: glam::Vec3::new(0.0, 1.2, 0.0),
        radius: 3.0,
    };
    let mut world = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
    world
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(80.0, 0.5, 80.0))
                .at(PVec3::new(0.0, -0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    world.step(1.0 / 60.0);
    let mut player = PlayerSystem::new_shared(
        &mut world,
        cfg,
        focus,
        FoliageField::empty(),
        WaterField::default(),
    )
    .expect("client player");
    let input = PlayerInput {
        forward: 1.0,
        run: true,
        ..PlayerInput::default()
    };

    let mut alice = NetSession::client(&addr, "Alice", identity.clone()).expect("alice");
    alice.enable_session_resume();
    assert!(pump_all(&mut host, &mut [&mut alice], |host| {
        host.joined_count() == 1
    }));
    assert!(wait_client(&mut host, &mut alice, |c| c.session_token().is_some()));
    let old_peer = alice.assigned_peer().unwrap();
    let token = alice.session_token().unwrap();
    alice.enable_client_predictor();

    // Drive real predicted input: the packets travel over loopback UDP and are applied by
    // the host's authoritative player step.
    for _ in 0..30 {
        alice.poll();
        alice
            .step_local_player(&input, 1.0 / 60.0, false, &mut player, Some(&mut world))
            .expect("client step");
        std::thread::sleep(Duration::from_millis(1));
        host.poll();
        host.host_step_players(1);
    }
    assert!(
        host.server_players().unwrap().acked_seq(old_peer) > 0,
        "authoritative commands were applied before the drop"
    );
    // Leave accepted-but-unapplied commands on the broken connection.
    let accepted = host
        .server_players()
        .unwrap()
        .accepted_seq(old_peer)
        .unwrap_or(0);
    let queued: Vec<gwe_net::InputCommand> = (1..=3u32)
        .map(|offset| gwe_net::InputCommand {
            tick: Tick::new(u64::from(accepted + offset)),
            seq: accepted + offset,
            axes: [1.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            buttons: 0,
            jump: false,
            run: true,
            sprint: false,
        })
        .collect();
    assert_eq!(
        host.server_players_mut()
            .unwrap()
            .handle_input(old_peer, &gwe_net::InputPacket::new(queued)),
        3,
        "three late commands were accepted for the old connection"
    );
    let queued_before = host.server_players().unwrap().queued_commands(old_peer);
    assert!(queued_before > 0);

    // Drop and resume: the host discards the unapplied queue and the returning client
    // continues numbering from the acknowledged (applied) boundary.
    assert!(drop_into_grace(&mut host, &mut alice, 1));
    let boundary_applied = host.server_players().unwrap().acked_seq(old_peer);
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice2");
    alice2.resume_with_token(token);
    assert!(
        pump_all(&mut host, &mut [&mut alice2], |host| {
            host.joined_count() == 1 && host.reconnect_stats().resumed == 1
        }),
        "Alice resumes within grace"
    );
    let new_peer = alice2.assigned_peer().unwrap();
    assert_eq!(
        host.server_players().unwrap().queued_commands(new_peer),
        0,
        "the unapplied queue of the broken connection is discarded on resume"
    );
    assert_eq!(
        host.server_players().unwrap().accepted_seq(new_peer),
        Some(host.server_players().unwrap().acked_seq(new_peer)),
        "accepted boundary equals the applied boundary after resume"
    );
    let boundary = host.server_players().unwrap().acked_seq(new_peer);
    let accepted_before = host.server_players().unwrap().stats().inputs_accepted;

    // The returning client is a fresh session/predictor: it syncs from the authoritative
    // state announced by the host and its first command must be accepted and applied.
    alice2.enable_client_predictor();
    let mut world2 = RapierPhysicsWorld::with_gravity(PVec3::new(0.0, cfg.gravity, 0.0));
    world2
        .add_body(
            &BodyDesc::static_body(ColliderShape::cuboid(80.0, 0.5, 80.0))
                .at(PVec3::new(0.0, -0.5, 0.0))
                .with_material(0.9, 0.0),
        )
        .unwrap();
    world2.step(1.0 / 60.0);
    let mut player2 = PlayerSystem::new_shared(
        &mut world2,
        cfg,
        focus,
        FoliageField::empty(),
        WaterField::default(),
    )
    .expect("client2 player");
    // Wait for the authoritative local state of the resumed session, then sync.
    for _ in 0..60 {
        alice2.poll();
        host.poll();
        if alice2
            .predictor()
            .map_or(false, |p| p.authoritative_position().is_some() || p.is_synced())
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    alice2
        .step_local_player(&input, 1.0 / 60.0, false, &mut player2, Some(&mut world2))
        .expect("resumed client step");
    let predictor = alice2.predictor().expect("predictor");
    assert!(predictor.is_synced(), "predictor must sync from the resumed state");
    let first_new = super::super::players::seq_next(boundary);
    assert_eq!(
        predictor.pending_seqs().first().copied(),
        Some(first_new),
        "first command after sync continues after the acknowledged boundary ({boundary})"
    );
    assert_eq!(
        predictor.next_seq(),
        super::super::players::seq_next(first_new),
        "the predictor numbers the following command after the first new one"
    );
    for _ in 0..12 {
        alice2.poll();
        alice2
            .step_local_player(&input, 1.0 / 60.0, false, &mut player2, Some(&mut world2))
            .expect("resumed client step");
        std::thread::sleep(Duration::from_millis(1));
        host.poll();
        host.host_step_players(1);
        alice2.poll();
    }
    let acked_now = host.server_players().unwrap().acked_seq(new_peer);
    assert!(
        super::super::players::seq_after(acked_now, boundary),
        "new commands after the resumed sync must be applied (boundary {boundary}, applied {acked_now})"
    );
    assert!(
        super::super::players::seq_after(
            boundary,
            boundary_applied,
        ) || boundary == boundary_applied,
        "resume boundary never moves backwards"
    );
    assert!(
        host.server_players().unwrap().stats().inputs_accepted > accepted_before,
        "the resumed client's continued command numbers are accepted by the host"
    );
    assert!(PROTOCOL_VERSION >= 7, "resumed intent boundary");
    alice2.shutdown();
    host.shutdown();
}

// ---- plan 69 C1: returns with reused transport ids (2 -> 1 and parking at 65534) --------

#[test]
fn returning_peer_resumes_into_the_freed_id_of_an_item_owner_that_left_for_good() {
    use gwe_physics::PhysicsWorld;
    let (mut host, identity) = connect_host(Duration::from_millis(1000));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let alice_peer = alice.assigned_peer().unwrap();
    assert_eq!(alice_peer.raw(), 1);
    let medkit = add_item(&mut host, 1, "medkit");
    assert!(host
        .authority_mut()
        .items_mut()
        .pickup(medkit, alice_peer)
        .is_some());
    assert_eq!(
        host.authority().items().item(medkit).unwrap().taken_by,
        Some(alice_peer)
    );
    let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    let bob_peer = bob.assigned_peer().unwrap();
    assert_eq!(bob_peer.raw(), 2);
    let bob_token = bob.session_token().unwrap();
    let bob_pos = [-4.0f32, 0.0, 5.0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(bob_peer, peer_state(bob_peer, bob_pos));

    // A (id 1, who took the item) leaves first; B (id 2) goes into the reserve 300 ms later,
    // so B's own deadline is still ahead when A's expires.
    alice.shutdown();
    assert!(pump_all(&mut host, &mut [&mut bob], |host| {
        host.joined_count() == 1 && host.reconnect_stats().active_grace == 1
    }));
    for _ in 0..300 {
        host.poll();
        bob.poll();
        std::thread::sleep(Duration::from_millis(1));
    }
    bob.shutdown();
    assert!(pump_all(&mut host, &mut [&mut bob], |host| {
        host.reconnect_stats().active_grace == 2
    }));
    // A's grace expires: she is gone for good; the item stays taken with no owner bound to
    // the freed transport id 1.
    let mut none: [&mut NetSession; 0] = [];
    assert!(
        pump_all(&mut host, &mut none, |host| host.reconnect_stats().expired == 1),
        "A's grace must expire"
    );
    let stats = host.reconnect_stats();
    assert_eq!((stats.expired, stats.active_grace), (1, 1), "only A expired, B still held");
    let item = host.authority().items().item(medkit).expect("item record kept");
    assert!(item.taken, "the item left the world with its owner");
    assert_eq!(item.taken_by, None, "no owner is bound to the freed id 1");
    assert!(host.authority().items().peer_inventory(alice_peer).is_empty());

    // B returns on the reused id 1: the 2 -> 1 relocation is accepted even though the item
    // was taken by the id 1 before.
    let mut bob2 = NetSession::client(&addr, "Bob", identity.clone()).expect("bob2");
    bob2.resume_with_token(bob_token);
    assert!(
        pump_all(&mut host, &mut [&mut bob2], |host| {
            host.joined_count() == 1 && host.reconnect_stats().resumed == 1
        }),
        "B must resume into the freed id of the departed item owner"
    );
    let bob_new = bob2.assigned_peer().unwrap();
    assert_eq!(bob_new.raw(), 1, "the transport reused the freed id 1");
    let stats = host.reconnect_stats();
    assert_eq!(stats.relocation_failures, 0, "the 2 -> 1 relocation is accepted");
    assert_eq!((stats.resumed, stats.expired, stats.active_grace), (1, 1, 0));
    assert_eq!(
        host.server_players().unwrap().state_of(bob_new).unwrap().position,
        bob_pos,
        "B keeps his own pose"
    );
    assert!(
        host.authority().items().peer_inventory(bob_new).is_empty(),
        "B inherits no inventory"
    );
    assert!(
        host.authority_mut().items_mut().pickup(medkit, bob_new).is_none(),
        "the taken item cannot be picked up a second time"
    );
    let items = host.authority().items().items();
    assert_eq!(
        items.iter().filter(|item| item.key == medkit).count(),
        1,
        "no duplicate item record"
    );
    let item = host.authority().items().item(medkit).unwrap();
    assert!(item.taken && item.taken_by.is_none(), "the item stays taken without an owner");
    let players = host.server_players().unwrap();
    assert_eq!(players.peer_count(), 1, "one player state (B)");
    let world = players.world().stats();
    assert_eq!(
        (world.characters, world.colliders),
        (1, 2),
        "A's capsule released on expiry, B's kept across the relocation"
    );
    bob2.shutdown();
    host.shutdown();
}

#[test]
fn parked_held_sessions_do_not_block_parking_or_the_reused_id_after_expiry() {
    let parked = PeerId::new(0xFFFE);
    let (mut host, identity) = connect_host(Duration::from_millis(900));
    let addr = loopback_addr(&host);
    // A (id 1) takes the item and goes into the reserve.
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let alice_peer = alice.assigned_peer().unwrap();
    assert_eq!(alice_peer.raw(), 1);
    let medkit = add_item(&mut host, 1, "medkit");
    assert!(host
        .authority_mut()
        .items_mut()
        .pickup(medkit, alice_peer)
        .is_some());
    let alice_pos = [6.0f32, 0.0, 2.0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(alice_peer, peer_state(alice_peer, alice_pos));
    alice.shutdown();
    let mut none: [&mut NetSession; 0] = [];
    assert!(pump_all(&mut host, &mut none, |host| {
        host.joined_count() == 0 && host.reconnect_stats().active_grace == 1
    }));

    // A fresh B takes the reused id 1: A's held session (with the item mark) is parked at
    // 65534, B inherits nothing.
    let mut bob = NetSession::client(&addr, "Bob", identity.clone()).expect("bob");
    bob.enable_session_resume();
    assert!(
        pump_all(&mut host, &mut [&mut bob], |host| {
            host.joined_count() == 1 && host.slot_availability().reserved == 1
        }),
        "the fresh join must be admitted by parking A's held session"
    );
    let bob_peer = bob.assigned_peer().unwrap();
    assert_eq!(bob_peer.raw(), 1, "the transport reused A's id");
    assert!(wait_client(&mut host, &mut bob, |c| c.session_token().is_some()));
    let bob_token = bob.session_token().unwrap();
    let bob_pos = [-7.0f32, 0.0, 3.0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(bob_peer, peer_state(bob_peer, bob_pos));
    assert_eq!(
        host.reconnect.grace_entries[0].peer,
        parked,
        "A's held session is parked at 65534"
    );
    assert_eq!(
        host.authority().items().item(medkit).unwrap().taken_by,
        Some(parked),
        "the parked session carries A's item mark"
    );
    assert_eq!(
        host.authority().items().peer_inventory(parked),
        &[("medkit".to_owned(), 1)]
    );
    assert!(
        host.authority().items().peer_inventory(bob_peer).is_empty(),
        "B inherits nothing"
    );
    assert_eq!(host.reconnect_stats().relocation_failures, 0);
    assert_eq!(
        host.server_players().unwrap().state_of(parked).unwrap().position,
        alice_pos
    );

    // A's deadline expires: the parked item mark is dropped, the item stays taken without
    // an owner and the parked player state is released.
    assert!(
        pump_all(&mut host, &mut [&mut bob], |host| {
            host.reconnect_stats().expired == 1
        }),
        "A's grace must expire"
    );
    let item = host.authority().items().item(medkit).expect("item record kept");
    assert!(
        item.taken && item.taken_by.is_none(),
        "the item is taken without an owner after the expiry"
    );
    assert!(host.authority().items().peer_inventory(parked).is_empty());
    {
        let players = host.server_players().unwrap();
        assert!(!players.has_peer(parked), "A's player state is gone");
        assert_eq!(players.peer_count(), 1, "only B is simulated");
    }

    // B goes into the reserve and a fresh C gets the reused id 1: the parking candidate
    // 65534 (free again) must not be refused because of A's old item mark.
    bob.shutdown();
    assert!(pump_all(&mut host, &mut [&mut bob], |host| {
        host.joined_count() == 0 && host.reconnect_stats().active_grace == 1
    }));
    let mut carol = NetSession::client(&addr, "Carol", identity.clone()).expect("carol");
    carol.enable_session_resume();
    assert!(
        pump_all(&mut host, &mut [&mut carol], |host| {
            host.joined_count() == 1 && host.slot_availability().reserved == 1
        }),
        "C must be admitted: the old item mark must not block parking B's session at 65534"
    );
    let carol_peer = carol.assigned_peer().unwrap();
    assert_eq!(carol_peer.raw(), 1);
    assert!(wait_client(&mut host, &mut carol, |c| c.session_token().is_some()));
    assert_eq!(
        host.reconnect.grace_entries[0].peer,
        parked,
        "B's held session is parked at 65534"
    );
    let stats = host.reconnect_stats();
    assert_eq!(
        (stats.expired, stats.relocation_failures, stats.resumed),
        (1, 0, 0),
        "the parking of B's session was not refused"
    );
    let item = host.authority().items().item(medkit).unwrap();
    assert!(
        item.taken && item.taken_by.is_none(),
        "the stale item mark never came back"
    );
    assert!(host.authority().items().peer_inventory(carol_peer).is_empty());
    assert!(
        host.authority_mut().items_mut().pickup(medkit, carol_peer).is_none(),
        "no second pickup by C"
    );
    assert_eq!(
        host.server_players().unwrap().state_of(parked).unwrap().position,
        bob_pos,
        "B's held state moved to the parked id"
    );

    // B returns with her token and gets the free transport id 2 (C holds 1).
    let mut bob2 = NetSession::client(&addr, "Bob", identity.clone()).expect("bob2");
    bob2.resume_with_token(bob_token);
    assert!(
        pump_all(&mut host, &mut [&mut carol, &mut bob2], |host| {
            host.reconnect_stats().resumed == 1
        }),
        "B must resume from the parked session"
    );
    let bob_new = bob2.assigned_peer().unwrap();
    assert_eq!(bob_new.raw(), 2);
    assert_eq!(
        host.server_players().unwrap().state_of(bob_new).unwrap().position,
        bob_pos,
        "B keeps her own pose"
    );
    assert!(host.authority().items().peer_inventory(bob_new).is_empty());
    assert!(host.authority().items().item(medkit).unwrap().taken_by.is_none());
    assert_eq!(host.reconnect_stats().relocation_failures, 0);
    bob2.shutdown();
    carol.shutdown();
    host.shutdown();
}

#[test]
fn parking_skips_a_candidate_whose_item_mark_is_already_bound() {
    // Plan 69 C1: the parking search accounts for the candidate's suitability and keeps
    // looking when a candidate cannot take the session (here: an item record of a legacy
    // save still names 65534), instead of failing the join after picking the first free id.
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let alice_peer = alice.assigned_peer().unwrap();
    assert_eq!(alice_peer.raw(), 1);
    alice.shutdown();
    let mut none: [&mut NetSession; 0] = [];
    assert!(pump_all(&mut host, &mut none, |host| {
        host.joined_count() == 0 && host.reconnect_stats().active_grace == 1
    }));
    // A legacy (pre-migration) item mark bound to the highest parking candidate 65534.
    let medkit = add_item(&mut host, 1, "medkit");
    let stale = PeerId::new(0xFFFE);
    assert!(host.authority_mut().items_mut().pickup(medkit, stale).is_some());
    // A fresh client gets the reused id 1: Alice's held session must be parked one step
    // lower (65533) because 65534 is refused by the item mark.
    let mut bob = NetSession::client(&addr, "Bob", identity.clone()).expect("bob");
    bob.enable_session_resume();
    assert!(
        pump_all(&mut host, &mut [&mut bob], |host| {
            host.joined_count() == 1 && host.slot_availability().reserved == 1
        }),
        "the fresh join must be admitted by parking Alice's session"
    );
    let bob_peer = bob.assigned_peer().unwrap();
    assert_eq!(bob_peer.raw(), 1, "the transport reused Alice's id");
    assert_eq!(
        host.reconnect.grace_entries[0].peer,
        PeerId::new(0xFFFD),
        "the unsuitable candidate 65534 is skipped, parking continues downwards"
    );
    assert_eq!(host.reconnect_stats().relocation_failures, 0, "the parking is not refused");
    assert_eq!(
        host.authority().items().item(medkit).unwrap().taken_by,
        Some(stale),
        "the legacy item mark is untouched by the parking"
    );
    assert!(
        host.authority().items().peer_inventory(bob_peer).is_empty(),
        "the fresh client inherits nothing"
    );
    assert!(host.authority().items().peer_inventory(PeerId::new(0xFFFD)).is_empty());
    bob.shutdown();
    host.shutdown();
}

#[test]
fn item_owner_id_stays_free_for_a_returning_peer_after_a_save_round_trip() {
    let (mut host, identity) = connect_host(Duration::from_millis(400));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let alice_peer = alice.assigned_peer().unwrap();
    let medkit = add_item(&mut host, 1, "medkit");
    assert!(host
        .authority_mut()
        .items_mut()
        .pickup(medkit, alice_peer)
        .is_some());
    let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    let bob_peer = bob.assigned_peer().unwrap();
    let bob_token = bob.session_token().unwrap();
    let bob_spawn = host
        .server_players()
        .unwrap()
        .state_of(bob_peer)
        .unwrap()
        .position;
    let bob_pos = [bob_spawn[0] - 4.0, bob_spawn[1], bob_spawn[2]];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(bob_peer, peer_state(bob_peer, bob_pos));
    // A expires (gone for good, the item is taken without an owner); B is still connected.
    alice.shutdown();
    assert!(pump_all(&mut host, &mut [&mut bob], |host| {
        host.joined_count() == 1 && host.reconnect_stats().expired == 1
    }));
    assert_eq!(host.authority().items().item(medkit).unwrap().taken_by, None);
    // Save the server sections and restart the host from them.
    let players = host.encode_players_section().expect("players section");
    let items = host.encode_items_section().expect("items section");
    let intents = host.encode_intents_section().expect("intents section");
    bob.shutdown();
    host.shutdown();
    let mut host2 = NetSession::host(0, 4, "Host", identity.clone()).expect("host2");
    host2.set_reconnect_grace(Duration::from_secs(5));
    host2
        .install_server_players(flat_server_players())
        .expect("host2 players");
    let decoded = NetSession::decode_server_sections(&players, &items, &intents)
        .expect("decode server sections");
    let applied = host2.apply_server_sections(decoded).expect("apply sections");
    assert_eq!(
        (applied.peers, applied.held, applied.dropped),
        (1, 1, 0),
        "B held, A gone for good"
    );
    let item = host2.authority().items().item(medkit).expect("item survives the save");
    assert!(item.taken, "the taken item stays out of the world");
    assert_eq!(item.taken_by, None, "no owner for the departed id");
    assert!(host2.authority().items().peer_inventory(alice_peer).is_empty());

    // B returns after the restart: the freed id 1 is handed out again and the 2 -> 1
    // relocation is accepted; the item stays a single taken record.
    let addr2 = loopback_addr(&host2);
    let mut bob2 = NetSession::client(&addr2, "Bob", identity.clone()).expect("bob2");
    bob2.resume_with_token(bob_token);
    assert!(
        pump_all(&mut host2, &mut [&mut bob2], |host| {
            host.joined_count() == 1 && host.reconnect_stats().resumed == 1
        }),
        "B must resume after the restart"
    );
    let bob_new = bob2.assigned_peer().unwrap();
    assert_eq!(bob_new.raw(), 1, "the freed id is reused after the restart");
    assert_eq!(
        host2.server_players().unwrap().state_of(bob_new).unwrap().position,
        bob_pos
    );
    assert_eq!(host2.reconnect_stats().relocation_failures, 0);
    assert!(host2.authority().items().peer_inventory(bob_new).is_empty());
    assert!(
        host2.authority_mut().items_mut().pickup(medkit, bob_new).is_none(),
        "no second pickup after the restart"
    );
    let item = host2.authority().items().item(medkit).unwrap();
    assert!(item.taken && item.taken_by.is_none());
    bob2.shutdown();
    host2.shutdown();
}

// ---- plan 69 C2: expired reserves are finalized before admission, with one `now` -------

fn connect_host_with(max_clients: usize, grace: Duration) -> (NetSession, LevelIdentity) {
    let identity = test_identity("factory");
    let mut host = NetSession::host(0, max_clients, "Host", identity.clone()).expect("host");
    host.set_reconnect_grace(grace);
    host.install_server_players(flat_server_players())
        .expect("server players");
    (host, identity)
}

#[test]
fn expired_reserve_frees_the_slot_before_the_join_of_the_same_poll() {
    // Plan 69 C2: one step before the deadline the reserve still occupies the only free
    // slot (the fresh join is refused with ServerFull), at the deadline and after it the
    // record is finalized before the admission of the same poll and the join is admitted.
    for (label, offset_ms) in [
        ("one step before the deadline", 3000i64),
        ("exactly at the deadline", 0i64),
        ("after the deadline", -50i64),
    ] {
        let (mut host, identity) = connect_host_with(2, Duration::from_secs(5));
        let addr = loopback_addr(&host);
        let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
        let alice_token = alice.session_token().unwrap();
        let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
        assert_eq!(host.slot_availability().available, 0, "{label}: two of two slots taken");
        alice.shutdown();
        assert!(pump_all(&mut host, &mut [&mut bob], |host| {
            host.joined_count() == 1 && host.reconnect_stats().active_grace == 1
        }));
        let slot = host.slot_availability();
        assert_eq!((slot.joined, slot.reserved, slot.available), (1, 1, 0), "{label}");

        // Let the fresh client reach its transport connection and send its `ClientHello`
        // without polling the host again: the queued hello and the reserve deadline below
        // then meet in the same poll.
        let mut carol = NetSession::client(&addr, "Carol", identity.clone()).expect("carol");
        let mut hello_sent = false;
        for _ in 0..4000 {
            host.poll();
            carol.poll();
            if carol.assigned_peer().is_some() {
                hello_sent = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            hello_sent,
            "{label}: the fresh client must reach its transport connection"
        );
        std::thread::sleep(Duration::from_millis(10));
        // Drive the deadline relative to now: the next host poll processes the queued hello
        // with the record before, exactly at or after its deadline.
        let now = Instant::now();
        host.reconnect.grace_entries[0].deadline = if offset_ms >= 0 {
            now + Duration::from_millis(offset_ms as u64)
        } else {
            now - Duration::from_millis((-offset_ms) as u64)
        };
        assert!(
            pump_all(&mut host, &mut [&mut carol], |host| {
                host.joined_count() == 2 || host.reject_count == 1
            }),
            "{label}: the fresh join must be answered, not hang"
        );
        if offset_ms > 0 {
            // Before the deadline: the reserve still counts, the join is refused and the
            // slot is only freed on the next poll after the expiry.
            assert_eq!(host.reject_count, 1, "{label}: the fresh join is refused");
            assert_eq!(host.joined_count(), 1, "{label}: nobody admitted");
            assert!(wait_fatal(&mut host, &mut carol), "{label}: the reason reaches the client");
            let fatal = carol.take_fatal().expect("reject fatal");
            assert!(fatal.contains("server full"), "{label}: {fatal}");
            let stats = host.reconnect_stats();
            assert_eq!((stats.expired, stats.active_grace), (0, 1), "{label}: still held");
            assert_eq!(host.slot_availability().available, 0, "{label}");
            // The reserve is still returnable before its deadline: Alice resumes her session.
            let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice2");
            alice2.resume_with_token(alice_token);
            assert!(
                pump_all(&mut host, &mut [&mut alice2], |host| {
                    host.reconnect_stats().resumed == 1
                }),
                "{label}: the reserve is resumable before its deadline"
            );
            assert_eq!(alice2.resumed_from_peer(), Some(PeerId::new(1)));
            let stats = host.reconnect_stats();
            assert_eq!((stats.expired, stats.active_grace), (0, 0), "{label}");
            alice2.shutdown();
            pump_all(&mut host, &mut [&mut alice2], |_| true);
        } else {
            // At the deadline and after it: the expired record is finalized in the same
            // poll, before admission, so the fresh join takes the freed slot right away.
            assert_eq!(host.reject_count, 0, "{label}: no ServerFull after the expiry");
            assert_eq!(host.joined_count(), 2, "{label}: the fresh join is admitted");
            let stats = host.reconnect_stats();
            assert_eq!((stats.expired, stats.active_grace), (1, 0), "{label}: finalized once");
            assert_eq!(stats.resumed, 0, "{label}: a fresh join, not a resume");
            assert_eq!(carol.resumed_from_peer(), None, "{label}");
            let carol_peer = carol.assigned_peer().expect("assigned peer");
            assert_eq!(carol_peer.raw(), 1, "{label}: the freed id is reused");
            assert!(
                host.server_players().unwrap().has_peer(carol_peer),
                "{label}: the admitted client is simulated"
            );
            assert!(host.authority().has_peer(carol_peer), "{label}");
            let slot = host.slot_availability();
            assert_eq!((slot.joined, slot.reserved, slot.available), (2, 0, 0), "{label}");
        }
        carol.shutdown();
        bob.shutdown();
        pump_all(&mut host, &mut [&mut carol, &mut bob], |_| true);
        host.shutdown();
    }
}

#[test]
fn a_resume_presented_exactly_at_the_deadline_joins_fresh() {
    // Plan 69 C2: the agreed boundary is kept: a record is expired at `deadline <= now`,
    // so a return exactly at the deadline is a fresh join, not a resume.
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable(&mut host, &addr, &identity, "Alice");
    let alice_peer = alice.assigned_peer().unwrap();
    let token = alice.session_token().unwrap();
    let pos = [6.0f32, 0.0, 2.0];
    host.server_players_mut()
        .unwrap()
        .set_peer_state(alice_peer, peer_state(alice_peer, pos));
    alice.shutdown();
    let mut none: [&mut NetSession; 0] = [];
    assert!(pump_all(&mut host, &mut none, |host| {
        host.reconnect_stats().active_grace == 1
    }));
    host.reconnect.grace_entries[0].deadline = Instant::now();
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice2");
    alice2.resume_with_token(token);
    assert!(
        pump_all(&mut host, &mut [&mut alice2], |host| host.joined_count() == 1),
        "the returning client joins after the boundary"
    );
    let stats = host.reconnect_stats();
    assert_eq!(
        (stats.resumed, stats.expired, stats.active_grace),
        (0, 1, 0),
        "exactly at the deadline the session expires: fresh join, not a resume"
    );
    assert_eq!(alice2.resumed_from_peer(), None, "not a resumed session");
    assert_ne!(alice2.session_token(), Some(token), "a fresh token is issued");
    let fresh_peer = alice2.assigned_peer().expect("assigned peer");
    let fresh_pos = host
        .server_players()
        .unwrap()
        .state_of(fresh_peer)
        .unwrap()
        .position;
    assert!(
        (fresh_pos[0] - pos[0]).abs() > 1.0,
        "the expired pose is not restored: {fresh_pos:?}"
    );
    alice2.shutdown();
    host.shutdown();
}

#[test]
fn two_joins_in_one_batch_take_the_single_slot_freed_by_the_expired_reserve() {
    // Plan 69 C2: one expired reserve frees exactly one slot. Two joins presented in the
    // same batch (one `now`, the expiry finalized once before them) admit the first and
    // refuse the second with `ServerFull`.
    let (mut host, identity) = connect_host_with(2, Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    alice.shutdown();
    assert!(pump_all(&mut host, &mut [&mut bob], |host| {
        host.joined_count() == 1 && host.reconnect_stats().active_grace == 1
    }));
    assert_eq!(host.slot_availability().available, 0, "the reserve occupies the last slot");
    // The deadline is reached at the batch time.
    host.reconnect.grace_entries[0].deadline = Instant::now();
    let now = Instant::now();
    // `poll` finalizes the expired records once, before the events of the same poll.
    host.host_expire_grace(now);
    let stats = host.reconnect_stats();
    assert_eq!((stats.expired, stats.active_grace), (1, 0), "expired once before the batch");
    let hello = |name: &str| {
        NetMessage::ClientHello(gwe_net::ClientHello {
            protocol: gwe_net::PROTOCOL_VERSION,
            level: identity.name.clone(),
            configs_hash: identity.configs_hash,
            geom_hash: identity.geom_hash,
            cform_hash: identity.cform_hash,
            name: name.to_owned(),
        })
        .encode_envelope()
    };
    let first = PeerId::new(3);
    let second = PeerId::new(4);
    host.handle_host_data(first, Channel::ReliableOrdered, hello("Ben"), now);
    host.handle_host_data(second, Channel::ReliableOrdered, hello("Cam"), now);
    assert_eq!(host.joined_count(), 2, "Bob + the first join of the batch");
    assert_eq!(host.reject_count, 1, "the second join of the batch is refused");
    let mut joined = host.joined_peers();
    joined.sort();
    assert_eq!(joined, vec![PeerId::new(2), first], "the first join took the freed slot");
    assert!(host.server_players().unwrap().has_peer(first));
    assert!(!host.server_players().unwrap().has_peer(second));
    assert!(host.authority().has_peer(first));
    assert!(!host.authority().has_peer(second));
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (2, 0, 0));
    assert_eq!(host.host_session_counts().2, 1, "one rejected handshake counted");
    let (reject, _) = host.rejected.get(&second).expect("the refuse is recorded");
    assert_eq!(reject.code, gwe_net::RejectCode::ServerFull, "{}", reject.reason);
    bob.shutdown();
    host.shutdown();
}

#[test]
fn two_fresh_joins_arriving_together_are_admitted_after_the_reserve_expires() {
    // Plan 69 C2 over the real poll path: both fresh clients knock while the last reserve
    // is due; its expiry is handled before the first admission of that poll, so neither
    // join is refused with ServerFull.
    let (mut host, identity) = connect_host_with(3, Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable_n(&mut host, &addr, &identity, "Alice", 1);
    let mut bob = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    alice.shutdown();
    assert!(pump_all(&mut host, &mut [&mut bob], |host| {
        host.joined_count() == 1 && host.reconnect_stats().active_grace == 1
    }));
    assert_eq!(
        host.slot_availability().available,
        1,
        "one slot left while the reserve holds one"
    );
    host.reconnect.grace_entries[0].deadline = Instant::now();
    let mut ben = NetSession::client(&addr, "Ben", identity.clone()).expect("ben");
    let mut cam = NetSession::client(&addr, "Cam", identity.clone()).expect("cam");
    assert!(
        pump_all(&mut host, &mut [&mut ben, &mut cam], |host| {
            host.joined_count() == 3 || host.reject_count > 0
        }),
        "both fresh joins must be answered"
    );
    let stats = host.reconnect_stats();
    assert_eq!(stats.expired, 1, "the due reserve is finalized once");
    assert_eq!(stats.active_grace, 0);
    assert_eq!(
        host.reject_count, 0,
        "no ServerFull: the freed slot was visible to the joins of the same poll"
    );
    assert_eq!(host.joined_count(), 3, "Bob + Ben + Cam");
    let slot = host.slot_availability();
    assert_eq!((slot.joined, slot.reserved, slot.available), (3, 0, 0));
    ben.shutdown();
    cam.shutdown();
    bob.shutdown();
    host.shutdown();
}

// ---- plan 69 I2: the reserve and the resume leave the peer with neutral control --------

#[test]
fn held_peer_control_is_disabled_in_the_reserve_and_neutral_after_the_resume() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = join_resumable(&mut host, &addr, &identity, "Alice");
    let old_peer = alice.assigned_peer().unwrap();
    let token = alice.session_token().unwrap();
    let speed = |host: &NetSession, peer: PeerId| -> f32 {
        let state = host.server_players().unwrap().state_of(peer).unwrap();
        (state.velocity[0] * state.velocity[0] + state.velocity[2] * state.velocity[2]).sqrt()
    };
    // Run forward: 20 commands are applied at once (the queue drains, no TTL collapse).
    // Then leave unapplied commands with a jump on the broken connection.
    let run: Vec<gwe_net::InputCommand> = (1..=20u32)
        .map(|seq| gwe_net::InputCommand {
            tick: Tick::new(u64::from(seq)),
            seq,
            axes: [1.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            buttons: 0,
            jump: false,
            run: true,
            sprint: false,
        })
        .collect();
    assert_eq!(
        host.server_players_mut()
            .unwrap()
            .handle_input(old_peer, &gwe_net::InputPacket::new(run)),
        20
    );
    host.host_step_players(20);
    assert_eq!(host.server_players().unwrap().acked_seq(old_peer), 20);
    let queued: Vec<gwe_net::InputCommand> = (21..=25u32)
        .map(|seq| gwe_net::InputCommand {
            tick: Tick::new(u64::from(seq)),
            seq,
            axes: [1.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            buttons: 0,
            jump: seq == 21,
            run: true,
            sprint: false,
        })
        .collect();
    assert_eq!(
        host.server_players_mut()
            .unwrap()
            .handle_input(old_peer, &gwe_net::InputPacket::new(queued)),
        5
    );
    assert!(speed(&host, old_peer) > 1.0, "the peer is running before the departure");

    // Leave into the reserve: the control of the held peer is disabled.
    assert!(drop_into_grace(&mut host, &mut alice, 1));
    {
        let players = host.server_players().unwrap();
        assert_eq!(players.queued_commands(old_peer), 0, "the queued commands are discarded");
        assert_eq!(players.accepted_seq(old_peer), Some(20), "accepted boundary on applied");
        assert_eq!(players.acked_seq(old_peer), 20, "last processed number kept");
        assert_eq!(
            players.state_of(old_peer).unwrap().acked_seq,
            20,
            "the applied boundary is what the client is told"
        );
    }
    // While the session waits in the reserve the body keeps stepping physics only: it
    // decelerates, never lifts (the dropped jump is gone) and executes no command.
    let mut current = speed(&host, old_peer);
    let ground = host.server_players().unwrap().state_of(old_peer).unwrap().position[1];
    for tick in 0..10 {
        host.poll();
        host.host_step_players(1);
        let state = host.server_players().unwrap().state_of(old_peer).unwrap();
        let next = speed(&host, old_peer);
        assert!(
            next <= current + 1.0e-3,
            "tick {tick}: the reserved peer must not accelerate ({current} -> {next})"
        );
        assert!(
            state.position[1] <= ground + 0.05 && state.velocity[1] <= 1.0e-3,
            "tick {tick}: the dropped jump must not fire (y {})",
            state.position[1]
        );
        assert_eq!(host.server_players().unwrap().acked_seq(old_peer), 20);
        assert_eq!(host.server_players().unwrap().queued_commands(old_peer), 0);
        current = next;
    }

    // Return on a new transport id: the resumed peer is neutral until fresh input arrives.
    let mut alice2 = NetSession::client(&addr, "Alice", identity.clone()).expect("alice2");
    alice2.resume_with_token(token);
    assert!(
        pump_all(&mut host, &mut [&mut alice2], |host| {
            host.joined_count() == 1 && host.reconnect_stats().resumed == 1
        }),
        "Alice resumes within grace"
    );
    let new_peer = alice2.assigned_peer().unwrap();
    assert_eq!(host.server_players().unwrap().queued_commands(new_peer), 0);
    assert_eq!(host.server_players().unwrap().acked_seq(new_peer), 20);
    current = speed(&host, new_peer);
    for tick in 0..6 {
        host.host_step_players(1);
        let next = speed(&host, new_peer);
        assert!(
            next <= current + 1.0e-3,
            "return tick {tick}: no old axis may resume after the return ({current} -> {next})"
        );
        assert_eq!(
            host.server_players().unwrap().acked_seq(new_peer),
            20,
            "return tick {tick}: the discarded commands are never applied"
        );
        current = next;
    }
    // Fresh input continues after the acknowledged boundary and applied again.
    let fresh = gwe_net::InputCommand {
        tick: Tick::new(21),
        seq: 21,
        axes: [1.0, 0.0],
        yaw: 0.0,
        pitch: 0.0,
        buttons: 0,
        jump: true,
        run: true,
        sprint: false,
    };
    assert_eq!(
        host.server_players_mut()
            .unwrap()
            .handle_input(new_peer, &gwe_net::InputPacket::new(vec![fresh])),
        1,
        "the continued numbering is accepted after the resume"
    );
    host.host_step_players(10);
    assert_eq!(host.server_players().unwrap().acked_seq(new_peer), 21);
    assert!(
        host.server_players().unwrap().state_of(new_peer).unwrap().position[1] > ground + 0.05,
        "fresh input works after the return"
    );
    alice2.shutdown();
    host.shutdown();
}

// ---- plan 100A: client resume request, token-safe logs and capped reserve restore ----

mod capture_log {
    use std::sync::{Mutex, Once, OnceLock};

    pub struct CaptureLogger;

    static LOGS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    static INIT: Once = Once::new();

    impl log::Log for CaptureLogger {
        fn enabled(&self, metadata: &log::Metadata) -> bool {
            metadata.level() <= log::Level::Trace
        }

        fn log(&self, record: &log::Record) {
            if !self.enabled(record.metadata()) {
                return;
            }
            if let Some(logs) = LOGS.get() {
                if let Ok(mut guard) = logs.lock() {
                    guard.push(format!("{}", record.args()));
                }
            }
        }

        fn flush(&self) {}
    }

    pub fn init() {
        INIT.call_once(|| {
            let _ = LOGS.get_or_init(|| Mutex::new(Vec::new()));
            let _ = log::set_boxed_logger(Box::new(CaptureLogger));
            log::set_max_level(log::LevelFilter::Trace);
        });
    }

    pub fn lines() -> Vec<String> {
        LOGS.get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

#[test]
fn client_resumable_constructor_requests_a_session_token_before_first_exchange() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    // The application sends nothing until it can poll. A cancelled client
    // never starts a handshake, even if shutdown is followed by a late poll.
    let mut cancelled = NetSession::prepare_resumable_client(&addr, "Cancel", identity.clone()).unwrap();
    cancelled.shutdown();
    cancelled.poll();
    assert_eq!(cancelled.transport_stats().packets_sent, 0);
    let mut client =
        NetSession::prepare_resumable_client(&addr, "Resumer", identity.clone()).expect("resumable client");
    assert_eq!(client.transport_stats().packets_sent, 0);
    assert!(
        client.session_resume_enabled(),
        "working-path client must agree on resume before the first exchange"
    );
    let joined = pump_host_client(&mut host, &mut client, |host, client| {
        host.joined_count() == 1 && client.is_connected() && client.session_token().is_some()
    });
    assert!(joined, "resumable client must receive a session token");
    assert_eq!(host.reconnect_stats().tokens_issued, 1);
    let peer = client.assigned_peer().expect("assigned peer");
    assert_eq!(host.peer_session_token(peer), client.session_token());
    client.shutdown();
    host.shutdown();
}

#[test]
fn resume_success_and_rejection_logs_never_contain_the_token() {
    capture_log::init();
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut alice = NetSession::client_resumable(&addr, "LeakProbe", identity.clone())
        .expect("resumable client");
    let joined = pump_host_client(&mut host, &mut alice, |host, client| {
        host.joined_count() == 1 && client.is_connected() && client.session_token().is_some()
    });
    assert!(joined);
    let token = alice.session_token().expect("session token");
    assert_ne!(token, 0);

    // Successful return inside the grace window.
    alice.shutdown();
    assert!(pump_host_client(&mut host, &mut alice, |host, _| {
        host.joined_count() == 0 && host.reconnect_stats().active_grace == 1
    }));
    let mut alice2 = NetSession::client(&addr, "LeakProbe", identity.clone()).expect("alice2");
    alice2.resume_with_token(token);
    let resumed = pump_host_client(&mut host, &mut alice2, |host, client| {
        host.joined_count() == 1
            && host.reconnect_stats().resumed == 1
            && client.is_connected()
            && client.session_token().is_some()
    });
    assert!(resumed, "token must resume the held session");

    // Rejection: the same active token is presented by another client.
    let mut impostor =
        NetSession::client(&addr, "LeakImpostor", identity.clone()).expect("impostor");
    impostor.resume_with_token(token);
    let rejected = pump_host_client(&mut host, &mut impostor, |_, client| {
        client.fatal().is_some()
    });
    assert!(rejected, "active token replay must be rejected");

    // Unknown token: fresh join with a new token issued.
    let unknown = token
        .wrapping_mul(3)
        .wrapping_add(0x9e37_79b9_7f4a_7c15)
        .max(1);
    assert_ne!(unknown, token);
    let mut stranger =
        NetSession::client(&addr, "LeakStranger", identity.clone()).expect("stranger");
    stranger.resume_with_token(unknown);
    let fresh_join = pump_host_client(&mut host, &mut stranger, |_, client| {
        client.is_connected() && client.session_token().is_some()
    });
    assert!(fresh_join, "unknown token must fall back to a fresh join");

    let forms = |value: u64| -> Vec<String> {
        vec![
            format!("{value:#018x}"),
            format!("{value:#x}"),
            format!("{value:#X}"),
            format!("{value:016x}"),
            format!("{value}"),
        ]
    };
    if let Some(fatal) = impostor.fatal() {
        for form in forms(token) {
            assert!(
                !fatal.contains(&form),
                "rejection error leaked the token ({form}): {fatal}"
            );
        }
    }
    let lines = capture_log::lines();
    for (label, value) in [("resumed token", token), ("unknown token", unknown)] {
        for form in forms(value) {
            assert!(
                !lines.iter().any(|line| line.contains(&form)),
                "captured log leaked {label} ({form})"
            );
        }
    }
    alice2.shutdown();
    impostor.shutdown();
    stranger.shutdown();
    host.shutdown();
}

#[test]
fn restored_reserves_obey_max_clients_and_refuse_an_oversized_save() {
    use super::super::server_save::{
        DecodedServerSections, SavedAuthority, SavedItems, SavedPeer, SavedPeerActions,
        SavedPlayers, SavedSession,
    };

    let identity = test_identity("factory");
    let mut players = SavedPlayers::default();
    let mut grace = Vec::new();
    let mut authority_peers = Vec::new();
    for index in 0..16u16 {
        let peer = PeerId::new(index + 1);
        let position = [f32::from(index) * 2.0 - 15.0, 0.05, 0.0];
        players.peers.push(SavedPeer {
            peer,
            state: peer_state(peer, position),
            last_accepted_seq: None,
            last_applied_seq: 0,
            commands_applied: 0,
            queue: Vec::new(),
        });
        grace.push(SavedGraceEntry {
            token: 0x1000 + u64::from(index),
            name: format!("Saved{index}"),
            peer,
            remaining_ms: 5_000,
        });
        authority_peers.push(SavedPeerActions {
            peer,
            joined: true,
            alive: true,
            hp: 100.,
            armed: true,
            ammo: 30,
            reload_until_ms: 0,
            last_fire_ms: None,
            last_seq: None,
            tokens: 10.0,
            last_token_ms: 0,
        });
    }
    let decoded = DecodedServerSections {
        session: SavedSession { players, grace },
        items: SavedItems::default(),
        authority: SavedAuthority {
            now_ms: 0,
            peers: authority_peers,
        },
    };

    // 16 -> 2: the restore is refused before any state changes.
    let mut small = NetSession::host(0, 2, "Small", identity.clone()).expect("small host");
    small.set_reconnect_grace(Duration::from_secs(5));
    small
        .install_server_players(flat_server_players())
        .expect("small players");
    let err = small
        .apply_server_sections(decoded.clone())
        .expect_err("restoring 16 reserves into 2 slots must be refused");
    assert!(err.contains("16 resumable session"), "{err}");
    assert!(err.contains("max_clients=2"), "{err}");
    assert_eq!(small.reconnect_stats().active_grace, 0);
    assert_eq!(small.joined_count(), 0);
    assert!(
        small
            .server_players()
            .unwrap()
            .state_of(PeerId::new(1))
            .is_none(),
        "a refused restore must not touch any player state"
    );
    let slots = small.slot_availability();
    assert_eq!((slots.max_clients, slots.joined, slots.reserved, slots.available), (2, 0, 0, 2));

    // 16 -> 16: all reserves fit the limit; the full reserve table refuses fresh joins but
    // one of the saved sessions can still resume into its restored state.
    let mut full = NetSession::host(0, 16, "Full", identity.clone()).expect("full host");
    full.set_reconnect_grace(Duration::from_secs(5));
    full.install_server_players(flat_server_players())
        .expect("full players");
    let applied = full
        .apply_server_sections(decoded)
        .expect("16 reserves fit 16 slots");
    assert_eq!((applied.peers, applied.held, applied.dropped), (16, 16, 0));
    let slots = full.slot_availability();
    assert_eq!(
        (slots.max_clients, slots.joined, slots.reserved, slots.available),
        (16, 0, 16, 0)
    );
    let restored = full
        .server_players()
        .unwrap()
        .state_of(PeerId::new(1))
        .expect("saved peer restored");
    assert_eq!(restored.position, [-15.0, 0.05, 0.0]);
    let addr = loopback_addr(&full);
    let mut fresh = NetSession::client(&addr, "Fresh", identity.clone()).expect("fresh client");
    let refused = pump_host_client(&mut full, &mut fresh, |_, client| client.fatal().is_some());
    assert!(refused, "a full reserve table must refuse a fresh join");
    assert!(
        fresh
            .fatal()
            .is_some_and(|fatal| fatal.contains("server full")),
        "{:?}",
        fresh.fatal()
    );

    let mut saved = NetSession::client(&addr, "Saved0", identity.clone()).expect("saved client");
    saved.resume_with_token(0x1000);
    let resumed = pump_host_client(&mut full, &mut saved, |host, client| {
        host.joined_count() == 1
            && host.reconnect_stats().resumed == 1
            && client.is_connected()
            && client.resumed_from_peer().is_some()
    });
    assert!(resumed, "a saved reserve must remain resumable within the limit");
    assert_eq!(full.reconnect_stats().active_grace, 15);
    fresh.shutdown();
    saved.shutdown();
    full.shutdown();
}

#[test]
fn automatic_return_resets_old_replica_and_restores_only_the_matching_character() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut client = NetSession::prepare_resumable_client(&addr, "Alice", identity.clone()).unwrap();
    client.enable_auto_return();
    assert!(pump_host_client(&mut host, &mut client, |_, c| c.is_connected() && c.session_token().is_some()));
    let token = client.session_token();
    let peer = client.assigned_peer().unwrap();
    assert_eq!(cache::read(&cache::key(&addr, "Bob", &identity)), None);
    assert_eq!(cache::read(&cache::key(&addr, "Alice", &identity)), token);
    host.replicate_tick(Tick::new(4200), &[npc_object(1, 0.0)]);
    assert!(wait_client(&mut host, &mut client, |c| c.replicated_tick().raw() == 4200));
    // Simulate a broken connection. The app keeps polling the same object.
    client.transport.close();
    client.poll();
    assert_eq!(client.replicated_tick(), Tick::ZERO);
    assert!(!client.is_connected());
    assert!(pump_host_client(&mut host, &mut client, |_, c| c.resumed_from_peer() == Some(peer)));
    assert_eq!(client.session_token(), token);
    host.replicate_tick(Tick::new(600), &[npc_object(2, 1.0)]);
    assert!(wait_client(&mut host, &mut client, |c| c.replicated_tick().raw() == 600));
    assert!(drop_into_grace(&mut host, &mut client, 1));
    let mut restarted = NetSession::prepare_resumable_client(&addr, "Alice", identity).unwrap();
    restarted.enable_auto_return();
    assert!(wait_client(&mut host, &mut restarted, |c| c.resumed_from_peer().is_some()));
    assert_eq!(restarted.session_token(), token);
    assert_eq!(host.reconnect_stats().resumed, 2);
}

#[test]
fn one_peer_cannot_occupy_the_entire_intent_queue() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let first = join_resumable(&mut host, &addr, &identity, "Alice");
    let second = join_resumable_n(&mut host, &addr, &identity, "Bob", 2);
    let now = Instant::now();
    for seq in 1..=64 {
        host.handle_host_intent(first.assigned_peer().unwrap(), Intent::reload(seq, Tick::new(1)), now);
    }
    host.handle_host_intent(second.assigned_peer().unwrap(), Intent::reload(1, Tick::new(1)), now);
    assert_eq!(host.wave22c.pending_intents.len(), 33);
    assert_eq!(host.wave22c.pending_intents.last().unwrap().0, second.assigned_peer().unwrap());
}

#[test]
fn automatic_return_keeps_fire_sequence_for_scripted_reload_after_replay() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut client = NetSession::prepare_resumable_client(&addr, "Alice", identity).unwrap();
    client.enable_auto_return();
    assert!(pump_host_client(&mut host, &mut client, |_, c| c.is_connected() && c.session_token().is_some()));
    let first = client.assigned_peer().unwrap();
    for seq in [30, 5] {
        client.send_intent(Intent::fire(seq, Tick::new(1), 0, 0.0, 0.0)).unwrap();
    }
    assert!(pump_host_client(&mut host, &mut client, |h, _| h.wave22c.pending_intents.len() == 2));
    host.service_world(None);
    assert_eq!(host.authority().peer_ammo(first), Some(29));
    client.transport.close();
    client.poll();
    assert!(pump_host_client(&mut host, &mut client, |_, c| c.resumed_from_peer() == Some(first)));
    let resumed = client.assigned_peer().unwrap();
    client.set_intent_script("reload").unwrap();
    assert!(pump_host_client(&mut host, &mut client, |h, _| !h.wave22c.pending_intents.is_empty()));
    host.service_world(None);
    assert_eq!(host.authority().peer_intent_boundary(resumed), Some(31));
    assert_eq!(host.authority().stats().reload, 1);
    assert_eq!(host.authority().peer_ammo(resumed), Some(29));
}

#[test]
fn restarted_client_resumes_script_at_authoritative_intent_boundary() {
    let (mut host, identity) = connect_host(Duration::from_secs(5));
    let addr = loopback_addr(&host);
    let mut client = NetSession::client(&addr, "Alice", identity.clone()).unwrap();
    client.enable_session_resume();
    assert!(wait_client(&mut host, &mut client, |c| c.session_token().is_some()));
    let token = client.session_token().unwrap();
    client.send_intent(Intent::fire(30, Tick::new(1), 0, 0.0, 0.0)).unwrap();
    assert!(pump_host_client(&mut host, &mut client, |h, _| !h.wave22c.pending_intents.is_empty()));
    host.service_world(None);
    assert!(drop_into_grace(&mut host, &mut client, 1));
    drop(client);

    let mut restarted = NetSession::client(&addr, "Alice", identity).unwrap();
    restarted.resume_with_token(token);
    restarted.set_intent_script("reload").unwrap();
    assert!(pump_host_client(&mut host, &mut restarted, |h, _| !h.wave22c.pending_intents.is_empty()));
    assert!(restarted.resumed_from_peer().is_some());
    host.service_world(None);
    let peer = restarted.assigned_peer().unwrap();
    assert_eq!(host.authority().peer_intent_boundary(peer), Some(31));
    assert_eq!(host.authority().stats().reload, 1);
    assert_eq!(host.authority().peer_ammo(peer), Some(29));
}
