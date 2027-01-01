use super::*;
use super::super::policy::{delta_fixed_overhead, spawn_record_cost};

// ---- wave 23B: traffic policy, scheduling and budget tests ----------------------------

fn idle(mut state: ObjectState, x: f32) -> ObjectState {
    state.position = [x, 0.0, 0.0];
    state.velocity = [0.0; 3];
    state.anim_clip = 0;
    state.anim_phase = 0.0;
    state.flags = FLAG_ALIVE;
    state
}

#[test]
fn budget_drops_low_priority_spawns_and_retries_them_after_ack() {
    let hz = 20u32;
    let near_obj = object(10, 10.0, 100.0);
    let far1 = object(20, 800.0, 100.0);
    let far2 = object(30, 810.0, 100.0);
    let cost_near = spawn_record_cost(&SpawnRecord::new(0x1_0000, KIND_NPC, near_obj.state));
    let cost_far1 = spawn_record_cost(&SpawnRecord::new(0x1_0001, KIND_NPC, far1.state));
    let fixed = delta_fixed_overhead(
        Tick::new(2),
        &DeltaHeader {
            base_tick: Tick::new(1),
            acked_tick: Tick::ZERO,
            ack_bits: 0,
        },
    );
    // Budget fits the near spawn + one far spawn (+ a few bytes slack), not the third.
    let budget = fixed + cost_near + cost_far1 + 4;
    let kbps = (budget as f32) * hz as f32 / 1024.0 + 0.1;
    let config = ReplicationConfig::default()
        .with_snapshot_hz(hz)
        .with_interest(1000.0, 0.0)
        .with_near_fraction(0.5)
        .with_rate_divisors(1, 1)
        .with_far_epsilon(0.0)
        .with_send_budget_kbps(kbps);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    // Tick 1: empty full snapshot, acknowledged (client states empty).
    let out = host.replicate(Tick::new(1), &[]);
    assert_eq!(out.len(), 1);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    let bytes_before = host.client_traffic(peer1()).unwrap().bytes_sent;

    // Tick 2: three new objects enter; near (High) + nearest far (Normal) fit, far2 is deferred.
    let out = host.replicate(Tick::new(2), &[near_obj, far1, far2]);
    assert_eq!(out.len(), 1);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.spawns.len(), 2);
    assert_eq!(delta.spawns[0].object_id, 0x1_0000);
    assert_eq!(delta.spawns[1].object_id, 0x1_0001);
    assert_eq!(host.stats().dropped_records, 1);
    let traffic = host.client_traffic(peer1()).unwrap();
    assert_eq!(traffic.dropped_records, 1);
    let sent_bytes = (traffic.bytes_sent - bytes_before) as usize;
    assert!(sent_bytes <= config.snapshot_budget_bytes());
    assert!(host.ack_client(peer1(), Tick::new(2)));

    // After the ack the deferred spawn is re-diffed against the client's known state and sent.
    let out = host.replicate(Tick::new(3), &[near_obj, far1, far2]);
    assert_eq!(out.len(), 1);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.spawns.len(), 1);
    assert_eq!(delta.spawns[0].object_id, 0x1_0002);
    assert!(delta.objects.is_empty());
}

#[test]
fn late_refusal_cannot_restore_a_departed_scheduling_entry() {
    let mut host = HostReplication::new(ReplicationConfig::default());
    host.client_joined(peer1());
    host.replicate(Tick::new(1), &[object(1, 0.0, 100.0)]);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    let sent = host.replicate(Tick::new(2), &[object(1, 1.0, 100.0)]);
    host.replicate(Tick::new(3), &[]);
    let bytes = sent[0].message.encode_envelope().len();
    host.note_send_result(peer1(), Tick::new(2), 0, SendOutcome::Refused {
        envelope_bytes: bytes,
        limit: bytes - 1,
        oversized: true,
    });
    assert!(host.clients[&peer1()].last_sent.is_empty());
    assert_eq!(host.pending_changes(peer1(), Tick::ZERO).count(), 0);
}

#[test]
fn late_refusals_restore_only_the_original_scheduling_entry_in_either_order() {
    for order in [[0, 1], [1, 0]] {
        let mut host = HostReplication::new(ReplicationConfig::default());
        host.client_joined(peer1());
        let tick = Tick::new(90);
        host.replicate(tick, &[object(1, 0.0, 100.0)]);
        assert!(host.ack_client(peer1(), tick));
        let id = host.object_id_of_key(1).unwrap();
        let updates = [
            host.replicate(Tick::new(93), &[object(1, 1.0, 100.0)]),
            host.replicate(Tick::new(96), &[object(1, 2.0, 100.0)]),
        ];
        for (i, index) in order.into_iter().enumerate() {
            let out = &updates[index][0];
            let bytes = out.message.encode_envelope().len();
            host.note_send_result(peer1(), out.tick, 0, SendOutcome::Refused {
                envelope_bytes: bytes,
                limit: bytes - 1,
                oversized: true,
            });
            assert!(!host.ack_client(peer1(), out.tick));
            let expected = if i == 1 { 1 } else if index == 0 { 3 } else { 2 };
            assert_eq!(host.clients[&peer1()].last_sent.get(&id), Some(&expected));
        }
    }
}

