use super::*;

#[test]
fn full_snapshot_then_ack_baseline_delta_and_idle_skip() {
    let config = ReplicationConfig::default();
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());

    // Join: full snapshot with every object, base_tick 0.
    let objects = vec![object(10, 1.0, 100.0), object(20, 2.0, 90.0)];
    let out = host.replicate(Tick::new(1), &objects);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].peer, peer1());
    assert_eq!(out[0].channel, Channel::ReliableUnordered);
    let NetMessage::Delta(full) = &out[0].message else {
        panic!("expected delta");
    };
    assert!(full.is_full());
    assert_eq!(full.spawns.len(), 2);
    assert_eq!(full.spawns[0].kind, KIND_NPC);
    // Deterministic ids: keys ascending -> 0x1_0000, 0x1_0001.
    assert_eq!(full.spawns[0].object_id, 0x1_0000);
    assert_eq!(full.spawns[1].object_id, 0x1_0001);

    let outcome = client.apply(full);
    assert!(outcome.applied && outcome.full);
    assert_eq!(outcome.ack, Some(Tick::new(1)));
    assert_eq!(client.len(), 2);
    assert_eq!(client.kind(0x1_0000), Some(KIND_NPC));
    assert!(host.ack_client(peer1(), Tick::new(1)));

    // Nothing moved: no snapshot is sent.
    let out = host.replicate(Tick::new(3), &objects);
    assert!(out.is_empty(), "idle world must not emit deltas");
    assert_eq!(host.stats().empty_skipped, 1);

    // One object moves: delta with base tick 0 and a single POSITION record.
    let mut moved = objects.clone();
    moved[0].state.position[0] += 2.0;
    let out = host.replicate(Tick::new(3), &moved);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].channel, Channel::Unreliable);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert!(!delta.is_full());
    assert_eq!(delta.header.base_tick, Tick::new(1));
    assert_eq!(delta.spawns.len(), 0);
    assert_eq!(delta.despawns.len(), 0);
    assert_eq!(delta.objects.len(), 1);
    assert_eq!(delta.objects[0].object_id, 0x1_0000);
    let outcome = client.apply(delta);
    assert!(outcome.applied);
    assert_eq!(outcome.ack, Some(Tick::new(3)));
    let replicated = client.object(0x1_0000).unwrap();
    assert!((replicated.position[0] - 3.0).abs() <= gwe_net::POS_MAX_ERROR_METERS + 1e-6);
    // Untouched fields and the other object keep their state.
    assert!((replicated.hp - 100.0).abs() < 1e-3);
    assert!((client.object(0x1_0001).unwrap().position[0] - 2.0).abs() <= 1e-4);
    assert!(host.ack_client(peer1(), Tick::new(3)));
}

#[test]
fn lost_delta_is_covered_by_the_next_cumulative_delta() {
    let mut host = HostReplication::new(ReplicationConfig::default());
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let objects = vec![object(1, 0.0, 100.0)];
    let out = host.replicate(Tick::new(1), &objects);
    apply_all(&mut client, &out);
    host.ack_client(peer1(), Tick::new(1));

    // Snapshot at tick 3 is lost (never delivered, never acked).
    let mut moved = objects.clone();
    moved[0].state.position[0] = 5.0;
    let lost = host.replicate(Tick::new(3), &moved);
    assert_eq!(lost.len(), 1);
    assert_eq!(client.tick(), Tick::new(1));

    // Snapshot at tick 6 is computed from the same acknowledged baseline (tick 0) and thus
    // carries the cumulative difference 0 -> 6.
    moved[0].state.position[0] = 9.0;
    moved[0].state.hp = 50.0;
    let out = host.replicate(Tick::new(6), &moved);
    assert_eq!(out.len(), 1);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.header.base_tick, Tick::new(1));
    let outcome = client.apply(delta);
    assert!(outcome.applied);
    assert_eq!(client.tick(), Tick::new(6));
    let replicated = client.object(0x1_0000).unwrap();
    assert!((replicated.position[0] - 9.0).abs() <= gwe_net::POS_MAX_ERROR_METERS + 1e-6);
    assert!((replicated.hp - 50.0).abs() < 1e-3);
    assert!(host.ack_client(peer1(), Tick::new(6)));
}

