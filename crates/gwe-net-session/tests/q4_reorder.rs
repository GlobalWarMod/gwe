//! Q4 regression fixture (plan 62 §7 Q4): client replica HP when the
//! authoritative `Damage` event and the snapshot delta arrive in different
//! orders.
//!
//! `net_app::handle_client_game_events` applies an authoritative `Damage`
//! event through [`ClientReplication::apply_event_damage`] (the same call the
//! client session uses) and `net_app::handle_client_delta` applies the
//! replicated snapshot through [`ClientReplication::apply`]. The two messages
//! travel different channels (replicated delta vs reliable ordered game
//! event), so the snapshot can arrive before a delayed event.
//!
//! These tests drive the real `HostReplication` (delta publication) and
//! `ClientReplication` (snapshot + event application) code through their
//! public API. A full `NetSession` loopback cannot force the two channels to
//! reorder deterministically without editing `net_app.rs` (the transport is
//! UDP and `handle_client_data` / `handle_client_game_events` are private),
//! so this is the minimal model of the exact reorder: the replica must stay
//! at the server HP (80) in both arrival orders instead of dropping twice
//! (100 -> 80 -> 60). The test intentionally fails until the network owner
//! makes the replica the HP source (the event becomes feedback / one-shot FX
//! or carries a revision).

use gwe_net::{NetMessage, ObjectState, PeerId, Tick};
use gwe_net_session::net_app::replication::{
    ClientReplication, HostReplication, Outgoing, ReplicatedObject, ReplicationConfig, FLAG_ALIVE,
    KIND_NPC,
};

fn npc(hp: f32) -> ReplicatedObject {
    ReplicatedObject {
        key: 0,
        kind: KIND_NPC,
        state: ObjectState {
            position: [0.0, 0.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            velocity: [0.0, 0.0, 0.0],
            anim_clip: 1,
            anim_phase: 0.0,
            hp,
            flags: FLAG_ALIVE,
        },
        sector: None,
    }
}

fn apply_outgoing(client: &mut ClientReplication, outgoing: &[Outgoing]) {
    for message in outgoing {
        if let NetMessage::Delta(delta) = &message.message {
            let _ = client.apply(delta);
        }
    }
}

/// Host publishes one NPC at full HP; the client receives the full snapshot.
fn joined_client() -> (HostReplication, ClientReplication, Vec<ReplicatedObject>, u32) {
    let peer = PeerId::new(1);
    let mut host = HostReplication::new(ReplicationConfig::default());
    host.client_joined(peer);
    let mut client = ClientReplication::new();
    let mut objects = vec![npc(100.0)];
    let out = host.replicate(Tick::new(1), &objects);
    apply_outgoing(&mut client, &out);
    host.ack_client(peer, Tick::new(1));
    let id = client
        .object_ids()
        .next()
        .expect("full snapshot must replicate the NPC");
    let hp = client.object(id).expect("replicated NPC").hp;
    assert!((hp - 100.0).abs() <= 0.05, "initial replica hp {hp}");
    // Keep the host-side object list in sync with the registered state.
    objects[0].state = *client.object(id).expect("state");
    (host, client, objects, id)
}

/// Snapshot delta arrives first (server HP already 80), then the delayed
/// `Damage { amount: 20 }` event arrives. The replica must stay at the server
/// HP 80; the current code subtracts the damage a second time (100 -> 80 ->
/// 60) and the next delta (HP unchanged on the server) does not restore it.
#[test]
#[ignore = "plan 62 Q4 reproduction: server replication must become the HP source (network owner fix pending)"]
fn q4_snapshot_before_delayed_damage_event_keeps_server_hp() {
    let (mut host, mut client, mut objects, id) = joined_client();

    // Server applies 20 damage: HP 100 -> 80 and publishes tick 2.
    objects[0].state.hp = 80.0;
    let out2 = host.replicate(Tick::new(2), &objects);
    // Reorder: the delta overtakes the reliable game event.
    apply_outgoing(&mut client, &out2);
    host.ack_client(PeerId::new(1), Tick::new(2));
    let hp_after_delta = client.object(id).expect("replica").hp;
    assert!(
        (hp_after_delta - 80.0).abs() <= 0.05,
        "snapshot delta must carry the server HP 80, got {hp_after_delta}"
    );

    // The delayed authoritative Damage event arrives afterwards.
    let hp_after_event = client
        .apply_event_damage(id, 20.0)
        .expect("replicated target");
    // The next publish moves the NPC (position change) while the server HP is
    // still 80: the delta carries no HP field.
    objects[0].state.position[0] += 1.0;
    let out3 = host.replicate(Tick::new(3), &objects);
    apply_outgoing(&mut client, &out3);
    let hp_after_next_delta = client.object(id).expect("replica").hp;

    assert!(
        (hp_after_event - 80.0).abs() <= 0.05 && (hp_after_next_delta - 80.0).abs() <= 0.05,
        "Q4 double damage: server hp 80, delta-then-Damage(20) gave hp {hp_after_event:.2} \
         after the event and {hp_after_next_delta:.2} after the next delta (expected 80.00 \
         in both arrival orders; the replica must be the HP source)"
    );
}

/// The opposite order (event first, snapshot delta next) already converges to
/// the server HP; kept as the control of the reorder fixture.
#[test]
fn q4_damage_event_before_snapshot_delta_converges_to_server_hp() {
    let (mut host, mut client, mut objects, id) = joined_client();

    // Server applies the shot and publishes tick 2.
    objects[0].state.hp = 80.0;
    let out2 = host.replicate(Tick::new(2), &objects);
    // Event arrives first: the replica subtracts 20 from its local 100.
    let hp_after_event = client
        .apply_event_damage(id, 20.0)
        .expect("replicated target");
    assert!(
        (hp_after_event - 80.0).abs() <= 0.05,
        "event first: hp {hp_after_event}"
    );
    // Then the snapshot delta (carrying the authoritative HP 80) applies.
    apply_outgoing(&mut client, &out2);
    let hp_final = client.object(id).expect("replica").hp;
    assert!(
        (hp_final - 80.0).abs() <= 0.05,
        "event-then-delta: hp {hp_final} (server 80)"
    );
}