#[test]
fn crowded_far_updates_spread_across_slots_without_delaying_health_or_flags() {
    // All 72 poses do not fit, but each half does. Once staggered,
    // continuously moving objects can receive the entire 1/2 rate.
    let config = ReplicationConfig::default()
        .with_interest(1000.0, 0.0)
        .with_rate_divisors(2, 4)
        .with_send_budget_kbps(440.0 * 20.0 / 1024.0);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    let mut objects: Vec<_> = (1..=72).map(|key| object(key, 800.0, 100.0)).collect();
    host.replicate(Tick::new(1), &objects);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    let even = host.object_id_of_key(1).unwrap();
    let odd = host.object_id_of_key(2).unwrap();
    assert_eq!(odd % 2, 1);
    let mut first_misses = 0;
    let mut previous = Vec::new();
    for step in 2..=10 {
        for object in &mut objects {
            object.state.position[0] += 0.25;
        }
        if step == 6 {
            objects[1].state.hp = 75.0; // Would be ineligible until step 7.
        }
        if step == 7 {
            objects[0].state.flags ^= FLAG_MOVING; // Would be ineligible until step 8.
        }
        let tick = Tick::new(step);
        let sent = host.replicate(tick, &objects);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].message.encode_envelope().len() <= config.snapshot_budget_bytes());
        let NetMessage::Delta(delta) = &sent[0].message else { panic!("expected delta") };
        if step == 2 {
            first_misses = host.stats().dropped_records;
            assert!(first_misses > 0);
        } else {
            assert_eq!(host.stats().dropped_records, first_misses);
            // No double ordinary update at phase transition or after
            // an off-phase urgent send. Both return to their regular slot.
            for obj in &delta.objects {
                let urgent = (step == 6 && obj.object_id == odd) || (step == 7 && obj.object_id == even);
                if !urgent {
                    assert_eq!(u64::from(obj.object_id) % 2, step % 2);
                    assert!(!previous.contains(&obj.object_id));
                }
            }
            if step >= 4 {
                let expected = match step {
                    6 => 37, // extra HP
                    7 => 36, // previous HP held, extra flag
                    8 => 35, // previous flag held
                    _ => 36,
                };
                assert_eq!(delta.objects.len(), expected);
            }
        }
        previous.clear();
        previous.extend(delta.objects.iter().map(|obj| obj.object_id));
        assert!(host.ack_client(peer1(), tick));
    }
}

#[test]
fn movement_flags_keep_full_rate_without_starving_positions_or_preempting_health() {
    let config = ReplicationConfig::default()
        .with_interest(1000.0, 0.0)
        .with_rate_divisors(4, 4)
        .with_send_budget_kbps(25.0 * 20.0 / 1024.0);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    let mut near = object(1, 10.0, 100.0);
    let mut far = object(2, 800.0, 100.0);
    host.replicate(Tick::new(1), &[near, far]);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    // Tick 2 is off cadence for the far NPC. Its flag still has to be sent.
    // Keep changing motion. At tick 9 the waiting pose is promoted,
    // but a simultaneous HP update wins. Motion alone then yields.
    for step in 2..=10 {
        far.state.flags ^= FLAG_MOVING;
        if step == 3 {
            near.state.position[0] += 1.0;
        }
        if step == 9 {
            far.state.hp -= 1.0;
        }
        let tick = Tick::new(step);
        let out = host.replicate(tick, &[near, far]);
        let NetMessage::Delta(delta) = &out[0].message else { panic!("expected delta") };
        assert_eq!(delta.objects.len(), 1);
        assert_eq!(delta.objects[0].object_id, if step == 10 { 0x1_0000 } else { 0x1_0001 });
        assert!(host.ack_client(peer1(), tick));
    }
    assert_eq!(host.stats().dropped_records, 8);
}

