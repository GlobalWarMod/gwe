//! Q4 regression fixture (plan 62 §7 Q4, plan 66 §7 G1): client replica HP and object
//! existence when the authoritative `Damage`/`Death`/`ItemPicked` events and the snapshot
//! deltas arrive in different orders.
//!
//! Plan 66 G1 fix: the replicated snapshot stream (`ClientReplication::apply`) is the single
//! source of HP, flags and existence for NPCs and items. Authoritative gameplay events
//! (`apply_event_damage` / `apply_event_death` / `apply_event_pickup`) are one-shot effects
//! (sound, reaction, HUD, Lua named events): they never subtract HP, rewrite flags or remove
//! objects, so a delayed event cannot double-apply damage after a delta and a stale snapshot
//! cannot resurrect an object.
//!
//! These tests drive the real `HostReplication` (delta publication) and `ClientReplication`
//! (snapshot + event ledger) code through their public API. The two channels cannot be
//! reordered deterministically inside a full `NetSession` loopback without editing
//! `net_app.rs` (the transport is UDP and `handle_client_data` /
//! `handle_client_game_events` are private), so this is the minimal model of the exact
//! reorder: the replica must stay at the server HP (80) in both arrival orders instead of
//! dropping twice (100 -> 80 -> 60).

use gwe_net::{GameEvent, NetMessage, ObjectState, PeerId, Tick};
use gwe_net_session::net_app::replication::{
    ClientReplication, EventDisposition, HostReplication, Outgoing, ReplicatedObject,
    ReplicationConfig, FLAG_ALIVE, KIND_ITEM, KIND_NPC,
};

fn object(kind: u16, hp: f32) -> ReplicatedObject {
    ReplicatedObject {
        key: 0,
        kind,
        state: ObjectState {
            position: [0.0, 0.0, 0.0],
            yaw: 0.0,
            pitch: 0.0,
            velocity: [0.0, 0.0, 0.0],
            anim_clip: 1,
            anim_phase: 0.0,
            hp,
            flags: if kind == KIND_NPC { FLAG_ALIVE } else { 0 },
            npc: None,
        },
        sector: None,
    }
}

fn npc(hp: f32) -> ReplicatedObject {
    object(KIND_NPC, hp)
}

fn apply_outgoing(client: &mut ClientReplication, outgoing: &[Outgoing]) {
    for message in outgoing {
        if let NetMessage::Delta(delta) = &message.message {
            let _ = client.apply(delta);
        }
    }
}

/// Host publishes one NPC at full HP; the client receives the full snapshot. The fifth
/// element is the initial full-snapshot delta (kept for stale-replay checks).
fn joined_client(
) -> (
    HostReplication,
    ClientReplication,
    Vec<ReplicatedObject>,
    u32,
    gwe_net::SnapshotDelta,
) {
    joined_object(npc(100.0))
}

/// Like [`joined_client`] for one arbitrary replicated object (NPC or item).
fn joined_object(
    mut objects_one: ReplicatedObject,
) -> (
    HostReplication,
    ClientReplication,
    Vec<ReplicatedObject>,
    u32,
    gwe_net::SnapshotDelta,
) {
    let peer = PeerId::new(1);
    let mut host = HostReplication::new(ReplicationConfig::default());
    host.client_joined(peer);
    let mut client = ClientReplication::new();
    let mut objects = vec![objects_one];
    let out = host.replicate(Tick::new(1), &objects);
    apply_outgoing(&mut client, &out);
    host.ack_client(peer, Tick::new(1));
    let id = client
        .object_ids()
        .next()
        .expect("full snapshot must replicate the object");
    let hp = client.object(id).expect("replicated object").hp;
    assert!((hp - objects_one.state.hp).abs() <= 0.05, "initial replica hp {hp}");
    // Keep the host-side object list in sync with the registered state.
    objects_one.state = *client.object(id).expect("state");
    objects[0] = objects_one;
    let initial = outgoing_delta(&out);
    (host, client, objects, id, initial)
}