#[test]
fn cumulative_sibling_updates_advance_before_ack() {
    let mut host = HostReplication::new(ReplicationConfig::default());
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let objects = vec![object(1, 0.0, 100.0)];
    apply_all(&mut client, &host.replicate(Tick::new(1), &objects));
    host.ack_client(peer1(), Tick::new(1));

    // Snapshot 3 reaches the client but its ack is lost.
    let mut moved = objects.clone();
    moved[0].state.position[0] = 4.0;
    let out = host.replicate(Tick::new(3), &moved);
    let outcomes = apply_all(&mut client, &out);
    assert_eq!(outcomes[0].ack, Some(Tick::new(3)));
    assert_eq!(client.tick(), Tick::new(3));
    // Host still believes the client is at tick 0.

    // Snapshot 6 covers the writes of 3, even though its base is still 1.
    moved[0].state.position[0] = 8.0;
    let out = host.replicate(Tick::new(6), &moved);
    let deltas: Vec<&SnapshotDelta> = out
        .iter()
        .filter_map(|o| match &o.message {
            NetMessage::Delta(delta) => Some(delta),
            _ => None,
        })
        .collect();
    assert_eq!(deltas.len(), 1);
    assert_eq!(deltas[0].header.base_tick, Tick::new(1));
    let outcome = client.apply(deltas[0]);
    assert!(outcome.applied);
    assert_eq!(outcome.ack, Some(Tick::new(6)));
    assert!(!outcome.request_snapshot);
    assert_eq!(client.stats().missing_base, 0);

    // A delayed ACK for 3 arrives first. Tick 9 still supersedes both siblings.
    assert!(host.ack_client(peer1(), Tick::new(3)));
    moved[0].state.position[0] = 12.0;
    let out = host.replicate(Tick::new(9), &moved);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.header.base_tick, Tick::new(3));
    let outcome = client.apply(delta);
    assert!(outcome.applied);
    assert_eq!(client.tick(), Tick::new(9));
    assert!((client.object(0x1_0000).unwrap().position[0] - 12.0).abs() <= 0.01);
}

#[test]
fn resync_request_and_baseline_eviction_send_full_snapshots() {
    let config = ReplicationConfig::default().with_history(2);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let objects = vec![object(1, 0.0, 100.0)];
    apply_all(&mut client, &host.replicate(Tick::new(1), &objects));
    host.ack_client(peer1(), Tick::new(1));

    // A delta with no replica at all (fresh client state) asks for a full snapshot.
    let mut fresh = ClientReplication::new();
    let mut moved = objects.clone();
    moved[0].state.position[0] = 3.0;
    let out = host.replicate(Tick::new(3), &moved);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert!(!delta.is_full());
    let outcome = fresh.apply(delta);
    assert!(outcome.request_snapshot);
    // Request again is rate limited until a full snapshot is applied.
    assert!(!fresh.apply(delta).request_snapshot);
    assert_eq!(fresh.stats().snapshot_requests, 1);

    // The host remembers the SnapshotRequest and answers with a full snapshot (base 0).
    assert!(host.request_full(peer1()));
    let out = host.replicate(Tick::new(6), &moved);
    let NetMessage::Delta(full) = &out[0].message else {
        panic!("expected delta");
    };
    assert!(full.is_full());
    assert_eq!(full.spawns.len(), 1);
    let outcome = fresh.apply(full);
    assert!(outcome.applied && outcome.full);
    assert_eq!(fresh.tick(), Tick::new(6));
    assert_eq!(fresh.len(), 1);
    assert!(host.ack_client(peer1(), Tick::new(6)));

    // The idle confirmed state survives eviction. Only unconfirmed
    // publications that age out require a fresh full snapshot.
    let out = host.replicate(Tick::new(9), &moved);
    assert!(out.is_empty(), "unchanged world after ack sends nothing");
    moved[0].state.position[0] = 7.0;
    let out = host.replicate(Tick::new(12), &moved);
    assert_eq!(out.len(), 1);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.header.base_tick, Tick::new(6));
    let _ = host.replicate(Tick::new(13), &moved);
    let expired = host.replicate(Tick::new(14), &moved);
    assert!(matches!(&expired[0].message, NetMessage::Delta(delta) if delta.is_full()));
}