#[test]
fn crowded_near_pose_gets_one_publication_of_lead_over_motion_flags() {
    let config = ReplicationConfig::default()
        .with_interest(1000.0, 0.0)
        .with_send_budget_kbps(25.0 * 20.0 / 1024.0);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    let mut objects: Vec<_> = (1..=64).map(|key| object(key, 800.0, 100.0)).collect();
    objects[0] = object(1, 10.0, 100.0);
    host.replicate(Tick::new(1), &objects);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    let near = host.object_id_of_key(1).unwrap();
    let far = host.object_id_of_key(2).unwrap();
    // Only one change fits per publication. At 20 Hz the near pose
    // starts waiting at 2 and should win at 7, one slot before 8.
    objects[0].state.position[0] += 1.0;
    for step in 2..=7 {
        objects[1].state.flags ^= FLAG_MOVING;
        let tick = Tick::new(step);
        let sent = host.replicate(tick, &objects);
        let NetMessage::Delta(delta) = &sent[0].message else { panic!("expected delta") };
        assert_eq!(delta.objects.len(), 1);
        assert_eq!(delta.objects[0].object_id, if step == 7 { near } else { far });
        assert!(host.ack_client(peer1(), tick));
    }
}

#[test]
fn crowded_idle_pose_retries_after_a_critical_update_takes_its_slot() {
    let config = ReplicationConfig::default()
        .with_interest(1000.0, 0.0)
        .with_rate_divisors(2, 4)
        .with_send_budget_kbps(25.0 * 20.0 / 1024.0);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    let mut objects: Vec<_> = (1..=64).map(|key| object(key, 800.0, 100.0)).collect();
    objects[0].state = idle(objects[0].state, 800.0);
    objects[1] = object(2, 10.0, 100.0);
    host.replicate(Tick::new(1), &objects);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    let far = host.object_id_of_key(1).unwrap();
    let near = host.object_id_of_key(2).unwrap();
    assert_eq!(far % 4, 0);
    objects[0].state.position[0] += 1.0;
    for step in 2..=21 {
        objects[1].state.position[0] += 0.5;
        if (4..=17).contains(&step) {
            objects[1].state.hp -= 1.0;
        }
        let tick = Tick::new(step);
        let sent = host.replicate(tick, &objects);
        assert!(sent[0].message.encode_envelope().len() <= config.snapshot_budget_bytes());
        let NetMessage::Delta(delta) = &sent[0].message else { panic!("expected delta") };
        assert_eq!(delta.objects.len(), 1);
        assert_eq!(delta.objects[0].object_id, if step == 18 { far } else { near });
        if step != 18 {
            assert!(host.ack_client(peer1(), tick));
        }
    }
}

#[test]
fn sparse_pose_gets_its_last_slot_before_the_promotion_deadline() {
    // At 20 Hz the deadline is six publications. A change at step 5
    // can go at step 8, but waiting until step 12 would miss it.
    let config = ReplicationConfig::default()
        .with_interest(1000.0, 0.0)
        .with_rate_divisors(2, 4)
        .with_send_budget_kbps(25.0 * 20.0 / 1024.0);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let mut near = object(1, 10.0, 100.0);
    let mut far = object(2, 800.0, 100.0);
    far.state = idle(far.state, 800.0);
    let full = host.replicate(Tick::new(1), &[near, far]);
    assert!(apply_all(&mut client, &full)[0].applied);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    for step in 2..=8 {
        near.state.flags ^= FLAG_MOVING;
        if step == 5 {
            far.state.position[0] += 1.0;
        }
        let tick = Tick::new(step);
        let out = host.replicate(tick, &[near, far]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.encode_envelope().len() <= config.snapshot_budget_bytes());
        let NetMessage::Delta(delta) = &out[0].message else { panic!("expected delta") };
        assert_eq!(delta.objects.len(), 1);
        assert_eq!(delta.objects[0].object_id, if step == 8 { 0x1_0001 } else { 0x1_0000 });
        assert!(client.apply(delta).applied);
        assert!(host.ack_client(peer1(), tick));
    }
    assert_eq!(client.object(0x1_0001).unwrap().position[0], 801.0);
    assert_eq!(host.stats().rate_skipped, 3);
    assert_eq!(host.stats().dropped_records, 1);
}