/// Snapshot delta arrives first (server HP already 80), then the delayed
/// `Damage { amount: 20 }` event arrives. The replica must stay at the server HP 80:
/// the event must not subtract the damage a second time (100 -> 80 -> 60).
#[test]
fn q4_snapshot_before_delayed_damage_event_keeps_server_hp() {
    let (mut host, mut client, mut objects, id, _initial) = joined_client();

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

    // The delayed authoritative Damage event arrives afterwards (effects only).
    let hp_after_event = client
        .apply_event_damage(id, 20.0)
        .expect("replicated target");
    assert!(
        (hp_after_event - 80.0).abs() <= 0.05,
        "delayed Damage event must not subtract HP again: {hp_after_event} (expected 80)"
    );

    // The next publish moves the NPC (position change only) while the server HP is still
    // 80: the delta carries no HP field and must not roll HP back.
    objects[0].state.position[0] += 1.0;
    let out3 = host.replicate(Tick::new(3), &objects);
    apply_outgoing(&mut client, &out3);
    let replica = client.object(id).expect("replica");
    assert!(
        (replica.position[0] - 1.0).abs() <= 0.02,
        "position-only delta must apply (position {})",
        replica.position[0]
    );
    assert!(
        (replica.hp - 80.0).abs() <= 0.05,
        "a delta without the HP field must keep the authoritative HP 80, got {}",
        replica.hp
    );
}

/// The opposite order (event first, snapshot delta next) also converges to the server HP:
/// the event leaves HP untouched (effects only) and the authoritative delta sets 80.
#[test]
fn q4_damage_event_before_snapshot_delta_converges_to_server_hp() {
    let (mut host, mut client, mut objects, id, _initial) = joined_client();

    // Server applies the shot and publishes tick 2.
    objects[0].state.hp = 80.0;
    let out2 = host.replicate(Tick::new(2), &objects);
    // Event arrives first: effects only, the replica HP stays the last authoritative 100.
    let hp_after_event = client
        .apply_event_damage(id, 20.0)
        .expect("replicated target");
    assert!(
        (hp_after_event - 100.0).abs() <= 0.05,
        "event-first: an event must not invent HP, replica stays {hp_after_event} (expected 100)"
    );
    // Then the snapshot delta (carrying the authoritative HP 80) applies.
    apply_outgoing(&mut client, &out2);
    let hp_final = client.object(id).expect("replica").hp;
    assert!(
        (hp_final - 80.0).abs() <= 0.05,
        "event-then-delta: hp {hp_final} (server 80)"
    );
}

/// A duplicated delivery of the same `Damage` event (same packet tick and position) is
/// suppressed by the event ledger and never reduces HP twice; the authoritative HP stays 80.
#[test]
fn q4_duplicate_damage_event_applies_once_and_keeps_server_hp() {
    let (mut host, mut client, mut objects, id, _initial) = joined_client();
    objects[0].state.hp = 80.0;
    let out2 = host.replicate(Tick::new(2), &objects);
    apply_outgoing(&mut client, &out2);

    let event = GameEvent::Damage {
        target: id,
        amount: 20.0,
        source: PeerId::FIRST_CLIENT,
    };
    let packet_tick = Tick::new(4);
    assert_eq!(
        client.note_event(packet_tick, 0, &event),
        EventDisposition::Apply,
        "first delivery applies effects"
    );
    assert_eq!(
        client.note_event(packet_tick, 0, &event),
        EventDisposition::Duplicate,
        "second delivery of the same event is suppressed"
    );
    // Direct event calls are effects-only and idempotent on HP.
    for _ in 0..2 {
        assert_eq!(client.apply_event_damage(id, 20.0), Some(80.0));
    }
    assert_eq!(client.object(id).expect("replica").hp, 80.0);
    // A different event position in the same tick is a distinct event (not a duplicate).
    assert_eq!(
        client.note_event(packet_tick, 1, &event),
        EventDisposition::Apply
    );
}

/// An older event-stream tick (previous epoch/tick) is rejected as stale, and replaying an
/// older snapshot delta does not roll the replica HP back.
#[test]
fn q4_stale_event_tick_and_older_delta_do_not_roll_back_hp() {
    let (mut host, mut client, mut objects, id, _initial) = joined_client();
    let peer = PeerId::new(1);

    objects[0].state.hp = 80.0;
    let out2 = host.replicate(Tick::new(2), &objects);
    let delta2 = outgoing_delta(&out2);
    apply_outgoing(&mut client, &out2);
    host.ack_client(peer, Tick::new(2));

    objects[0].state.hp = 60.0;
    let out3 = host.replicate(Tick::new(3), &objects);
    apply_outgoing(&mut client, &out3);
    assert!((client.object(id).expect("replica").hp - 60.0).abs() <= 0.05);

    // Event stream tick 5 applied; an event stamped with the previous tick 4 is stale.
    let event = GameEvent::Damage {
        target: id,
        amount: 20.0,
        source: PeerId::FIRST_CLIENT,
    };
    assert_eq!(
        client.note_event(Tick::new(5), 0, &event),
        EventDisposition::Apply
    );
    assert!(client.is_stale_event_tick(Tick::new(4)));
    assert_eq!(
        client.note_event(Tick::new(4), 0, &event),
        EventDisposition::Stale
    );
    assert_eq!(client.event_stream_tick(), Some(Tick::new(5)));

    // Replaying the older delta (tick 2, HP 80) against replica tick 3 is ignored: HP stays 60.
    let _ = client.apply(&delta2);
    assert!(
        (client.object(id).expect("replica").hp - 60.0).abs() <= 0.05,
        "replayed older delta must not roll back HP, got {}",
        client.object(id).expect("replica").hp
    );
}