#[test]
fn interest_set_culls_spawns_despawns_with_hysteresis() {
    let config = ReplicationConfig::default().with_interest(100.0, 20.0);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    assert!(host.set_client_viewer(peer1(), [0.0, 0.0, 0.0]));

    // Object at 90 m is inside (radius 100), object at 130 m is outside.
    let mut objects = vec![object(1, 90.0, 100.0), object(2, 130.0, 100.0)];
    let out = host.replicate(Tick::new(1), &objects);
    let NetMessage::Delta(full) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(full.spawns.len(), 1);
    assert_eq!(full.spawns[0].object_id, 0x1_0000);
    apply_all(&mut client, &out);
    host.ack_client(peer1(), Tick::new(1));
    assert_eq!(client.len(), 1);

    // Move inside the hysteresis band (115 m <= 120): stays, and with only a position change
    // a regular delta is sent instead of despawn+spawn.
    objects[0].state.position[0] = 115.0;
    let out = host.replicate(Tick::new(3), &objects);
    assert_eq!(out.len(), 1);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert!(delta.despawns.is_empty() && delta.spawns.is_empty());
    assert_eq!(delta.objects.len(), 1);
    apply_all(&mut client, &out);
    host.ack_client(peer1(), Tick::new(3));

    // Beyond radius + hysteresis (125 m > 120): despawn.
    objects[0].state.position[0] = 125.0;
    let out = host.replicate(Tick::new(6), &objects);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.despawns, vec![0x1_0000]);
    assert!(delta.objects.is_empty());
    apply_all(&mut client, &out);
    host.ack_client(peer1(), Tick::new(6));
    assert!(client.is_empty());

    // Back within the enter radius (95 m <= 100): spawn again with full state.
    objects[0].state.position[0] = 95.0;
    let out = host.replicate(Tick::new(9), &objects);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.spawns.len(), 1);
    assert_eq!(delta.spawns[0].object_id, 0x1_0000);
    apply_all(&mut client, &out);
    assert_eq!(client.len(), 1);
    assert!((client.object(0x1_0000).unwrap().position[0] - 95.0).abs() <= 0.01);
}

#[test]
fn interest_sector_filter_is_optional_per_client() {
    let config = ReplicationConfig::default()
        .with_interest(1000.0, 0.0)
        .with_sectors(true);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let mut in_sector = object(1, 10.0, 100.0);
    in_sector.sector = Some(2);
    let mut outside = object(2, 10.0, 100.0);
    outside.sector = Some(5);
    let mut sectorless = object(3, 10.0, 100.0);
    sectorless.sector = None;
    let objects = vec![in_sector, outside, sectorless];

    // Client sees sectors [2] -> sector 2 object and sectorless (conservative) enter.
    assert!(host.set_client_visible_sectors(peer1(), Some(vec![2])));
    let out = host.replicate(Tick::new(1), &objects);
    let NetMessage::Delta(full) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(full.spawns.len(), 2);
    apply_all(&mut client, &out);
    host.ack_client(peer1(), Tick::new(1));

    // Sector 2 closes -> its object despawns; sectorless stays.
    assert!(host.set_client_visible_sectors(peer1(), Some(vec![5])));
    let out = host.replicate(Tick::new(3), &objects);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.despawns, vec![0x1_0000]);
    assert_eq!(delta.spawns.len(), 1);
    assert_eq!(delta.spawns[0].object_id, 0x1_0001);
    assert_eq!(delta.spawns[0].kind, KIND_NPC);
    apply_all(&mut client, &out);
    assert_eq!(client.len(), 2);
    assert!(client.object(0x1_0000).is_none());
    assert!(client.object(0x1_0001).is_some());
    assert!(client.object(0x1_0002).is_some());
}

#[test]
fn interest_off_by_default_ignores_visible_sectors() {
    let config = ReplicationConfig::default().with_interest(1000.0, 0.0);
    assert!(!config.interest.use_sectors);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    assert!(host.set_client_visible_sectors(peer1(), Some(Vec::new())));
    let mut object = object(1, 10.0, 100.0);
    object.sector = Some(7);
    let out = host.replicate(Tick::new(1), &[object]);
    let NetMessage::Delta(full) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(full.spawns.len(), 1);
}