#[test]
fn delayed_idle_change_survives_loss_under_continuous_near_traffic() {
    // One position update fits, even with health, but two positions never fit.
    let config = ReplicationConfig::default()
        .with_interest(1000.0, 0.0)
        .with_recent_snapshots(1)
        .with_rate_divisors(2, 4)
        .with_send_budget_kbps(25.0 * 20.0 / 1024.0);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let mut near = object(1, 10.0, 100.0);
    let mut far = object(2, 800.0, 100.0);
    far.state = idle(far.state, 800.0);
    let full = host.replicate(Tick::new(1), &[near, far]);
    assert!(apply_all(&mut client, &full)[0].applied);
    assert!(host.ack_client(peer1(), Tick::new(1)));
    far.state.position[0] += 1.0;
    for step in 2..=16 {
        let tick = Tick::new(step);
        near.state.position[0] += 0.5;
        if step == 8 {
            near.state.hp = 80.0; // Critical update must win even against aged records.
        }
        let out = host.replicate(tick, &[near, far]);
        assert_eq!(out.len(), 1);
        assert!(out[0].message.encode_envelope().len() <= config.snapshot_budget_bytes());
        let NetMessage::Delta(delta) = &out[0].message else { panic!("expected delta") };
        assert_eq!(delta.objects.len(), 1);
        let far_selected = step == 12 || step == 16;
        assert_eq!(delta.objects[0].object_id, if far_selected { 0x1_0001 } else { 0x1_0000 });
        assert!(host.pending_changes(peer1(), tick)
            .any(|sample| sample == (Tick::new(2), InterestTier::FarIdle, far_selected)));
        if step == 12 {
            continue; // Lose this packet, then advance the near object's baseline.
        }
        assert!(client.apply(delta).applied);
        assert!(host.ack_client(peer1(), tick));
        assert!(host.pending_changes(peer1(), tick).count() <= 1);
    }
    assert_eq!(client.object(0x1_0001).unwrap().position[0], 801.0);
    assert_eq!(client.object(0x1_0000).unwrap().hp, 80.0);
    assert_eq!(host.stats().dropped_records, 4); // One omission each at 4, 8, 12 and 16.
    assert!(!host.ack_client(peer1(), Tick::new(12)));
    assert!(host.request_full(peer1()));
    assert_eq!(host.pending_changes(peer1(), Tick::ZERO).count(), 0);
}

#[test]
fn rate_tiers_send_near_full_far_half_and_far_idle_quarter() {
    let config = ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(1000.0, 0.0)
        .with_near_fraction(0.5)
        .with_rate_divisors(2, 4)
        .with_far_epsilon(0.0);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    let mut near = object(1, 10.0, 100.0);
    let mut far_moving = object(2, 800.0, 100.0);
    let mut far_idle = object(3, 900.0, 100.0);
    far_idle.state = idle(far_idle.state, 900.0);
    let mut objects = vec![near, far_moving, far_idle];
    let out = host.replicate(Tick::new(1), &objects);
    assert_eq!(out.len(), 1);
    assert!(host.ack_client(peer1(), Tick::new(1)));

    // Publish 2: near (div 1) and far moving (div 2, 2 % 2 == 0); far idle (div 4) skipped.
    near.state.position[0] += 0.5;
    far_moving.state.position[0] += 0.5;
    far_idle.state.position[0] += 0.5;
    objects = vec![near, far_moving, far_idle];
    let out = host.replicate(Tick::new(2), &objects);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    let ids: Vec<u32> = delta.objects.iter().map(|o| o.object_id).collect();
    assert_eq!(ids, vec![0x1_0000, 0x1_0001]);
    assert_eq!(host.stats().rate_skipped, 1);
    assert!(host.ack_client(peer1(), Tick::new(2)));

    // Publish 3: only the near object (far moving 3 % 2 != 0, far idle 3 % 4 != 0).
    near.state.position[0] += 0.5;
    far_moving.state.position[0] += 0.5;
    far_idle.state.position[0] += 0.5;
    objects = vec![near, far_moving, far_idle];
    let out = host.replicate(Tick::new(3), &objects);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    let ids: Vec<u32> = delta.objects.iter().map(|o| o.object_id).collect();
    assert_eq!(ids, vec![0x1_0000]);
    assert_eq!(host.stats().rate_skipped, 3);
    assert!(host.ack_client(peer1(), Tick::new(3)));

    // Publish 4: all three (near div 1, far moving 4 % 2 == 0, far idle 4 % 4 == 0).
    near.state.position[0] += 0.5;
    far_moving.state.position[0] += 0.5;
    far_idle.state.position[0] += 0.5;
    objects = vec![near, far_moving, far_idle];
    let out = host.replicate(Tick::new(4), &objects);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    let ids: Vec<u32> = delta.objects.iter().map(|o| o.object_id).collect();
    assert_eq!(ids, vec![0x1_0000, 0x1_0001, 0x1_0002]);
    let traffic = host.client_traffic(peer1()).unwrap();
    assert_eq!(traffic.visible_entities, 3);
    assert_eq!(traffic.full_rate_entities, 1);
    assert_eq!(traffic.far_rate_entities, 1);
    assert_eq!(traffic.idle_rate_entities, 1);
}