fn outgoing_delta(outgoing: &[Outgoing]) -> gwe_net::SnapshotDelta {
    for message in outgoing {
        if let NetMessage::Delta(delta) = &message.message {
            return delta.clone();
        }
    }
    panic!("no delta in host publication");
}

/// Death arrives before/after the dead snapshot: the `Death` event is effects-only and never
/// rewrites HP/flags, while the authoritative dead delta (HP 0, alive flag cleared) wins; a
/// stale pre-death snapshot replayed afterwards does not resurrect the NPC.
#[test]
fn q4_death_event_does_not_rewrite_replica_and_stale_snapshot_does_not_resurrect() {
    let (mut host, mut client, mut objects, id, stale_full) = joined_client();
    let peer = PeerId::new(1);

    objects[0].state.hp = 0.0;
    objects[0].state.flags &= !FLAG_ALIVE;
    let out2 = host.replicate(Tick::new(2), &objects);
    apply_outgoing(&mut client, &out2);
    host.ack_client(peer, Tick::new(2));
    let dead = *client.object(id).expect("replica");
    assert_eq!(dead.hp, 0.0, "authoritative dead HP");
    assert_eq!(dead.flags & FLAG_ALIVE, 0, "authoritative dead flag");

    // Death event effects-only, once.
    let event = GameEvent::Death {
        target: id,
        killer: PeerId::FIRST_CLIENT,
        killer_object: 0,
    };
    assert_eq!(
        client.note_event(Tick::new(3), 0, &event),
        EventDisposition::Apply
    );
    assert_eq!(
        client.note_event(Tick::new(3), 0, &event),
        EventDisposition::Duplicate
    );
    assert!(client.apply_event_death(id));
    let after_event = *client.object(id).expect("replica");
    assert_eq!(after_event.hp, 0.0);
    assert_eq!(after_event.flags & FLAG_ALIVE, 0);

    // Replaying the stale full snapshot (tick 1, HP 100 alive) is ignored: still dead.
    let _ = client.apply(&stale_full);
    let after_stale = *client.object(id).expect("replica");
    assert_eq!(after_stale.hp, 0.0, "stale snapshot must not resurrect HP");
    assert_eq!(
        after_stale.flags & FLAG_ALIVE,
        0,
        "stale snapshot must not resurrect the alive flag"
    );
}

/// ItemPicked is effects-only: the item stays in the replica until the authoritative despawn
/// delta arrives, and a delayed ItemPicked event after the despawn changes nothing.
#[test]
fn q4_item_picked_event_is_effects_only_and_despawn_comes_from_delta() {
    let (mut host, mut client, mut objects, id, _initial) =
        joined_object(object(KIND_ITEM, 0.0));
    let peer = PeerId::new(1);

    let event = GameEvent::ItemPicked {
        item: id,
        peer,
        section: "medkit".to_owned(),
    };
    let packet_tick = Tick::new(2);
    assert_eq!(
        client.note_event(packet_tick, 0, &event),
        EventDisposition::Apply
    );
    assert!(client.apply_event_pickup(id));
    assert_eq!(
        client.object(id).map(|state| state.hp),
        Some(0.0),
        "event must not remove the item from the replica"
    );

    // Authoritative despawn delta removes the item.
    objects.clear();
    let out2 = host.replicate(Tick::new(2), &objects);
    apply_outgoing(&mut client, &out2);
    host.ack_client(peer, Tick::new(2));
    assert!(
        client.object(id).is_none(),
        "despawn delta must remove the picked item"
    );

    // Late duplicate ItemPicked after the despawn is suppressed / harmless.
    assert_eq!(
        client.note_event(packet_tick, 0, &event),
        EventDisposition::Duplicate
    );
    assert!(!client.apply_event_pickup(id));
}