#[test]
fn quantization_errors_are_bounded_and_wire_roundtrip_is_bit_exact() {
    let raw = ReplicatedObject {
        key: 1,
        kind: KIND_NPC,
        state: ObjectState {
            position: [12.345_678, -3.25, 40.987_65],
            yaw: 1.234_5,
            pitch: -0.432_1,
            velocity: [1.5, 0.25, -3.25],
            anim_clip: 7,
            anim_phase: 0.371_23,
            hp: 123.47,
            flags: 0x00AB_CDEF,
            npc: None,
        },
        sector: None,
    };
    let mut host = HostReplication::new(ReplicationConfig::default());
    host.client_joined(peer1());
    let out = host.replicate(Tick::new(1), &[raw]);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    // Encode -> decode -> re-encode is bit-exact at wire precision.
    let envelope = out[0].message.encode_envelope();
    let decoded = NetMessage::decode_envelope(&envelope).unwrap();
    assert_eq!(decoded.encode_envelope(), envelope);
    let NetMessage::Delta(decoded_delta) = decoded else {
        panic!("expected delta");
    };

    let mut client = ClientReplication::new();
    let outcome = client.apply(&decoded_delta);
    assert!(outcome.applied);
    let back = client.object(0x1_0000).unwrap();
    for (a, b) in back.position.iter().zip(raw.state.position.iter()) {
        assert!((a - b).abs() <= gwe_net::POS_MAX_ERROR_METERS + 1e-6);
    }
    assert!((back.yaw - raw.state.yaw).abs() <= gwe_net::ANGLE_MAX_ERROR_RADIANS + 1e-6);
    assert!((back.pitch - raw.state.pitch).abs() <= gwe_net::ANGLE_MAX_ERROR_RADIANS + 1e-6);
    assert_eq!(back.velocity, raw.state.velocity);
    assert_eq!(back.anim_clip, raw.state.anim_clip);
    assert!((back.anim_phase - raw.state.anim_phase).abs() <= 1.0 / 65_535.0 + 1e-6);
    assert!((back.hp - raw.state.hp).abs() <= 0.05 + 1e-4);
    assert_eq!(back.flags, raw.state.flags);
}

#[test]
fn host_ids_are_host_authoritative_and_despawn_on_removal() {
    let mut host = HostReplication::new(ReplicationConfig::default());
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let objects = vec![object(30, 1.0, 100.0), object(10, 2.0, 100.0)];
    let out = host.replicate(Tick::new(1), &objects);
    let NetMessage::Delta(full) = &out[0].message else {
        panic!("expected delta");
    };
    // Sorted by key ascending: key 10 -> 0x1_0000, key 30 -> 0x1_0001.
    assert_eq!(full.spawns.len(), 2);
    assert_eq!(full.spawns[0].object_id, 0x1_0000);
    assert_eq!(full.spawns[1].object_id, 0x1_0001);
    apply_all(&mut client, &out);
    host.ack_client(peer1(), Tick::new(1));
    assert_eq!(client.len(), 2);

    // Removing key 10 despawns only its object and never reuses its id.
    let out = host.replicate(Tick::new(3), &[object(30, 1.0, 100.0)]);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.despawns, vec![0x1_0000]);
    apply_all(&mut client, &out);
    assert_eq!(client.object_ids().collect::<Vec<_>>(), vec![0x1_0001]);
    host.ack_client(peer1(), Tick::new(3));

    // A new key gets the next fresh dynamic id (0x1_0002), independent of the removed one.
    let out = host.replicate(
        Tick::new(6),
        &[object(30, 1.0, 100.0), object(5, 3.0, 100.0)],
    );
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.spawns.len(), 1);
    assert_eq!(delta.spawns[0].object_id, 0x1_0002);
    apply_all(&mut client, &out);
    assert_eq!(client.object_ids().collect::<Vec<_>>(), vec![0x1_0001, 0x1_0002]);
}

#[test]
fn sim_objects_are_deterministic_and_cover_200_agents() {
    // `objects_from_sim` without loading a level: verify the mapping through a tiny synthetic
    // WorldSim is covered by the headless integration; here check the pure helpers.
    let list = network_objects(200);
    assert_eq!(list.len(), 200);
    assert!(list.windows(2).all(|w| w[0].key < w[1].key));
    let mut host = HostReplication::new(ReplicationConfig::default());
    host.client_joined(peer1());
    let out = host.replicate(Tick::new(1), &list);
    let NetMessage::Delta(full) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(full.spawns.len(), 200);
    let ids: Vec<u32> = full.spawns.iter().map(|s| s.object_id).collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]));
    assert_eq!(ids[0], 0x1_0000);
    assert_eq!(*ids.last().unwrap(), 0x1_0000 + 199);
}

#[test]
fn lost_ack_or_packet_and_reversion_converge_without_idle_full_snapshots() {
    for lost_packet in [false, true] {
        for removed in [false, true] {
            let config = ReplicationConfig::default().with_history(8).with_coalesce_resend(2);
            let mut host = HostReplication::new(config);
            let mut client = ClientReplication::new();
            host.client_joined(peer1());
            let world = vec![object(1, 0.0, 100.0)];
            let base = host.replicate(Tick::new(1), &world);
            apply_all(&mut client, &base);
            assert!(host.ack_client(peer1(), Tick::new(1)));
            let mut changed = world.clone();
            changed[0].state.position[0] = 4.0;
            if removed {
                host.set_client_viewer(peer1(), [9999.0, 0.0, 0.0]);
            }
            let published = host.replicate(Tick::new(2), &changed);
            if !lost_packet {
                assert!(apply_all(&mut client, &published)[0].applied);
            }
            host.set_client_viewer(peer1(), [0.0; 3]);
            for tick in 3..=23 {
                let updates = host.replicate(Tick::new(tick), &world);
                for outcome in apply_all(&mut client, &updates) {
                    if let Some(ack) = outcome.ack {
                        host.ack_client(peer1(), ack);
                    }
                }
                if tick > 10 {
                    assert!(updates.is_empty());
                    assert!(!host.ack_client(peer1(), Tick::new(1)));
                    assert!(!host.ack_client(peer1(), Tick::new(999)));
                }
            }
            assert_eq!(host.stats().full_snapshots_sent, 1);
            assert_eq!(client.len(), 1);
            assert!(client.object(0x1_0000).unwrap().position[0].abs() < 0.01);
        }
    }
}