#[test]
fn mixed_spawns_deltas_and_budget_omissions_do_not_leak_between_peers() {
    let config = ReplicationConfig::default()
        .with_interest(60.0, 0.0)
        .with_rate_divisors(1, 1)
        .with_send_budget_kbps(80.0 * 20.0 / 1024.0);
    let mut host = HostReplication::new(config);
    let peers = [peer1(), PeerId::new(2)];
    let mut clients = [ClientReplication::new(), ClientReplication::new()];
    for peer in peers {
        host.client_joined(peer);
    }
    assert!(host.set_client_viewer(peers[1], [100.0, 0.0, 0.0]));
    let mut objects = [
        object(1, 5.0, 100.0),
        object(2, 120.0, 100.0),
        object(3, 50.0, 100.0),
        object(4, 140.0, 100.0),
        object(5, 141.0, 100.0),
        object(6, 142.0, 100.0),
        object(7, 143.0, 100.0),
    ];
    for step in 1..=5 {
        if step == 2 {
            // The first peer receives an update, spawn, update in id order.
            // The second peer loses the middle object and cannot fit all poses.
            objects[0].state.position[0] += 1.0;
            objects[1].state.position[0] = 20.0;
            objects[2].state.hp = 70.0;
            for object in &mut objects[3..] {
                object.state.position[0] += 1.0;
                object.state.velocity[0] = object.key as f32;
            }
        }
        let tick = Tick::new(step);
        for out in host.replicate(tick, &objects) {
            if step > 1 {
                assert!(out.message.encode_envelope().len() <= config.snapshot_budget_bytes());
            }
            let index = peers.iter().position(|&peer| peer == out.peer).unwrap();
            let NetMessage::Delta(delta) = &out.message else { panic!("expected delta") };
            assert!(clients[index].apply(delta).applied);
            assert!(host.ack_client(out.peer, tick));
        }
    }
    assert_eq!(host.client_traffic(peers[0]).unwrap().dropped_records, 0);
    assert!(host.client_traffic(peers[1]).unwrap().dropped_records > 0);
    for (index, client) in clients.iter().enumerate() {
        for object in &objects {
            let id = host.object_id_of_key(object.key).unwrap();
            let expected = if index == 0 { object.key <= 3 } else { object.key >= 3 };
            assert_eq!(client.object(id).is_some(), expected);
            if let Some(state) = client.object(id) {
                assert!(gwe_net::diff_mask(state, &object.state).is_empty());
            }
        }
    }
}

#[test]
fn unchanged_and_sub_epsilon_changes_are_not_resent_and_field_masks_are_exact() {
    let config = ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(1000.0, 0.0)
        .with_near_fraction(0.5)
        .with_rate_divisors(1, 1)
        .with_far_epsilon(0.05);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let near = object(1, 10.0, 100.0);
    let mut far = object(2, 800.0, 100.0);
    far.state = idle(far.state, 800.0);
    let objects = vec![near, far];
    let out = host.replicate(Tick::new(1), &objects);
    apply_all(&mut client, &out);
    assert!(host.ack_client(peer1(), Tick::new(1)));

    // 1 cm move of the far idle entity is below the 5 cm epsilon; the near one is unchanged.
    far.state.position[0] = 800.01;
    let objects = vec![near, far];
    let out = host.replicate(Tick::new(2), &objects);
    assert!(out.is_empty(), "sub-epsilon far move and idle entity send nothing");
    assert_eq!(host.stats().epsilon_skipped, 1);
    assert_eq!(host.stats().empty_skipped, 1);

    // 20 cm move exceeds the epsilon: a POSITION-only record is sent with the exact mask.
    far.state.position[0] = 800.2;
    let objects = vec![near, far];
    let out = host.replicate(Tick::new(3), &objects);
    assert_eq!(out.len(), 1);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.objects.len(), 1);
    assert_eq!(delta.objects[0].object_id, 0x1_0001);
    assert_eq!(
        gwe_net::DeltaReader::new(&delta.objects[0].payload)
            .unwrap()
            .mask(),
        gwe_net::NetFieldMask::POSITION
    );
    // Quantized position decodes within the codec error bound.
    let mut base = far.state;
    base.position[0] = 800.0;
    delta.objects[0].apply(&mut base).unwrap();
    assert!((base.position[0] - 800.2).abs() <= gwe_net::POS_MAX_ERROR_METERS + 1e-6);
    apply_all(&mut client, &out);
    assert!(host.ack_client(peer1(), Tick::new(3)));

    // HP-only change of the unchanged-position near entity: exact HP mask, nothing else.
    let mut hurt = near;
    hurt.state.hp = 40.0;
    let objects = vec![hurt, far];
    let out = host.replicate(Tick::new(4), &objects);
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.objects.len(), 1);
    assert_eq!(delta.objects[0].object_id, 0x1_0000);
    assert_eq!(
        gwe_net::DeltaReader::new(&delta.objects[0].payload)
            .unwrap()
            .mask(),
        gwe_net::NetFieldMask::HP
    );
    apply_all(&mut client, &out);
    assert!(host.ack_client(peer1(), Tick::new(4)));

    // Identical world again: nothing is resent.
    let objects = vec![hurt, far];
    let out = host.replicate(Tick::new(5), &objects);
    assert!(out.is_empty());
}

#[test]
fn identical_unacknowledged_deltas_are_coalesced_then_retried() {
    let config = ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(1000.0, 0.0)
        .with_near_fraction(1.0)
        .with_coalesce_resend(3);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    let mut objects = vec![object(1, 0.0, 100.0)];
    // Full snapshot send 1; ack is not sent yet so the next full snapshots are identical.
    let out = host.replicate(Tick::new(1), &objects);
    assert_eq!(out.len(), 1);
    assert!(out[0].message.encode_envelope().len() > 0);
    let out = host.replicate(Tick::new(2), &objects);
    assert!(out.is_empty(), "identical unacked full snapshot must be coalesced");
    let out = host.replicate(Tick::new(3), &objects);
    assert!(out.is_empty());
    assert_eq!(host.stats().coalesced, 2);
    let out = host.replicate(Tick::new(4), &objects);
    assert_eq!(out.len(), 1, "coalesce window expired: retry");
    assert!(host.ack_client(peer1(), Tick::new(4)));

    // Delta coalescing: move once, ack lost, the identical cumulative delta is retried later.
    objects[0].state.position[0] = 5.0;
    let out = host.replicate(Tick::new(5), &objects);
    assert_eq!(out.len(), 1);
    let out = host.replicate(Tick::new(6), &objects);
    assert!(out.is_empty(), "identical unacked delta must be coalesced");
    let out = host.replicate(Tick::new(7), &objects);
    assert!(out.is_empty());
    let out = host.replicate(Tick::new(8), &objects);
    assert_eq!(out.len(), 1, "delta retried after the coalesce window");
    let NetMessage::Delta(delta) = &out[0].message else {
        panic!("expected delta");
    };
    assert_eq!(delta.objects.len(), 1);
    assert_eq!(delta.header.base_tick, Tick::new(4));
    assert_eq!(host.stats().coalesced, 4);
}

#[test]
fn sent_history_is_bounded_and_counts_evictions() {
    let config = ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(1000.0, 0.0)
        .with_near_fraction(1.0)
        .with_coalesce_resend(1);
    let mut host = HostReplication::new(config);
    host.client_joined(peer1());
    let mut objects = vec![object(1, 0.0, 100.0)];
    for index in 0..40u64 {
        objects[0].state.position[0] = index as f32;
        let out = host.replicate(Tick::new(index + 1), &objects);
        assert_eq!(out.len(), 1, "publish {index}");
        // No acknowledgements: sent history must stay bounded at SENT_HISTORY.
    }
    let stats = host.stats();
    assert_eq!(stats.snapshots_sent, 40);
    assert_eq!(stats.history_evictions, (40 - SENT_HISTORY) as u64);
    let traffic = host.client_traffic(peer1()).unwrap();
    assert_eq!(traffic.snapshots_sent, 40);
    assert_eq!(traffic.history_evictions, (40 - SENT_HISTORY) as u64);
    assert_eq!(host.client_viewer(peer1()), Some([0.0, 0.0, 0.0]));
}