#[test]
fn world_publication_preserves_phase_and_skips_host_pause() {
    let mut host = HostReplication::new(ReplicationConfig::default().with_snapshot_hz(20));
    let count = (1..=60).filter(|tick| host.publish_world_tick(Tick::new(*tick), 60)).count();
    assert_eq!(count, 20); // initial baseline, then each third tick
    assert!(!host.publish_world_tick(Tick::new(60), 60));
    assert!(host.publish_world_tick(Tick::new(601), 60));
    assert!(!host.publish_world_tick(Tick::new(602), 60));
}

#[test]
fn initial_full_builds_rotate_under_join_pressure() {
    let mut host = HostReplication::new(ReplicationConfig::default());
    for id in 1..=20 { host.client_joined(PeerId::new(id)); }
    let mut seen = std::collections::BTreeSet::new();
    for tick in 1..=3 {
        let out = host.replicate(Tick::new(tick), &[object(1, 1.0, 100.0)]);
        assert!(out.len() <= 8);
        for packet in out {
            seen.insert(packet.peer);
            assert!(host.ack_client(packet.peer, packet.tick));
        }
    }
    assert_eq!(seen.len(), 20);
}

#[test]
fn sibling_without_prior_hp_write_cannot_revert_damage() {
    let mut host = HostReplication::new(ReplicationConfig::default());
    host.client_joined(peer1());
    let mut client = ClientReplication::new();
    let mut objects = [object(1, 0.0, 100.0)];
    apply_all(&mut client, &host.replicate(Tick::new(1), &objects));
    assert!(host.ack_client(peer1(), Tick::new(1)));
    objects[0].state.hp = 5.0;
    let damage = host.replicate(Tick::new(2), &objects);
    assert!(apply_all(&mut client, &damage)[0].applied);
    // The host's position-only sibling lacks the previous HP record.
    objects[0].state.hp = 100.0;
    objects[0].state.position[0] = 4.0;
    let sibling = host.replicate(Tick::new(3), &objects);
    let refused = &apply_all(&mut client, &sibling)[0];
    assert!(!refused.applied);
    assert_eq!(refused.ack, Some(Tick::new(2)));
    assert_eq!(client.object(0x1_0000).unwrap().hp, 5.0);
    assert!(host.ack_client(peer1(), Tick::new(2)));
    let rebased = host.replicate(Tick::new(4), &objects);
    assert!(apply_all(&mut client, &rebased)[0].applied);
    assert!(!apply_all(&mut client, &damage)[0].applied);
    assert_eq!(client.object(0x1_0000).unwrap().hp, 100.0);
}

#[test]
fn observed_shot_requires_fresh_acknowledged_target() {
    let mut host = HostReplication::new(ReplicationConfig::default());
    host.client_joined(peer1());
    let t = Tick::new(20);
    let objects = [object(10, 1.0, 100.0)];
    let _ = host.replicate(t, &objects);
    let id = host.object_id_of_key(10).unwrap();
    let shooter = [0.5, 1., 2.];
    host.record_shooter(peer1(), t, shooter);
    assert_eq!(host.observed_shot(peer1(), t, id), None);
    assert!(host.ack_client(peer1(), t));
    let _ = host.replicate(Tick::new(21), &[object(10, 2.0, 100.0)]);
    host.record_shooter(peer1(), Tick::new(21), [2., 1., 2.]);
    assert_eq!(host.observed_shot(peer1(), t, id), Some((shooter, objects[0].state.position)));
    assert_eq!(host.observed_position(peer1(), Tick::new(21), id), None);
    assert_eq!(host.observed_position(peer1(), t, id + 1), None);
    host.snapshots.front_mut().unwrap().2 -= std::time::Duration::from_millis(201);
    assert_eq!(host.observed_position(peer1(), t, id), None);
}