#[test]
fn loopback_eight_clients_60_npcs_stay_within_budget_and_converge() {
    let identity = identity();
    let budget_kbps = 24.0f32;
    let config = ReplicationConfig::default()
        .with_snapshot_hz(20)
        .with_interest(500.0, 25.0)
        .with_send_budget_kbps(budget_kbps);
    let mut host = NetSession::host_with_replication(0, 8, "Host", identity.clone(), config)
        .expect("host");
    let addr = loopback_addr(&host);
    let mut clients: Vec<NetSession> = (0..8)
        .map(|index| {
            NetSession::client(&addr, &format!("Bot{index}"), identity.clone())
                .expect("client")
        })
        .collect();
    let joined = pump_until(&mut host, &mut clients.iter_mut().collect::<Vec<_>>(), |host, clients| {
        host.joined_count() == 8 && clients.iter().all(|client| client.is_connected())
    });
    assert!(joined, "all 8 loopback clients must join");
    let peers: Vec<PeerId> = clients
        .iter()
        .map(|client| client.assigned_peer().expect("peer"))
        .collect();
    let before: Vec<_> = peers
        .iter()
        .map(|&peer| host.peer_stats(peer).expect("peer stats"))
        .collect();
    for &peer in &peers {
        assert!(host.set_client_viewer(peer, [0.0, 0.0, 0.0]));
    }
    let mut objects = network_objects(60);
    let started = Instant::now();
    let mut tick = 0u64;
    for _ in 0..20u32 {
        for _ in 0..3 {
            tick += 1;
            for object in objects.iter_mut() {
                object.state.position[0] += 1.5 / 60.0;
            }
        }
        host.poll();
        host.replicate_tick(Tick::new(tick), &objects);
        host.poll();
        for client in &mut clients {
            client.poll();
        }
        std::thread::sleep(Duration::from_millis(45));
    }
    for _ in 0..8 {
        host.poll();
        for client in &mut clients {
            client.poll();
        }
    }
    let elapsed = started.elapsed().as_secs_f64().max(1e-3);
    let stats = host.host_replication_stats();
    assert_eq!(stats.full_snapshots_sent, 8, "one full snapshot per client");
    assert_eq!(stats.history_evictions, 0, "acks keep the history bounded");
    for (index, client) in clients.iter().enumerate() {
        assert_eq!(client.replicated_count(), 60, "client {index} objects");
        for object in &objects {
            let id = 0x1_0000
                + objects
                    .iter()
                    .position(|candidate| candidate.key == object.key)
                    .unwrap() as u32;
            let replicated = client.replicated_object(id).expect("replicated");
            assert!(
                (replicated.position[0] - object.state.position[0]).abs() <= 0.05,
                "client {index} object {:?} diverged: {} vs {}",
                object.key,
                replicated.position[0],
                object.state.position[0]
            );
        }
        let peer = peers[index];
        let after = host.peer_stats(peer).expect("peer stats");
        let kb_s = (after.bytes_sent - before[index].bytes_sent) as f64 / 1024.0 / elapsed;
        assert!(
            kb_s <= f64::from(budget_kbps) * 1.4 + 4.0,
            "client {index} traffic {kb_s:.1} KB/s above budget {budget_kbps} KB/s"
        );
        let traffic = host.host_client_traffic(peer).expect("traffic");
        assert_eq!(traffic.dropped_records, 0, "client {index} budget drops");
        assert_eq!(traffic.history_evictions, 0);
        assert_eq!(traffic.visible_entities, 60);
    }
    let transport = host.transport_stats();
    assert!(transport.retransmits < 200, "retransmits {}", transport.retransmits);
    assert!(transport.dropped < 200, "drops {}", transport.dropped);
    for client in &mut clients {
        client.shutdown();
    }
    host.shutdown();
}

#[test]
fn distant_npc_finishes_turn_and_small_step_after_cover_then_returns_to_idle_rate() {
    let config = ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(1000.0, 0.0)
        .with_near_fraction(0.5)
        .with_rate_divisors(4, 12)
        .with_far_epsilon(0.05);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let mut far = object(2, 800.0, 100.0);
    far.state = idle(far.state, 800.0);
    far.state.npc = Some(gwe_net::NpcPresentation {
        generation: 1,
        cover: Some(gwe_net::NpcCover { profile: 4, yaw: 0.5, since_tick: 1 }),
        ..Default::default()
    });
    for t in 1..=4 {
        match t {
            2 => far.state.npc.as_mut().unwrap().cover = None,
            3 => far.state.yaw = 2.85,
            4 => far.state.position[0] += 0.02,
            _ => {}
        }
        let out = host.replicate(Tick::new(t), &[far]);
        assert!(!out.is_empty(), "missing snapshot {t}");
        apply_all(&mut client, &out);
        assert!(host.ack_client(peer1(), Tick::new(t)));
    }
    for t in 5..=24 {
        host.replicate(Tick::new(t), &[far]);
    }
    far.state.position[0] += 0.02;
    assert!(host.replicate(Tick::new(25), &[far]).is_empty());
}

#[test]
fn distant_idle_npc_shot_publishes_immediately_and_keeps_the_clock_through_recoil() {
    let config = ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(1000.0, 0.0)
        .with_near_fraction(0.5)
        .with_rate_divisors(4, 12);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let mut npc = object(2, 800.0, 100.0);
    npc.state = idle(npc.state, 800.0);
    npc.state.npc = Some(gwe_net::NpcPresentation { generation: 1, ..Default::default() });
    for tick in (1..=22).step_by(3) {
        if tick == 4 {
            npc.state.npc.as_mut().unwrap().last_shot_tick = Some(3);
        }
        let snapshot_tick = Tick::new(tick);
        let out = host.replicate(snapshot_tick, &[npc]);
        assert!(!out.is_empty(), "missing snapshot {tick}");
        apply_all(&mut client, &out);
        assert_eq!(client.tick(), snapshot_tick);
        assert!(host.ack_client(peer1(), snapshot_tick));
    }
    assert!(host.replicate(Tick::new(25), &[npc]).is_empty());
}

#[test]
fn distant_npc_motion_recovers_and_dead_clock_runs_until_acknowledged() {
    let config = ReplicationConfig::default()
        .with_send_budget_kbps(0.0)
        .with_interest(1000.0, 0.0)
        .with_near_fraction(0.5)
        .with_rate_divisors(4, 12)
        .with_coalesce_resend(1)
        .with_far_epsilon(0.05);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let mut npc = object(2, 800.0, 100.0);
    npc.state = idle(npc.state, 800.0);
    npc.state.flags |= FLAG_GROUNDED;
    npc.state.npc = Some(gwe_net::NpcPresentation { generation: 1, ..Default::default() });

    fn apply(host: &mut HostReplication, client: &mut ClientReplication, npc: ReplicatedObject, t: u64) {
        let tick = Tick::new(t);
        apply_all(client, &host.replicate(tick, &[npc]));
        assert_eq!(client.tick(), tick);
        assert!(host.ack_client(peer1(), tick));
    }

    apply(&mut host, &mut client, npc, 1);
    npc.state.flags &= !FLAG_GROUNDED;
    npc.state.npc.as_mut().unwrap().air_since_tick = Some(2);
    npc.state.velocity[1] = 3.0;
    assert!(!host.replicate(Tick::new(2), &[npc]).is_empty()); // Lost takeoff.
    npc.state.velocity[1] = -3.0;
    apply(&mut host, &mut client, npc, 3);
    let airborne = client.objects().next().unwrap().2;
    assert_eq!(airborne.npc.unwrap().air_since_tick, Some(2));
    assert_eq!(airborne.velocity[1], -3.0);

    npc.state.position[1] += 0.015625;
    apply(&mut host, &mut client, npc, 4);
    npc.state.flags |= FLAG_GROUNDED;
    npc.state.npc.as_mut().unwrap().air_since_tick = None;
    apply(&mut host, &mut client, npc, 5);

    npc.state.flags &= !FLAG_ALIVE;
    npc.state.hp = 0.0;
    npc.state.velocity = [0.0; 3];
    npc.state.npc.as_mut().unwrap().death_tick = Some(6);
    assert!(!host.replicate(Tick::new(6), &[npc]).is_empty()); // Lost death.
    apply(&mut host, &mut client, npc, 7);
    assert_eq!(client.objects().next().unwrap().2.npc.unwrap().death_tick, Some(6));

    let terminal = 6 + u64::from(host.world_hz) * 5;
    assert!(!host.replicate(Tick::new(terminal), &[npc]).is_empty()); // Lost terminal tick.
    apply(&mut host, &mut client, npc, terminal + 1);
    assert!(host.replicate(Tick::new(terminal + 2), &[npc]).is_empty());
}

#[test]
fn npc_shot_delivery_follows_cover_before_regular_motion_under_budget() {
    let config = ReplicationConfig::default()
        .with_interest(1000.0, 0.0)
        .with_send_budget_kbps(64.0 * 20.0 / 1024.0);
    let mut host = HostReplication::new(config);
    let mut client = ClientReplication::new();
    host.client_joined(peer1());
    let mut objects = [object(1, 1.0, 100.0), object(2, 2.0, 100.0), object(3, 800.0, 100.0)];
    for (slot, object) in objects.iter_mut().enumerate() {
        object.state.npc = Some(gwe_net::NpcPresentation {
            slot: slot as u32,
            generation: 1,
            ..Default::default()
        });
    }
    apply_all(&mut client, &host.replicate(Tick::new(1), &objects));
    assert!(host.ack_client(peer1(), Tick::new(1)));

    objects[0].state.velocity = [3.0, 0.0, 0.0];
    objects[1].state.npc.as_mut().unwrap().cover = Some(gwe_net::NpcCover {
        profile: 1, yaw: 0.5, since_tick: 2,
    });
    objects[2].state.npc.as_mut().unwrap().last_shot_tick = Some(2);
    apply_all(&mut client, &host.replicate(Tick::new(2), &objects));
    assert_eq!(client.tick(), Tick::new(2));
    let states: Vec<_> = client.objects().map(|(_, _, state)| *state).collect();
    assert_eq!(states[0].velocity, [1.0, 0.0, 0.0]);
    assert!(states[1].npc.unwrap().cover.is_some());
    assert_eq!(states[2].npc.unwrap().last_shot_tick, Some(2));
}
